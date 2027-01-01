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

/// A wait of a test's, which ends on code that never comes to it too. No
/// loaded machine needs that long when it does.
pub(super) async fn within<F: Future>(wait: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(120), wait).await.expect("it comes to an end")
}

/// A brain on a database of its own and in no epoch, its soul not sealed
/// (so `/switch` starts no briefing): session `main` holds an exchange and
/// is the active one, and `research` holds another.
pub(super) struct Brain {
    _server: wiremock::MockServer,
    pub(super) mem: MemDb,
    pub(super) db: Arc<WardsonDbClient>,
    sessions: Arc<RwLock<SessionManager>>,
    pub(super) bus: Arc<MirrorBus>,
    pub(super) turns: Turns,
    /// Every console's questions, as the service keeps them.
    asked: questions::Asked,
}

/// One console: its stream of the service, and what the bus sends it.
pub(super) struct Console {
    pub(super) ctx: Arc<ServiceCtx>,
    shown: mpsc::Receiver<Result<ConversationResponse, Status>>,
    _reads: mirror::Shown,
}

impl Brain {
    pub(super) async fn new() -> Brain {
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

    /// A brain whose soul was sealed a moment ago: a configuration, a soul,
    /// and no session.
    async fn just_sealed() -> Brain {
        let brain = Brain::new().await;
        for name in ["main", "research"] {
            for of in ["meta", "history"] {
                brain.mem.drop_collection(&format!("sessions.{name}.{of}"));
            }
        }
        brain.sessions.write().await.active_session = None;
        brain.mem.put("soul.invariant", serde_json::json!({"_id": "soul", "purpose": "to be there"}));
        brain
    }

    /// A console attached to this brain: its stream reads the bus from its
    /// start, as `converse` has it do.
    pub(super) fn console(&self) -> Console {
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
            learning_aside: false,
        };
        Console { ctx: Arc::new(ctx), shown, _reads: reads }
    }

    async fn active(&self) -> Option<String> {
        self.sessions.read().await.active_session.clone()
    }

    /// How often the database was asked so far.
    async fn calls(&self) -> usize {
        self._server.received_requests().await.expect("recorded").len()
    }

