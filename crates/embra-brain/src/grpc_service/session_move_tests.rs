//! Every console is in the one session the brain has, and every console
//! shows it. A console that changes the session (`/switch`, `/new`,
//! `/close`, an attach that lands in another one) is answered on its own
//! stream and moves the others through the mirror's bus; a call of the API
//! moves them all. None of it happens under a turn that runs.

use super::mirror::{self, MirrorBus};
use super::turn_gate::{Holder, Turns};
use super::*;
use crate::db::mem::MemDb;
use embra_common::proto::brain::brain_service_server::BrainService;
use embra_common::proto::brain::{CloseSessionRequest, CreateSessionRequest, SessionAttach, SlashCommand, SwitchSessionRequest};
use std::time::Duration;

/// A brain on a database of its own and in no epoch, its soul not sealed
/// (so `/switch` starts no briefing): session `main` holds an exchange and
/// is the active one, and `research` holds another.
struct Brain {
    _server: wiremock::MockServer,
    db: Arc<WardsonDbClient>,
    sessions: Arc<RwLock<SessionManager>>,
    bus: Arc<MirrorBus>,
    turns: Turns,
}

/// One console: its stream of the service, and what the bus sends it.
struct Console {
    ctx: Arc<ServiceCtx>,
    shown: mpsc::Receiver<Result<ConversationResponse, Status>>,
    _reads: mirror::Shown,
}

impl Brain {
    async fn new() -> Brain {
        let (server, mem, db) = MemDb::start().await;
        mem.put(
            "config.system",
            serde_json::json!({
                "_id": "config", "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "phase2", "created_at": "", "version": "test",
                "kg_temporal_window_secs": 1800, "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50, "api_provider": "anthropic"
            }),
        );
        let db = Arc::new(db);
        let mut manager = SessionManager::new((*db).clone());
        let store = manager.store();
        store.create("main").await.unwrap();
        store.append_turn("main", &[Message::user("hello"), Message::assistant("hi")], None, None).await.unwrap();
        store.create("research").await.unwrap();
        store.append_turn("research", &[Message::user("the plan?"), Message::assistant("Three steps.")], None, None).await.unwrap();
        manager.active_session = Some("main".to_string());
        Brain { _server: server, db, sessions: Arc::new(RwLock::new(manager)), bus: MirrorBus::new(), turns: Turns::for_a_test() }
    }

    /// A console attached to this brain: its stream reads the bus from its
    /// start, as `converse` has it do.
    fn console(&self) -> Console {
        let outlet = Arc::new(self.bus.outlet());
        let (tx, shown) = mpsc::channel(256);
        let reads = mirror::Shown::start(outlet.clone(), self.bus.subscribe(), tx);
        let ctx = ServiceCtx {
            db: self.db.clone(),
            session_mgr: self.sessions.clone(),
            in_turn: Arc::new(AtomicBool::new(false)),
            pending_provider: Arc::new(Mutex::new(None)),
            pending_key_setup: Arc::new(Mutex::new(None)),
            pending_openai_compat_setup: Arc::new(Mutex::new(None)),
            pending_session_delete: Arc::new(Mutex::new(None)),
            pending_backup_restore: Arc::new(Mutex::new(None)),
            license: license::Gate::without_a_text(),
            login: Arc::new(login::Flow::nowhere()),
            turns: self.turns.clone(),
            mirror: outlet,
            swarm: crate::swarm::hub::Hub::new(),
        };
        Console { ctx: Arc::new(ctx), shown, _reads: reads }
    }

    async fn active(&self) -> Option<String> {
        self.sessions.read().await.active_session.clone()
    }
}

fn word(frame: ConversationResponse) -> String {
    match frame.response_type {
        Some(conversation_response::ResponseType::System(system)) => {
            let kind = match SystemMessageType::try_from(system.msg_type) {
                Ok(SystemMessageType::TranscriptReset) => "reset",
                Ok(SystemMessageType::Reconnection) => "row",
                Ok(SystemMessageType::HistoryLength) => "length",
                Ok(SystemMessageType::Info) => "info",
                Ok(SystemMessageType::Warning) => "warning",
                Ok(SystemMessageType::Error) => "error",
                _ => "system",
            };
            format!("{kind}:{}", system.content)
        }
        Some(conversation_response::ResponseType::ModeChange(mode)) => format!("status:{}", mode.message),
        other => format!("{other:?}"),
    }
}

