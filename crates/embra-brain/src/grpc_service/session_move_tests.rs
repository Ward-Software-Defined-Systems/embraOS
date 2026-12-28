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
    mem: MemDb,
    db: Arc<WardsonDbClient>,
    sessions: Arc<RwLock<SessionManager>>,
    bus: Arc<MirrorBus>,
    turns: Turns,
    /// Every console's questions, as the service keeps them.
    asked: questions::Asked,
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
        store.append_turn("main", &[Message::user("hello"), Message::assistant("hi")], None, None, None).await.unwrap();
        store.create("research").await.unwrap();
        store.append_turn("research", &[Message::user("the plan?"), Message::assistant("Three steps.")], None, None, None).await.unwrap();
        manager.active_session = Some("main".to_string());
        Brain { _server: server, mem, db, sessions: Arc::new(RwLock::new(manager)), bus: MirrorBus::new(), turns: Turns::for_a_test(), asked: questions::Asked::default() }
    }

    /// A console attached to this brain: its stream reads the bus from its
    /// start, as `converse` has it do.
    fn console(&self) -> Console {
        let outlet = Arc::new(self.bus.outlet());
        let (tx, shown) = mpsc::channel(256);
        let reads = mirror::Shown::start(outlet.clone(), self.bus.subscribe(), tx);
        let slots = self.asked.slots();
        let ctx = ServiceCtx {
            db: self.db.clone(),
            session_mgr: self.sessions.clone(),
            in_turn: Arc::new(AtomicBool::new(false)),
            pending_provider: Arc::new(Mutex::new(None)),
            pending_key_setup: slots.key_setup,
            pending_openai_compat_setup: slots.openai_compat_setup,
            pending_session_delete: slots.session_delete,
            pending_backup_restore: slots.backup_restore,
            asked: self.asked.clone(),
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

/// `/sessions restore` and `/sessions delete` say of a session that it is
/// not there when the database says so, and of a look that failed that it
/// failed: an operator who is told that nothing is left gives up a session
/// that can be restored.
#[tokio::test]
async fn a_look_that_failed_is_not_told_as_a_session_that_is_not_there() {
    let brain = Brain::new().await;
    let console = brain.console();
    let store = brain.sessions.read().await.store();
    store.create("gone").await.unwrap();
    store.soft_delete("gone", "finished").await.unwrap();
    brain.mem.put("sessions.odd.meta", serde_json::json!({"name": "odd"}));
    for (what, there) in [("restore", "gone"), ("delete", "research")] {
        for skip in 0..2 {
            brain.mem.fail_calls(&format!("sessions.{there}.meta"), skip, 1);
            let answer = answered(&console.ctx, typed("/sessions", &format!("{what} {there}"))).await;
            brain.mem.fail_calls("", 0, 0);
            assert!(answer.len() == 1 && answer[0].starts_with(&format!("info:Could not check session '{there}': ")), "{what}, call {skip}: {answer:?}");
            assert!(answer[0].ends_with(" Nothing was changed; try again."), "{answer:?}");
        }
        let answer = answered(&console.ctx, typed("/sessions", &format!("{what} odd"))).await;
        assert_eq!(answer, ["info:The record of session 'odd' cannot be read. Nothing was changed."], "{what}");
        let answer = answered(&console.ctx, typed("/sessions", &format!("{what} nowhere"))).await;
        assert!(answer.len() == 1 && answer[0].starts_with("info:Session 'nowhere' does not exist"), "{what}: {answer:?}");
    }
    assert_eq!(store.get_meta("gone").await.unwrap().unwrap().state, SessionState::Deleted, "nothing was restored");
    let answer = answered(&console.ctx, typed("/sessions", "restore gone")).await;
    assert!(answer[0].starts_with("info:Session 'gone' restored"), "{answer:?}");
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

/// A deletion that waits for its reason at another console ends when the
/// consoles move (they move together): its turn would run in the session
/// they moved to. Every console is told, after the move's replay, which
/// would take the line away. A question that is no session's waits on.
#[tokio::test]
async fn a_move_ends_the_deletion_that_waits_at_another_console_and_says_so() {
    let brain = Brain::new().await;
    let first = brain.console();
    let mut second = brain.console();
    *second.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete { name: "notes".to_string(), phase: DeleteFlowPhase::AwaitingReason });
    *second.ctx.pending_backup_restore.lock().await = Some(update::PendingBackupRestore { name: "nightly".to_string() });

    answered(&first.ctx, typed("/switch", "research")).await;
    let told = second.through("info:Session delete flow").await;
    assert_eq!(told[0], "reset:research", "{told:?}");
    let moved = told.iter().position(|word| word == "info:Another console switched to session 'research'.").expect("the move's line");
    assert_eq!(told[moved + 1..], ["info:Session delete flow for 'notes' cancelled: the consoles moved to session 'research'."]);
    assert!(second.ctx.pending_session_delete.lock().await.is_none());
    assert!(second.ctx.pending_backup_restore.lock().await.is_some(), "a restore's confirmation is no session's");
}

/// A console that attached while the first boot's setup ran, and that
/// another console's setup carried past its questions, is answered when its
/// stream reaches the session: the session's replay and its status line, as
/// at any attach, and once.
#[tokio::test]
async fn an_attach_the_setup_passed_by_is_answered_when_the_stream_reaches_the_session() {
    let brain = Brain::new().await;
    let console = brain.console();
    let ctx = &console.ctx;
    let (tx, mut frames) = mpsc::channel(256);
    let door = update::SetupCommands::new(&tx, &ctx.pending_backup_restore, &ctx.login, &ctx.mirror);
    assert_eq!(door.take(ConversationRequest { request_type: Some(attach("")) }).await, None, "the setup answers it with nothing");
    let stop = ctx.turns.stop.subscribe();
    answer_the_attach_passed_by(&door, &tx, ctx, "UTC", "", &stop).await;
    answer_the_attach_passed_by(&door, &tx, ctx, "UTC", "", &stop).await;
    drop((tx, door));
    let mut words = Vec::new();
    while let Some(frame) = frames.recv().await {
        words.push(word(frame.expect("a frame")));
    }
    // This brain's soul is not sealed: its status line is Learning Mode's.
    assert_eq!(
        words,
        ["reset:main", "row:[user] hello", "row:[assistant] hi", "length:2 main", "row:Session 'main' attached (2 messages restored)", "status:Learning Mode — Name: Embra — TZ: Etc/UTC — Brain: opus-5"],
        "once"
    );
}

/// The API's calls change the session every console is in: each moves every
/// console, and says it was a call of the API.
#[tokio::test]
async fn the_apis_calls_move_every_console() {
    let brain = Brain::new().await;
    let mut service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
    service.session_manager = brain.sessions.clone();
    service.swarm = crate::swarm::hub::Hub::new();
    service.asked = brain.asked.clone();
    let (tx, shown) = mpsc::channel(256);
    let mut console = Console {
        ctx: brain.console().ctx,
        shown,
        _reads: mirror::Shown::start(Arc::new(service.mirror.outlet()), service.mirror.subscribe(), tx),
    };

    // A deletion that waits at the console ends with the move.
    *console.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete { name: "notes".to_string(), phase: DeleteFlowPhase::AwaitingReason });
    service.switch_session(tonic::Request::new(SwitchSessionRequest { name: "research".into() })).await.expect("switched");
    let moved = console.through("info:").await;
    assert_eq!(moved[..4], ["reset:research", "row:[user] the plan?", "row:[assistant] Three steps.", "length:2 research"]);
    assert_eq!(moved[5], "info:A call to the API switched to session 'research'.");
    assert_eq!(console.through("info:").await, ["info:Session delete flow for 'notes' cancelled: the consoles moved to session 'research'."]);
    assert!(console.ctx.pending_session_delete.lock().await.is_none());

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