    /// Until a request that came after `before` calls has asked the
    /// database and asks no more: an attach then waits for its console's
    /// screen. No test may count on it: one that is slower than that comes
    /// to the screen later.
    async fn looked(&self, before: usize) {
        within(async {
            let mut seen = before;
            while seen == before || seen != self.calls().await {
                seen = self.calls().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }
}

pub(super) fn word(frame: ConversationResponse) -> String {
    match frame.response_type {
        Some(conversation_response::ResponseType::System(system)) => {
            let kind = match SystemMessageType::try_from(system.msg_type) {
                Ok(SystemMessageType::TranscriptReset) => "reset",
                Ok(SystemMessageType::Reconnection) => "row",
                Ok(SystemMessageType::HistoryLength) => "length",
                Ok(SystemMessageType::Info) => "info",
                Ok(SystemMessageType::Warning) => "warning",
                Ok(SystemMessageType::Error) => "error",
                Ok(SystemMessageType::Notification) => "notification",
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
    within(async {
        let _ = console_request(ConversationRequest { request_type: Some(request) }, &tx, ctx, "UTC", "", &stop).await;
        drop(tx);
        let mut words = Vec::new();
        while let Some(frame) = frames.recv().await {
            words.push(word(frame.expect("a frame")));
        }
        words
    })
    .await
}

pub(super) fn typed(command: &str, args: &str) -> conversation_request::RequestType {
    conversation_request::RequestType::SlashCommand(SlashCommand { command: command.to_string(), args: args.to_string() })
}

pub(super) fn attach(session: &str) -> conversation_request::RequestType {
    conversation_request::RequestType::SessionAttach(SessionAttach { session_name: session.to_string(), mirror: true })
}

/// How the status line begins for a session.
fn status_of(session: &str) -> String {
    format!("status:Operational — Name: Embra — Session: {session} — TZ: ")
}

impl Console {
    /// What the bus sends this console up to the first frame that begins
    /// with `last`.
    async fn through(&mut self, last: &str) -> Vec<String> {
        let mut words = Vec::new();
        loop {
            let frame = within(self.shown.recv()).await.expect("the stream is up").expect("a frame");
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
    has_a_soul(&brain);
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
    within(async {
        while brain.turns.gate.waiting() == 0 && !switch.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(!switch.is_finished(), "the switch waits for the turn that runs");
    assert_eq!(brain.active().await.as_deref(), Some("main"), "nothing changes while the turn runs");
    drop(running);
    let answer = within(switch).await.expect("the switch ends");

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

/// An attach that would change the session waits for the turn that runs, as
/// a switch does. One to the session the consoles are in changes nothing
/// and waits for nothing: a phone that comes back while a turn runs is
/// shown its session at once.
#[tokio::test]
async fn an_attach_that_changes_the_session_waits_for_the_turn_that_runs() {
    let brain = Brain::new().await;
    let console = brain.console();
    let mut other = brain.console();
    let running = brain.turns.gate.enter(Holder::Turn).await;

    for back in ["", "main"] {
        let answer = answered(&console.ctx, attach(back)).await;
        assert_eq!(answer[4], "row:Session 'main' attached (2 messages restored)", "{answer:?}");
    }

    let ctx = console.ctx.clone();
    let elsewhere = tokio::spawn(async move { answered(&ctx, attach("research")).await });
    within(async {
        while brain.turns.gate.waiting() == 0 && !elsewhere.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(brain.active().await.as_deref(), Some("main"), "nothing changes while the turn runs");
    assert!(!elsewhere.is_finished(), "the attach waits for the turn that runs");
    drop(running);
    let answer = within(elsewhere).await.expect("the attach ends");

    assert_eq!(answer[..2], ["info:A turn is running on this instance. The session changes after it.", "reset:research"]);
    assert_eq!(brain.active().await.as_deref(), Some("research"));
    assert_eq!(other.through("info:").await.last().map(String::as_str), Some("info:Another console attached session 'research'."));
    assert_eq!(brain.turns.gate.held_by(), None, "and the gate is free once the consoles have moved");
}

/// Learning Mode's own session as `save_learning_history` leaves it: its
/// record names no provider, which reads as Anthropic, the one that leads
/// this brain.
fn learning_was_saved(brain: &Brain) {
    let at = "2026-10-01T00:00:00Z";
    brain.mem.put("sessions.learning.history", serde_json::json!({"_id": "learning", "turns": [{"role": "user", "content": "hello"}], "completed_at": at}));
    brain.mem.put("sessions.learning.meta", serde_json::json!({"_id": "learning", "name": "learning", "state": "Closed", "created_at": at, "last_active": at}));
}

/// Gives the machine a sealed soul: one without makes no session.
fn has_a_soul(brain: &Brain) {
    brain.mem.put("soul.invariant", serde_json::json!({"_id": "soul", "soul": {}}));
}

/// The service the API's calls come to, with this brain's sessions,
/// consoles and questions.
fn api(brain: &Brain) -> BrainGrpcService {
    let mut service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
    service.session_manager = brain.sessions.clone();
    service.swarm = crate::swarm::hub::Hub::new();
    service.asked = brain.asked.clone();
    service.mirror = brain.bus.clone();
    service.turn_gate = brain.turns.gate.clone();
    service
}

/// A console's whole conversation, over the service itself, on a machine
/// that is set up and has no soul, and whose provider cannot be built. It is
/// told why and what helps, its attach makes no session, its commands are
/// answered, and its message ends the conversation: the one that follows by
/// itself is told the same, since Learning Mode begins there.
#[tokio::test]
async fn a_console_whose_learning_mode_cannot_begin_is_told_why_and_comes_back_to_it() {
    use embra_common::proto::brain::{UserMessage, brain_service_client::BrainServiceClient, brain_service_server::BrainServiceServer};
    let brain = Brain::new().await;
    for name in ["main", "research"] {
        for of in ["meta", "history"] {
            brain.mem.drop_collection(&format!("sessions.{name}.{of}"));
        }
    }
    let mut config = brain.mem.docs("config.system").remove(0);
    config["api_provider"] = serde_json::json!("lm_studio");
    brain.mem.put("config.system", config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
    let serving = tokio::spawn(tonic::transport::Server::builder().add_service(BrainServiceServer::new(service)).serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)));
    let mut client = BrainServiceClient::connect(format!("http://127.0.0.1:{port}")).await.unwrap();
    for time in ["the first", "the next"] {
        let (sends, requests) = mpsc::channel(8);
        let mut shown = client.converse(tokio_stream::wrappers::ReceiverStream::new(requests)).await.unwrap().into_inner();
        let ask = async |request| sends.send(ConversationRequest { request_type: Some(request) }).await.unwrap();
        ask(attach("")).await;
        let told = word(within(shown.message()).await.unwrap().expect("the console is told"));
        assert!(told.starts_with("error:Learning Mode could not go on") && told.contains("LM Studio") && told.contains("/provider --setup"), "{time}: {told}");
        ask(typed("/help", "")).await;
        let answered = word(within(shown.message()).await.unwrap().expect("a command is answered"));
        assert!(answered.starts_with("info:"), "{time}: nothing for the attach before it: {answered}");
        ask(conversation_request::RequestType::UserMessage(UserMessage { content: "hello?".into(), ..Default::default() })).await;
        let ended = word(within(shown.message()).await.unwrap().expect("its message is answered"));
        assert!(ended.starts_with("warning:No soul is sealed"), "{time}: {ended}");
        assert!(within(shown.message()).await.unwrap().is_none(), "{time}: and its conversation ends");
    }
    assert!(brain.mem.docs("sessions.main.meta").is_empty(), "no session was made");
    serving.abort();
}

/// The way out for a machine whose provider refuses every call before its
/// soul is sealed, over the service itself: `/provider` is answered, with a
/// status line that still says Learning Mode, the provider it is changed to
/// is the one Learning Mode goes on with, and no session is made on the way.
/// Where another console seals the soul while it is set aside here, the
/// message that was to go on with it is a turn of no session.
#[tokio::test]
async fn learning_mode_is_set_aside_for_provider_and_goes_on_with_the_one_that_works() {
    use embra_common::proto::brain::{UserMessage, brain_service_client::BrainServiceClient, brain_service_server::BrainServiceServer};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::{any, method}};
    let (refuses, works) = (MockServer::start().await, MockServer::start().await);
    Mock::given(any()).respond_with(ResponseTemplate::new(401).set_body_string("revoked")).mount(&refuses).await;
    let frame = serde_json::json!({"id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {"content": "Who are you?"}, "finish_reason": "stop"}]});
    let models = serde_json::json!({"object": "list", "data": [{"id": "scripted", "object": "model"}, {"id": "another", "object": "model"}]});
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(models)).mount(&works).await;
    Mock::given(any()).respond_with(ResponseTemplate::new(200).set_body_raw(format!("data: {frame}\n\ndata: [DONE]\n\n"), "text/event-stream")).mount(&works).await;
    let brain = Brain::new().await;
    for name in ["main", "research"] {
        for of in ["meta", "history"] {
            brain.mem.drop_collection(&format!("sessions.{name}.{of}"));
        }
    }
    let speak_to = |server: &MockServer| {
        let mut config = brain.mem.docs("config.system").remove(0);
        config["api_provider"] = serde_json::json!("lm_studio");
        config["openai_compat"] = serde_json::json!({"lm_studio_endpoint": server.uri(), "lm_studio_model": "scripted"});
        brain.mem.put("config.system", config);
    };
    speak_to(&refuses);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
    let serving = tokio::spawn(tonic::transport::Server::builder().add_service(BrainServiceServer::new(service)).serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)));
    let mut client = BrainServiceClient::connect(format!("http://127.0.0.1:{port}")).await.unwrap();

    let (sends, requests) = mpsc::channel(8);
    let mut shown = client.converse(tokio_stream::wrappers::ReceiverStream::new(requests)).await.unwrap().into_inner();
    let ask = async |request| sends.send(ConversationRequest { request_type: Some(request) }).await.unwrap();
    let mut until = async |part: &str| {
        let mut seen = Vec::new();
        loop {
            let one = word(within(shown.message()).await.unwrap().unwrap_or_else(|| panic!("the conversation ended before {part:?}: {seen:?}")));
            if one.contains(part) {
                return;
            }
            seen.push(one);
        }
    };
    until("Brain error").await;
    ask(typed("/provider", "")).await;
    until("Learning Mode is set aside").await;
    until("Active provider").await;
    speak_to(&works);
    ask(conversation_request::RequestType::UserMessage(UserMessage { content: "go on".into(), ..Default::default() })).await;
    until("Learning Mode goes on").await;
    assert!(within(shown.message()).await.unwrap().is_none(), "the conversation ends with it");

    let (sends, requests) = mpsc::channel(8);
    let mut shown = client.converse(tokio_stream::wrappers::ReceiverStream::new(requests)).await.unwrap().into_inner();
    let ask = async |request| sends.send(ConversationRequest { request_type: Some(request) }).await.unwrap();
    let mut until = async |part: &str| {
        let mut seen = Vec::new();
        while !seen.last().is_some_and(|one: &String| one.contains(part)) {
            seen.push(word(within(shown.message()).await.unwrap().unwrap_or_else(|| panic!("the next one ended before {part:?}: {seen:?}"))));
        }
        seen
    };
    until("Who are you?").await;
    assert!(brain.mem.docs("sessions.main.meta").is_empty(), "no session was made");

    let asked = works.received_requests().await.unwrap().len();
    ask(typed("/provider", "")).await;
    until("Learning Mode is set aside").await;
    ask(typed("/model", "another")).await;
    let told = until("status:").await;
    assert!(told.last().unwrap().starts_with("status:Learning Mode") && told.last().unwrap().contains("Brain: another"), "{told:?}");
    brain.mem.put("soul.invariant", serde_json::json!({"_id": "soul", "purpose": "to be there"}));
    ask(conversation_request::RequestType::UserMessage(UserMessage { content: "My name is Wren".into(), ..Default::default() })).await;
    let told = until("The soul was sealed at another console meanwhile").await;
    assert!(told.last().unwrap().starts_with("warning:"), "{told:?}");
    assert!(within(shown.message()).await.unwrap().is_none(), "the conversation ends with it");
    let chats = works.received_requests().await.unwrap()[asked..].iter().filter(|call| call.method.as_str() == "POST").count();
    assert_eq!(chats, 0, "no model was asked");
    serving.abort();
}

fn to(session: &str) -> tonic::Request<SwitchSessionRequest> {
    tonic::Request::new(SwitchSessionRequest { name: session.into() })
}

/// An attach that is refused is refused at once, whatever runs: it waits
/// for no turn to be told what was known before.
#[tokio::test]
async fn an_attach_that_is_refused_waits_for_nothing() {
    let brain = Brain::new().await;
    let console = brain.console();
    learning_was_saved(&brain);
    brain.mem.put("sessions.bare.history", serde_json::json!({"session_name": "bare", "format_version": 2, "turns": [{"role": "user", "content": "hello"}]}));
    let store = brain.sessions.read().await.store();
    store.create("gone").await.unwrap();
    store.soft_delete("gone", "finished").await.unwrap();
    let mut elsewhere = brain.mem.docs("sessions.research.meta").remove(0);
    elsewhere["provider"] = serde_json::json!("gemini");
    brain.mem.put("sessions.research.meta", elsewhere);
    let running = brain.turns.gate.enter(Holder::Turn).await;

    for (session, why) in [
        ("gone", "error:Session 'gone' is deleted (grace period)"),
        ("research", "error:Session 'research' "),
        ("learning", "error:Learning session is read-only."),
        // Names of no session there is, which none may be made with.
        ("epoch-one", "error:Could not create session 'epoch-one'"),
        ("a.b", "error:Could not create session 'a.b'"),
        ("bare", "error:Could not create session 'bare': there is a history"),
    ] {
        let ctx = console.ctx.clone();
        let asked = tokio::spawn(async move { answered(&ctx, attach(session)).await });
        within(async {
            while brain.turns.gate.waiting() == 0 && !asked.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(asked.is_finished(), "{session}: refused while the turn runs");
        let answer = asked.await.unwrap();
        assert!(answer.len() == 1 && answer[0].starts_with(why), "{answer:?}");
    }
    drop(running);
    assert_eq!(brain.active().await.as_deref(), Some("main"));
}

/// An attach that cannot see whether its session is deleted is refused: one
/// that went on would make a session active that the database removes, and
/// no turn asks again.
#[tokio::test]
async fn an_attach_that_cannot_see_whether_its_session_is_deleted_is_refused() {
    let brain = Brain::new().await;
    let console = brain.console();
    let store = brain.sessions.read().await.store();
    store.create("gone").await.unwrap();
    store.soft_delete("gone", "finished").await.unwrap();
    for skip in 0..2 {
        brain.mem.fail_calls("sessions.gone.meta", skip, 1);
        let answer = answered(&console.ctx, attach("gone")).await;
        brain.mem.fail_calls("", 0, 0);
        assert!(answer.len() == 1 && answer[0].starts_with("error:Could not check session 'gone': "), "call {skip}: {answer:?}");
        assert_eq!(brain.active().await.as_deref(), Some("main"), "call {skip}");
    }
}

/// A console whose own stream and what it is shown of the others' moves
/// share one sink, as `converse` has it, that takes a frame at a time.
fn slow_console(brain: &Brain) -> (Console, mpsc::Sender<Result<ConversationResponse, Status>>) {
    let mut console = brain.console();
    let (tx, shown) = mpsc::channel(1);
    console._reads = mirror::Shown::start(console.ctx.mirror.clone(), brain.bus.subscribe(), tx.clone());
    console.shown = shown;
    (console, tx)
}

/// A request of a console's whose answers go into the sink it is shown the
/// others' moves in.
fn asks(console: &Console, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, request: conversation_request::RequestType) -> tokio::task::JoinHandle<std::ops::ControlFlow<()>> {
    let (ctx, tx, stop) = (console.ctx.clone(), tx.clone(), console.ctx.turns.stop.subscribe());
    tokio::spawn(async move { console_request(ConversationRequest { request_type: Some(request) }, &tx, &ctx, "UTC", "", &stop).await })
}

/// What a console is sent of session `main` by an attach, and of `research`
/// by another console's switch.
const OF_MAIN: [&str; 6] = ["reset:main", "row:[user] hello", "row:[assistant] hi", "length:2 main", "row:Session 'main' attached (2 messages restored)", "status:"];
const OF_RESEARCH: [&str; 6] = ["reset:research", "row:[user] the plan?", "row:[assistant] Three steps.", "length:2 research", "status:", "info:Another console switched to session 'research'."];

fn begin_with(words: &[String], heads: &[&str]) -> bool {
    words.len() == heads.len() && words.iter().zip(heads).all(|(word, head)| word.starts_with(head))
}

/// A console that is slow to take its session is sent it whole, down to the
/// status line, before the move another console makes meanwhile: it ends in
/// the session every console is in, and no row of the one stands among the
/// other's.
#[tokio::test]
async fn a_console_is_sent_one_session_at_a_time() {
    let brain = Brain::new().await;
    let other = brain.console();
    let (mut slow, tx) = slow_console(&brain);

    let attached = asks(&slow, &tx, attach(""));
    let mut words = vec![word(within(slow.shown.recv()).await.unwrap().unwrap())];
    answered(&other.ctx, typed("/switch", "research")).await;
    words.extend(slow.through("info:").await);
    assert!(begin_with(&words, &[OF_MAIN, OF_RESEARCH].concat()), "{words:?}");
    let _ = within(attached).await.unwrap();

    // A command of its own waits for the session it is being sent, and
    // passes over the move after that, which was made before it.
    for (moves, command, args, now, answer) in [
        (["main", "research"], "/switch", "main", Some("main"), ["reset:main", "row:[user] hello", "row:[assistant] hi", "length:2 main", "info:Switched to session 'main'"].as_slice()),
        (["research", "main"], "/new", "notes", Some("notes"), &["reset:notes", "length:0 notes", "info:Created and switched to session 'notes'"]),
        (["main", "research"], "/close", "", None, &["info:Closed session 'research'"]),
    ] {
        for session in moves {
            answered(&other.ctx, typed("/switch", session)).await;
        }
        // A session is made on a machine with a soul alone; the moves before
        // it would brief there.
        if command == "/new" {
            has_a_soul(&brain);
        }
        let own = asks(&slow, &tx, typed(command, args));
        within(async {
            while brain.active().await.as_deref() != now {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let words = slow.sent_before_a_mark(&brain.bus, "mark").await;
        assert_eq!((words[0].as_str(), words[5].as_str()), (format!("reset:{}", moves[0]).as_str(), format!("info:Another console switched to session '{}'.", moves[0]).as_str()), "{words:?}");
        let status = status_of(now.unwrap_or("<none>"));
        assert!(begin_with(&words[6..], &[answer, &[status.as_str()]].concat()), "{command}: {words:?}");
        let _ = within(own).await.unwrap();
        brain.mem.drop_collection("soul.invariant");
    }

    // So does an attach of its own: what it attached to is the last session
    // it is sent.
    for session in ["main", "notes"] {
        answered(&other.ctx, typed("/switch", session)).await;
    }
    let before = brain.calls().await;
    let own = asks(&slow, &tx, attach("research"));
    brain.looked(before).await;
    let words = slow.through("row:Session 'research' attached").await;
    assert_eq!(words[0], "reset:main", "{words:?}");
    assert_eq!(slow.through("status:").await.len(), 1);
    assert_eq!(slow.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0]);
    let _ = within(own).await.unwrap();
}

/// An attach passes over the moves made before it once it sends its console
/// a session, and not before: a console whose attach is refused on its way
/// is still shown where the others have gone.
#[tokio::test]
async fn a_move_is_shown_to_a_console_whose_attach_is_refused_on_its_way() {
    let brain = Brain::new().await;
    let other = brain.console();

    // It has looked at the session the consoles were in, has to look again
    // since they were moved, and cannot.
    let mut console = brain.console();
    let whole = console.ctx.mirror.replaying().await;
    let before = brain.calls().await;
    let ctx = console.ctx.clone();
    let asked = tokio::spawn(async move { answered(&ctx, attach("")).await });
    brain.looked(before).await;
    answered(&other.ctx, typed("/switch", "research")).await;
    brain.mem.fail("sessions.research.meta", true);
    drop(whole);
    let answer = within(asked).await.unwrap();
    assert!(answer.len() == 1 && answer[0].starts_with("error:Could not check session 'research'"), "{answer:?}");
    let words = console.sent_before_a_mark(&brain.bus, "mark").await;
    assert!(begin_with(&words, &OF_RESEARCH), "{words:?}");
    brain.mem.fail("sessions.research.meta", false);

    // The session it was to make cannot be made, while its console is still
    // being sent the first of two moves.
    let (mut slow, tx) = slow_console(&brain);
    brain.mem.fail_writes("sessions.notes.history", true);
    for session in ["main", "research"] {
        answered(&other.ctx, typed("/switch", session)).await;
    }
    has_a_soul(&brain);
    let before = brain.calls().await;
    let asked = asks(&slow, &tx, attach("notes"));
    brain.looked(before).await;
    let mut words = slow.sent_before_a_mark(&brain.bus, "mark").await;
    let refused = |word: &String| word.starts_with("error:Could not create session 'notes'");
    if !words.iter().any(refused) {
        words.extend(slow.through("error:").await);
    }
    let _ = within(asked).await.unwrap();
    words.remove(words.iter().position(refused).expect("the attach is refused"));
    assert_eq!((words.len(), words[0].as_str(), words[6].as_str()), (12, "reset:main", "reset:research"), "{words:?}");
}

/// An attach to the session the consoles are in waits for nothing, so
/// another console can move them all between its look and its replay: it
/// looks again, and never shows a session they have left.
#[tokio::test]
async fn an_attach_lands_where_the_consoles_are_when_it_is_answered() {
    let brain = Brain::new().await;
    let console = brain.console();
    let other = brain.console();
    let calls = async || brain._server.received_requests().await.expect("recorded").len();

    // Held as another console's move holds it: the attach comes no further
    // than its looks.
    let whole = console.ctx.mirror.replaying().await;
    let before = calls().await;
    let ctx = console.ctx.clone();
    let attached = tokio::spawn(async move { answered(&ctx, attach("")).await });
    within(async {
        while calls().await == before {
            tokio::task::yield_now().await;
        }
    })
    .await;
    answered(&other.ctx, typed("/switch", "research")).await;
    drop(whole);

    let answer = within(attached).await.unwrap();
    assert_eq!(answer[0], "reset:research", "{answer:?}");
    assert_eq!(answer[4], "row:Session 'research' attached (2 messages restored)");
}

/// The brain has one active session: an attach that changed it takes the
/// other consoles along also where it could not read the history, with
/// nothing to replay.
#[tokio::test]
async fn an_attach_whose_history_cannot_be_read_takes_the_other_consoles_along() {
    let brain = Brain::new().await;
    let console = brain.console();
    let mut other = brain.console();
    brain.mem.fail_calls("sessions.research.history", 0, 1);

    let answer = answered(&console.ctx, attach("research")).await;
    assert!(answer[0].starts_with("error:Session 'research' attached, but its history could not be loaded"), "{answer:?}");
    assert_eq!(brain.active().await.as_deref(), Some("research"));
    let moved = other.through("info:").await;
    assert_eq!(moved[..2], ["reset:research", "length:0 research"]);
    assert!(moved[2].starts_with(&status_of("research")), "{moved:?}");
    assert_eq!(moved[3], "info:Another console attached session 'research', whose history could not be loaded.");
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
    *second.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete { name: "notes".to_string() });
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
    answer_the_attach(door.attach_passed_by(), &tx, ctx, "UTC", "", &stop).await;
    answer_the_attach(door.attach_passed_by(), &tx, ctx, "UTC", "", &stop).await;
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

/// Whose session it is could not be read, or which provider is active: that
/// is no word of Anthropic's. The console is told that the look failed, and
/// stays where it is.
#[tokio::test]
async fn a_provider_that_could_not_be_read_is_no_other_provider() {
    let brain = Brain::new().await;
    let console = brain.console();
    for (unread, what) in [("config.system", "the stored configuration could not be read"), ("sessions.research.meta", "")] {
        brain.mem.fail(unread, true);
        for asked in [typed("/switch", "research"), attach("research")] {
            let told = answered(&console.ctx, asked).await;
            assert!(told.iter().any(|word| word.contains("Could not") && word.contains("try again") && word.contains(what)), "{unread}: {told:?}");
            assert!(!told.iter().any(|word| word.contains("was recorded under")), "{unread}: {told:?}");
        }
        assert_eq!(brain.active().await.as_deref(), Some("main"), "{unread}");
        brain.mem.fail(unread, false);
    }
    let unread = {
        brain.mem.fail("sessions.research.meta", true);
        check_session_provider(&brain.db, "research").await
    };
    assert!(matches!(&unread, Err(NotItsProvider::Unread(why)) if why.contains("its record could not be read")), "{unread:?}");
    // One that is there and names none is of the time before sessions named one.
    assert_eq!(check_session_provider(&brain.db, "never-made").await, Ok(()));
}

/// A configuration that could not be read is no machine that was never set
/// up, and no instance called Embra on Anthropic's model. The commands that
/// work on it say so and change nothing, and a status line leaves out what it
/// does not know, so that a console goes on showing what it shows.
#[tokio::test]
async fn a_configuration_that_could_not_be_read_is_said_and_not_made_up() {
    let brain = Brain::new().await;
    let console = brain.console();
    assert!(status_line_now(&brain.db, "UTC", Some("research")).await.starts_with("Operational — Name: Embra — Session: research — TZ: "));
    brain.mem.fail("config.system", true);

    assert_eq!(status_line_now(&brain.db, "UTC", Some("research")).await, "Operational — Session: research — TZ: UTC");
    for (command, args) in [("/provider", ""), ("/provider", "gemini"), ("/provider", "--setup"), ("/provider", "--setup ollama"), ("/continue", ""), ("/github-token", "made-up-value"), ("/git-token", "git.example.org made-up-value")] {
        let told = answered(&console.ctx, typed(command, args)).await;
        assert!(told.iter().any(|word| word.starts_with("error:") || word.starts_with("info:")) && told.iter().any(|word| word.contains("could not be read") && word.contains("try again")), "{command} {args}: {told:?}");
        assert!(!told.iter().any(|word| word.contains("setup wizard") || word.contains("anthropic") || word.contains("Embra")), "{command} {args}: {told:?}");
    }
    assert!(console.ctx.pending_openai_compat_setup.lock().await.is_none() && console.ctx.pending_key_setup.lock().await.is_none(), "nothing is asked");

    brain.mem.fail("config.system", false);
    brain.mem.drop_collection("config.system");
    let told = answered(&console.ctx, typed("/provider", "")).await;
    assert!(told.iter().any(|word| word.contains("No configuration is stored yet")), "{told:?}");
}

/// A removal that was not stored leaves the token in use, and says that; and
/// the word is the word in any case of its letters: "Remove" became the
/// token, in the place of the one that worked.
#[tokio::test]
async fn a_token_that_was_not_removed_is_said_to_be_in_use() {
    let brain = Brain::new().await;
    let console = brain.console();
    let mut config = brain.mem.docs("config.system").remove(0);
    config["github_token"] = serde_json::json!("made-up-one");
    config["git_tokens"] = serde_json::json!({"git.example.org": "made-up-two"});
    brain.mem.put("config.system", config);
    for (reads, why) in [(false, "the stored configuration could not be read ("), (true, "the configuration could not be stored (")] {
        brain.mem.fail("config.system", !reads);
        brain.mem.fail_writes("config.system", reads);
        for (command, args) in [("/github-token", "Remove"), ("/git-token", "git.example.org REMOVE")] {
            let told = answered(&console.ctx, typed(command, args)).await;
            assert!(told.iter().any(|word| word.contains(&format!("The token was not removed and is still in use: {why}"))), "{command} {args}: {told:?}");
        }
        brain.mem.fail("config.system", false);
        brain.mem.fail_writes("config.system", false);
    }
    let stored = |field: &str| brain.mem.docs("config.system")[0][field].clone();
    assert_eq!((stored("github_token"), stored("git_tokens")), (serde_json::json!("made-up-one"), serde_json::json!({"git.example.org": "made-up-two"})));
    let told = answered(&console.ctx, typed("/git-token", "git.example.org Remove")).await;
    assert!(told.iter().any(|word| word.contains("Git token for git.example.org removed.")), "{told:?}");
    assert!(stored("git_tokens").is_null());
}

/// A native model that another release stored is none this one can load:
/// a switch to it says so, where the first turn was refused.
#[tokio::test]
async fn a_switch_to_a_native_model_of_another_release_says_so() {
    let brain = Brain::new().await;
    let console = brain.console();
    let mut config = brain.mem.docs("config.system").remove(0);
    config["openai_compat"] = serde_json::json!({"native_model": "a-model-of-another-release"});
    brain.mem.put("config.system", config);
    let told = answered(&console.ctx, typed("/provider", "native")).await;
    assert!(told.iter().any(|word| word.starts_with("error:Not switched: a-model-of-another-release, ") && word.contains("not in this release's catalogue")), "{told:?}");
    assert_ne!(brain.mem.docs("config.system")[0]["api_provider"], "native");
}

/// The web console and the display console are two on any machine with a
/// display, and both come out of Learning Mode in the moment the soul is
/// sealed. One attach makes `main`, once, and the other finds it.
#[tokio::test]
async fn consoles_that_come_out_of_learning_mode_together_are_in_one_main() {
    let brain = Brain::just_sealed().await;
    let (one, other) = (brain.console(), brain.console());

    let (first, second) = tokio::join!(answered(&one.ctx, attach("")), answered(&other.ctx, attach("")));

    for told in [first, second] {
        assert!(told.contains(&"row:Session 'main' attached (0 messages restored)".to_string()), "{told:?}");
        assert!(!told.iter().any(|word| word.starts_with("error:")), "{told:?}");
    }
    assert_eq!(brain.active().await.as_deref(), Some("main"));
    assert_eq!((brain.mem.docs("sessions.main.meta").len(), brain.mem.docs("sessions.main.history").len()), (1, 1), "no second pair of documents");
}

/// A console that comes out of Learning Mode is in a session as after any
/// attach, over the service itself: in the one another console made
/// meanwhile, in `main` where there is none, and in none where `main` was
/// deleted before the soul was sealed again.
#[tokio::test]
async fn a_console_that_comes_out_of_learning_mode_lands_where_an_attach_does() {
    use embra_common::proto::brain::{UserMessage, brain_service_client::BrainServiceClient, brain_service_server::BrainServiceServer};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
    let model = MockServer::start().await;
    let frame = serde_json::json!({"id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": {"content": "Who are you?"}, "finish_reason": "stop"}]});
    Mock::given(any()).respond_with(ResponseTemplate::new(200).set_body_raw(format!("data: {frame}\n\ndata: [DONE]\n\n"), "text/event-stream")).mount(&model).await;
    for (before, told, active) in [
        ("another console made work", "Session 'work' attached", "work"),
        ("no session is there", "Session 'main' attached", "main"),
        ("main is deleted", "Session 'main' is deleted", ""),
    ] {
        let brain = Brain::just_sealed().await;
        brain.mem.drop_collection("soul.invariant");
        let mut config = brain.mem.docs("config.system").remove(0);
        config["api_provider"] = serde_json::json!("lm_studio");
        config["openai_compat"] = serde_json::json!({"lm_studio_endpoint": model.uri(), "lm_studio_model": "scripted"});
        brain.mem.put("config.system", config);
        if before == "main is deleted" {
            let store = brain.sessions.read().await.store();
            store.create("main").await.unwrap();
            store.soft_delete("main", "to begin again").await.unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let service = BrainGrpcService::new((*brain.db).clone(), "UTC".to_string(), String::new(), mpsc::channel(1).1);
        let sessions = service.session_manager.clone();
        let serving = tokio::spawn(tonic::transport::Server::builder().add_service(BrainServiceServer::new(service)).serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)));
        let mut client = BrainServiceClient::connect(format!("http://127.0.0.1:{port}")).await.unwrap();
        let (sends, requests) = mpsc::channel(8);
        let mut shown = client.converse(tokio_stream::wrappers::ReceiverStream::new(requests)).await.unwrap().into_inner();
        let mut until = async |part: &str| {
            let mut seen = Vec::new();
            while !seen.last().is_some_and(|one: &String| one.contains(part)) {
                seen.push(word(within(shown.message()).await.unwrap().unwrap_or_else(|| panic!("{before}: the conversation ended before {part:?}: {seen:?}"))));
            }
        };
        until("Who are you?").await;

        brain.mem.put("soul.invariant", serde_json::json!({"_id": "soul", "purpose": "to be there"}));
        if before == "another console made work" {
            client.create_session(tonic::Request::new(CreateSessionRequest { name: "work".into() })).await.unwrap();
        }
        let answer = UserMessage { content: "My name is Wren".into(), ..Default::default() };
        sends.send(ConversationRequest { request_type: Some(conversation_request::RequestType::UserMessage(answer)) }).await.unwrap();
        until(told).await;
        // Behind the attach, which begins a console's transcript anew.
        until("Your message was sent to no model").await;

        assert_eq!(sessions.read().await.active_session.as_deref().unwrap_or_default(), active, "{before}");
        assert_eq!(brain.mem.docs("sessions.main.meta").len(), usize::from(before != "another console made work"), "{before}");
        serving.abort();
    }
}

/// Learning Mode's session takes no turn. Whichever way it is asked for,
/// the consoles stay where they are.
#[tokio::test]
async fn nobody_goes_into_learning_modes_session() {
    let brain = Brain::new().await;
    learning_was_saved(&brain);
    let console = brain.console();
    let mut other = brain.console();
    for request in [typed("/switch", "learning"), attach("learning")] {
        let answer = answered(&console.ctx, request).await;
        assert!(answer.len() == 1 && answer[0].ends_with(":Learning session is read-only. Use /soul to view the sealed soul document."), "{answer:?}");
    }
    let refused = api(&brain).switch_session(to("learning")).await.expect_err("refused");
    assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, "Learning session is read-only. Use /soul to view the sealed soul document."));
    assert_eq!(brain.active().await.as_deref(), Some("main"));
    assert_eq!(other.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0]);
}

/// A call of the API to a session that is not there, or cannot be read,
/// fails and changes nothing: the consoles stay in the session they are in.
#[tokio::test]
async fn a_switch_of_the_api_that_fails_leaves_the_consoles_where_they_are() {
    let brain = Brain::new().await;
    let (service, mut console) = (api(&brain), brain.console());
    let store = brain.sessions.read().await.store();
    let state = async |name: &str| store.get_meta(name).await.unwrap().unwrap().state;
    store.create("removed").await.unwrap();
    // As a deleted session is once the database removed its documents.
    brain.mem.clear("sessions.removed.meta");
    let as_it_was = brain.mem.docs("sessions.research.meta");

    for (name, failing, code) in [
        ("nowhere", None, tonic::Code::NotFound),
        ("removed", None, tonic::Code::NotFound),
        ("research", Some("sessions.research.meta"), tonic::Code::Internal),
        ("research", Some("sessions.research.history"), tonic::Code::Internal),
    ] {
        failing.inspect(|collection| brain.mem.fail(collection, true));
        let refused = service.switch_session(to(name)).await.expect_err("it fails");
        failing.inspect(|collection| brain.mem.fail(collection, false));
        assert_eq!(refused.code(), code, "{name}, {failing:?}: {refused}");
        assert_eq!((brain.active().await.as_deref(), state("main").await), (Some("main"), SessionState::Active), "{name}, {failing:?}");
        assert_eq!(brain.mem.docs("sessions.research.meta"), as_it_was, "{name}, {failing:?}: nor is the other session changed");
    }
    // One whose documents the database removes while the call waits for the
    // turn that runs is not there either.
    store.create("ending").await.unwrap();
    let running = brain.turns.gate.enter(Holder::Turn).await;
    let waiting = tokio::spawn({
        let service = api(&brain);
        async move { service.switch_session(to("ending")).await.map(|_| ()) }
    });
    while brain.turns.gate.waiting() == 0 && !waiting.is_finished() {
        tokio::task::yield_now().await;
    }
    // One that is not there now is refused at once, whatever runs.
    let refused = within(service.switch_session(to("nowhere"))).await.expect_err("there is none");
    assert_eq!(refused.code(), tonic::Code::NotFound, "{refused}");
    for of in ["meta", "history"] {
        brain.mem.clear(&format!("sessions.ending.{of}"));
    }
    drop(running);
    let refused = waiting.await.unwrap().expect_err("it is not there any more");
    assert_eq!((refused.code(), brain.active().await.as_deref()), (tonic::Code::NotFound, Some("main")), "{refused}");
    assert_eq!(console.sent_before_a_mark(&brain.bus, "mark").await, [] as [&str; 0]);

    // The one that goes through leaves the former session, and a second
    // one to the same session does not.
    for _ in 0..2 {
        service.switch_session(to("research")).await.expect("switched");
        assert_eq!((state("main").await, state("research").await), (SessionState::Detached, SessionState::Active));
    }
}

/// The API's calls change the session every console is in: each moves every
/// console, and says it was a call of the API.
#[tokio::test]
async fn the_apis_calls_move_every_console() {
    let brain = Brain::new().await;
    let service = api(&brain);
    let mut console = brain.console();

    // A deletion that waits at the console ends with the move.
    *console.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete { name: "notes".to_string() });
    service.switch_session(to("research")).await.expect("switched");
    let moved = console.through("info:").await;
    assert_eq!(moved[..4], ["reset:research", "row:[user] the plan?", "row:[assistant] Three steps.", "length:2 research"]);
    assert_eq!(moved[5], "info:A call to the API switched to session 'research'.");
    assert_eq!(console.through("info:").await, ["info:Session delete flow for 'notes' cancelled: the consoles moved to session 'research'."]);
    assert!(console.ctx.pending_session_delete.lock().await.is_none());

    service.close_session(tonic::Request::new(CloseSessionRequest {})).await.expect("closed");
    let moved = console.through("info:").await;
    assert!(moved[0].starts_with(&status_of("<none>")), "{moved:?}");
    assert_eq!(moved[1], "info:A call to the API closed session 'research'. No session is attached now: /switch <name> or /new <name>.");

    let create = || service.create_session(tonic::Request::new(CreateSessionRequest { name: "notes".into() }));
    let refused = create().await.unwrap_err();
    assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, no_session_before_the_seal(&brain.db).await.unwrap()));
    assert_eq!(brain.active().await, None);
    has_a_soul(&brain);
    create().await.expect("created");
    let moved = console.through("info:").await;
    assert_eq!(moved[..2], ["reset:notes", "length:0 notes"]);
    assert_eq!(moved[3], "info:A call to the API created session 'notes' and switched to it.");
    assert_eq!(brain.active().await.as_deref(), Some("notes"));
}