/// What one request of a console's is answered with on its own stream, a
/// word a frame.
async fn answered(ctx: &ServiceCtx, request: conversation_request::RequestType) -> Vec<String> {
    let (tx, mut frames) = mpsc::channel(256);
    let stop = ctx.turns.stop.subscribe();
    console_request(ConversationRequest { request_type: Some(request) }, &tx, ctx, "UTC", "", &stop).await;
    drop(tx);
    let mut words = Vec::new();
    while let Some(frame) = frames.recv().await {
        words.push(word(frame.expect("a frame")));
    }
    words
}

fn typed(command: &str, args: &str) -> conversation_request::RequestType {
    conversation_request::RequestType::SlashCommand(SlashCommand { command: command.to_string(), args: args.to_string() })
}

fn attach(session: &str) -> conversation_request::RequestType {
    conversation_request::RequestType::SessionAttach(SessionAttach { session_name: session.to_string(), mirror: true })
}

/// How the status line begins for a session.
fn status_of(session: &str) -> String {
    format!("status:Operational — Name: Embra — Session: {session} — TZ: ")
}

impl Console {
    /// What the bus sends this console up to the first frame that begins
    /// with `last`. The deadline is one no loaded machine reaches when the
    /// frame comes.
    async fn through(&mut self, last: &str) -> Vec<String> {
        let mut words = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(120), self.shown.recv()).await.expect("the frame comes").expect("the stream is up").expect("a frame");
            words.push(word(frame));
            if words.last().is_some_and(|word| word.starts_with(last)) {
                return words;
            }
        }
    }

    /// What the bus sent this console before a line every console is sent
    /// now: what it was sent of the moves made before, in their order.
    async fn sent_before_a_mark(&mut self, bus: &MirrorBus, mark: &str) -> Vec<String> {
        bus.notice(SystemMessageType::Info, mark.to_string());
        let mut words = self.through(&format!("info:{mark}")).await;
        words.pop();
        words
    }
}

/// `/switch` at one console: that console is answered on its own stream,
/// once, and every other console is replayed the session it switched to,
/// with the status line and why.
#[tokio::test]
async fn a_switch_at_one_console_moves_the_others_and_answers_its_own_once() {
    let brain = Brain::new().await;
    let mut typed_at = brain.console();
    let mut other = brain.console();

    let answer = answered(&typed_at.ctx, typed("/switch", "research")).await;

    assert_eq!(answer[..5], ["reset:research", "row:[user] the plan?", "row:[assistant] Three steps.", "length:2 research", "info:Switched to session 'research' (2 messages)"]);
    assert!(answer[5].starts_with(&status_of("research")), "{answer:?}");
    assert_eq!(answer.len(), 6, "no briefing: the soul is not sealed");
    assert_eq!(brain.active().await.as_deref(), Some("research"));
    let moved = other.through("info:").await;
    assert_eq!(moved[..4], ["reset:research", "row:[user] the plan?", "row:[assistant] Three steps.", "length:2 research"]);
    assert!(moved[4].starts_with(&status_of("research")), "{moved:?}");
    assert_eq!(moved[5], "info:Another console switched to session 'research'.");
    assert_eq!(moved.len(), 6);
    assert_eq!(typed_at.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0], "the console that switched was answered once, on its own stream");
}

/// A switch to the session every console is in changes nothing of the
/// others': they are not replayed it again.
#[tokio::test]
async fn a_switch_to_the_session_the_consoles_are_in_moves_nobody() {
    let brain = Brain::new().await;
    let typed_at = brain.console();
    let mut other = brain.console();

    let answer = answered(&typed_at.ctx, typed("/switch", "main")).await;

    assert_eq!(answer[4], "info:Switched to session 'main' (2 messages)", "{answer:?}");
    assert_eq!(other.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0]);
}

/// `/new` takes the other consoles into the new session, and `/close` into
/// none; the console that typed each is answered, its status line with it.
#[tokio::test]
async fn new_and_close_move_the_other_consoles_into_the_new_session_and_into_none() {
    let brain = Brain::new().await;
    let mut typed_at = brain.console();
    let mut other = brain.console();

    let answer = answered(&typed_at.ctx, typed("/new", "notes")).await;
    assert_eq!(answer[..3], ["reset:notes", "length:0 notes", "info:Created and switched to session 'notes'"]);
    assert!(answer[3].starts_with(&status_of("notes")), "{answer:?}");
    let moved = other.through("info:").await;
    assert_eq!(moved[..2], ["reset:notes", "length:0 notes"]);
    assert!(moved[2].starts_with(&status_of("notes")), "{moved:?}");
    assert_eq!(moved[3], "info:Another console created session 'notes' and switched to it.");

    let answer = answered(&typed_at.ctx, typed("/close", "")).await;
    assert_eq!(answer[0], "info:Closed session 'notes'");
    assert!(answer[1].starts_with(&status_of("<none>")), "its own status line says no session: {answer:?}");
    assert_eq!(brain.active().await, None);
    let moved = other.through("info:").await;
    assert!(moved[0].starts_with(&status_of("<none>")), "{moved:?}");
    assert_eq!(moved[1], "info:Another console closed session 'notes'. No session is attached now: /switch <name> or /new <name>.");
    assert_eq!(moved.len(), 2, "a move into no session replays nothing");
    assert_eq!(typed_at.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0]);
}

/// A change of the session waits for the turn that runs: the consoles
/// change session together, never under a turn whose frames they show. The
/// console that asked is told what it waits for.
#[tokio::test]
async fn a_change_of_the_session_waits_for_the_turn_that_runs() {
    let brain = Brain::new().await;
    let typed_at = brain.console();
    let mut other = brain.console();
    let running = brain.turns.gate.enter(Holder::Turn).await;

    let ctx = typed_at.ctx.clone();
    let switch = tokio::spawn(async move { answered(&ctx, typed("/switch", "research")).await });
    // In line for the gate, or ended: a switch that did not wait ends.
    tokio::time::timeout(Duration::from_secs(120), async {
        while brain.turns.gate.waiting() == 0 && !switch.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the switch is in line or has ended");
    assert!(!switch.is_finished(), "the switch waits for the turn that runs");
    assert_eq!(brain.active().await.as_deref(), Some("main"), "nothing changes while the turn runs");
    drop(running);
    let answer = switch.await.expect("the switch ends");

    assert_eq!(answer[0], "info:A turn is running on this instance. The session changes after it.");
    assert_eq!(answer[1], "reset:research");
    assert_eq!(brain.active().await.as_deref(), Some("research"));
    assert_eq!(other.through("info:").await.last().map(String::as_str), Some("info:Another console switched to session 'research'."));
}

/// An attach that lands in another session than the one the consoles are
/// in (one after a `/close`, one that names a session) takes the other
/// consoles along; one that lands where they are moves nobody.
#[tokio::test]
async fn an_attach_that_changes_the_session_moves_the_other_consoles() {
    let brain = Brain::new().await;
    let first = brain.console();
    let mut second = brain.console();
    answered(&first.ctx, typed("/close", "")).await;
    second.through("info:").await;

    let third = brain.console();
    let answer = answered(&third.ctx, attach("research")).await;
    assert_eq!(answer[0], "reset:research", "{answer:?}");
    assert_eq!(brain.active().await.as_deref(), Some("research"));
    let moved = second.through("info:").await;
    assert_eq!(moved[0], "reset:research");
    assert_eq!(moved.last().map(String::as_str), Some("info:Another console attached session 'research'."));

    // Attached again where every console is: nobody moves.
    answered(&third.ctx, attach("")).await;
    assert_eq!(second.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0]);
}

/// The API's calls change the session every console is in: each moves every
/// console, and says it was a call of the API.
#[tokio::test]
async fn the_apis_calls_move_every_console() {
    let brain = Brain::new().await;
    let mut service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
    service.session_manager = brain.sessions.clone();
    service.swarm = crate::swarm::hub::Hub::new();
    let (tx, shown) = mpsc::channel(256);
    let mut console = Console {
        ctx: brain.console().ctx,
        shown,
        _reads: mirror::Shown::start(Arc::new(service.mirror.outlet()), service.mirror.subscribe(), tx),
    };

    service.switch_session(tonic::Request::new(SwitchSessionRequest { name: "research".into() })).await.expect("switched");
    let moved = console.through("info:").await;
    assert_eq!(moved[..4], ["reset:research", "row:[user] the plan?", "row:[assistant] Three steps.", "length:2 research"]);
    assert_eq!(moved[5], "info:A call to the API switched to session 'research'.");

    service.close_session(tonic::Request::new(CloseSessionRequest {})).await.expect("closed");
    let moved = console.through("info:").await;
    assert!(moved[0].starts_with(&status_of("<none>")), "{moved:?}");
    assert_eq!(moved[1], "info:A call to the API closed session 'research'. No session is attached now: /switch <name> or /new <name>.");

    service.create_session(tonic::Request::new(CreateSessionRequest { name: "notes".into() })).await.expect("created");
    let moved = console.through("info:").await;
    assert_eq!(moved[..2], ["reset:notes", "length:0 notes"]);
    assert_eq!(moved[3], "info:A call to the API created session 'notes' and switched to it.");
    assert_eq!(brain.active().await.as_deref(), Some("notes"));
}
