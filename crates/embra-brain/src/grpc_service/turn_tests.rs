//! Whole turns through `handle_request`, between a model server and a
//! database that are one mock: what a turn asks the model, what it writes
//! and what it tells the client. The provider is the LM Studio preset
//! pointed at the mock. The database answers 404 to what a test did not
//! mount, which is "no such document"; the instance has a soul, since no
//! turn runs without one. The session's two documents are kept as the
//! database keeps them: a query answers what the last write left, so a
//! second turn reads what the first one saved.
//!
//! A message stays under `knowledge::enrichment`'s minimum length, so no
//! turn here asks the knowledge graph anything.

use super::*;
use embra_common::proto::brain::conversation_response::ResponseType;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// The session every turn here runs in.
const SESSION: &str = "main";
/// Where the LM Studio preset sends a model call.
pub(super) const CHAT: &str = "/v1/chat/completions";

fn data(v: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"ok": true, "meta": {}, "data": v}))
}

/// One frame of the OpenAI-compatible stream.
pub(super) fn chunk(delta: Value, finish: Option<&str>) -> String {
    let frame = json!({
        "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "scripted",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    format!("data: {frame}\n\n")
}

pub(super) fn stream(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

/// The model answers `text` and ends its turn.
pub(super) fn says(text: &str) -> ResponseTemplate {
    stream(format!(
        "{}{}data: [DONE]\n\n",
        chunk(json!({"content": text}), None),
        chunk(json!({}), Some("stop"))
    ))
}

/// The model answers `text`, and the server says why it ended.
pub(super) fn ends(text: &str, reason: &str) -> ResponseTemplate {
    stream(format!("{}{}data: [DONE]\n\n", chunk(json!({"content": text}), None), chunk(json!({}), Some(reason))))
}

/// The model answers `text` and ends its turn, and the server says how
/// large the request was, as Ollama and LM Studio do when asked: one more
/// chunk after the finish reason, with no choice and a `usage`.
pub(super) fn says_counted(text: &str, prompt_tokens: u64) -> ResponseTemplate {
    stream(format!(
        "{}{}data: {}\n\ndata: [DONE]\n\n",
        chunk(json!({"content": text}), None),
        chunk(json!({}), Some("stop")),
        json!({"choices": [], "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 9, "total_tokens": prompt_tokens + 9}})
    ))
}

/// The model says `text` and calls `calculate`, a tool that reads and
/// writes nothing, on `expression`.
pub(super) fn calculates(text: &str, expression: &str) -> ResponseTemplate {
    let call = json!({"tool_calls": [{
        "index": 0, "id": "call_1", "type": "function",
        "function": {"name": "calculate", "arguments": json!({"expression": expression}).to_string()},
    }]});
    stream(format!(
        "{}{}{}data: [DONE]\n\n",
        chunk(json!({"content": text}), None),
        chunk(call, None),
        chunk(json!({}), Some("tool_calls"))
    ))
}

/// The server refuses the call before any stream. A 4xx: a 5xx is tried
/// again after a second.
pub(super) fn refuses(status: u16, body: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_string(body)
}

/// The model says `text`, then the server answers with an error inside the
/// stream and closes, as LM Studio does for a prompt over its context.
pub(super) fn breaks_after(text: &str, error: &str) -> ResponseTemplate {
    stream(format!(
        "{}data: {}\n\n",
        chunk(json!({"content": text}), None),
        json!({"error": {"message": error}})
    ))
}

/// A model server that takes the call and has not answered an hour later.
/// It says when the call arrived.
#[derive(Clone, Default)]
struct Held(Arc<tokio::sync::Notify>);

impl Respond for Held {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.notify_one();
        ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(3600))
    }
}

/// The model server's answers, in the order its calls arrive. A call past
/// the script's end is refused with a 4xx, which no retry follows. An
/// answer that is held is one the server has not begun an hour later; the
/// script says when such a call arrived.
#[derive(Clone, Default)]
pub(super) struct Script {
    answers: Arc<StdMutex<VecDeque<Option<ResponseTemplate>>>>,
    held: Arc<tokio::sync::Notify>,
    /// The calls that came, and what runs when a call of a number comes,
    /// before it is answered (`then_after`).
    calls: Arc<std::sync::atomic::AtomicUsize>,
    before: Arc<StdMutex<std::collections::HashMap<usize, Meanwhile>>>,
}

/// What runs while the model writes: see `Script::then_after`.
type Meanwhile = Box<dyn FnOnce() + Send>;

impl Script {
    /// What the model answers to its next call that has no answer yet.
    pub(super) fn then(&self, answer: ResponseTemplate) -> &Self {
        self.answers.lock().unwrap().push_back(Some(answer));
        self
    }

    /// The same, and `meanwhile` runs when that call has come, before its
    /// answer: something that happens while the model writes.
    pub(super) fn then_after(&self, meanwhile: impl FnOnce() + Send + 'static, answer: ResponseTemplate) -> &Self {
        let mut answers = self.answers.lock().unwrap();
        let call = self.calls.load(std::sync::atomic::Ordering::SeqCst) + answers.len();
        self.before.lock().unwrap().insert(call, Box::new(meanwhile));
        answers.push_back(Some(answer));
        self
    }

    /// The model server takes its next call and does not answer it.
    pub(super) fn then_holds(&self) -> &Self {
        self.answers.lock().unwrap().push_back(None);
        self
    }

    /// Returns once a call that is held has arrived.
    pub(super) async fn held(&self) {
        self.held.notified().await;
    }
}

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let meanwhile = self.before.lock().unwrap().remove(&call);
        if let Some(meanwhile) = meanwhile {
            meanwhile();
        }
        match self.answers.lock().unwrap().pop_front() {
            Some(Some(answer)) => answer,
            Some(None) => {
                self.held.notify_one();
                ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(3600))
            }
            None => ResponseTemplate::new(418).set_body_string("the script has no further answer"),
        }
    }
}

/// One stored document: a query answers it and a PUT replaces it.
#[derive(Clone)]
struct Stored {
    id: &'static str,
    doc: Arc<StdMutex<Value>>,
}

impl Stored {
    fn new(id: &'static str, doc: Value) -> Self {
        Self { id, doc: Arc::new(StdMutex::new(doc)) }
    }

    fn now(&self) -> Value {
        self.doc.lock().unwrap().clone()
    }

    async fn mount(&self, server: &MockServer, collection: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/{collection}/query")))
            .respond_with(self.clone())
            .mount(server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("/{collection}/docs/{}", self.id)))
            .respond_with(self.clone())
            .mount(server)
            .await;
    }
}

impl Respond for Stored {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut doc = self.doc.lock().unwrap();
        if request.method.as_str() != "PUT" {
            return data(json!([doc.clone()]));
        }
        // The typed documents carry no `_id`; the database keeps it.
        let mut written: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        written["_id"] = json!(self.id);
        *doc = written;
        data(json!({}))
    }
}

/// A collection kept as the database keeps one: a write adds a document,
/// and a query answers the documents whose fields equal its filter's, in
/// the order of `started_at`. It counts its writes, for a test to wait on
/// one that the turn does not wait for.
#[derive(Clone)]
struct Kept {
    docs: Arc<StdMutex<Vec<Value>>>,
    written: Arc<watch::Sender<usize>>,
}

impl Kept {
    fn new() -> Self {
        Self { docs: Arc::default(), written: Arc::new(watch::channel(0).0) }
    }

    async fn mount(&self, server: &MockServer, collection: &str) {
        for route in ["docs", "query"] {
            Mock::given(method("POST"))
                .and(path(format!("/{collection}/{route}")))
                .respond_with(self.clone())
                .mount(server)
                .await;
        }
    }

    /// Returns once `n` documents have been written. The deadline is one no
    /// loaded machine reaches when the write comes.
    async fn holds(&self, n: usize) {
        let mut written = self.written.subscribe();
        tokio::time::timeout(std::time::Duration::from_secs(120), written.wait_for(|count| *count >= n))
            .await
            .expect("the document is written")
            .expect("the collection is there");
    }
}

impl Respond for Kept {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let mut docs = self.docs.lock().unwrap();
        if request.url.path().ends_with("/docs") {
            docs.push(body);
            // On record before the answer: a test that waits for the count
            // reads a collection that already holds the document.
            self.written.send_replace(docs.len());
            return data(json!({"_id": format!("d{}", docs.len())}));
        }
        let wanted = body["filter"].as_object().cloned().unwrap_or_default();
        let mut found: Vec<Value> =
            docs.iter().filter(|doc| wanted.iter().all(|(k, v)| doc.get(k) == Some(v))).cloned().collect();
        found.sort_by_key(|doc| doc["started_at"].as_str().unwrap_or_default().to_string());
        data(Value::Array(found))
    }
}

/// The stored configuration, read by its id; a test changes it in place.
#[derive(Clone)]
struct Config(Arc<StdMutex<Value>>);

impl Respond for Config {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        data(self.0.lock().unwrap().clone())
    }
}

/// A brain with one session, a database and a model server.
struct Rig {
    server: MockServer,
    script: Script,
    history: Stored,
    meta: Stored,
    /// `tools.turn_trace`: one document per finished tool call.
    traces: Kept,
    config: Config,
    ctx: ServiceCtx,
    /// The operator's stop: a turn in flight sees the counter move. It is
    /// the context's own (`ctx.turns.stop`), so a typed `/stop` moves it too.
    stop_tx: Arc<watch::Sender<u64>>,
    stop_rx: watch::Receiver<u64>,
}

impl Rig {
    async fn new() -> Self {
        let server = MockServer::start().await;
        let config = Config(Arc::new(StdMutex::new(json!({
            "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "",
            "created_at": "", "version": "", "api_provider": "lm_studio",
            "openai_compat": {"lm_studio_endpoint": server.uri(), "lm_studio_model": "scripted"},
        }))));
        Mock::given(method("GET"))
            .and(path("/config.system/docs/config"))
            .respond_with(config.clone())
            .mount(&server)
            .await;
        let history = Stored::new(
            "h1",
            json!({"_id": "h1", "session_name": SESSION, "format_version": 2, "turns": []}),
        );
        history.mount(&server, &format!("sessions.{SESSION}.history")).await;
        let meta = Stored::new(
            "m1",
            json!({
                "_id": "m1", "id": "m1", "name": SESSION, "state": "Active",
                "created_at": "2026-11-01T00:00:00Z", "last_active": "2026-11-01T00:00:00Z",
            }),
        );
        meta.mount(&server, &format!("sessions.{SESSION}.meta")).await;
        let traces = Kept::new();
        traces.mount(&server, "tools.turn_trace").await;
        let script = Script::default();
        Mock::given(method("POST")).and(path(CHAT)).respond_with(script.clone()).mount(&server).await;
        let soul = json!({"_id": "soul", "soul": {"purpose": "To count what is asked."}});
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(data(soul)).mount(&server).await;
        Mock::given(method("POST")).and(path("/soul.invariant/query")).respond_with(data(json!([{"_id": "soul"}]))).mount(&server).await;

        let mut sessions = SessionManager::new(WardsonDbClient::from_url(&server.uri()));
        sessions.active_session = Some(SESSION.to_string());
        let turns = Turns::for_a_test();
        let (stop_tx, stop_rx) = (turns.stop.clone(), turns.stop.subscribe());
        let asked = super::questions::Asked::default();
        let slots = asked.slots();
        let ctx = ServiceCtx {
            db: Arc::new(WardsonDbClient::from_url(&server.uri())),
            session_mgr: Arc::new(RwLock::new(sessions)),
            in_turn: Arc::new(AtomicBool::new(false)),
            pending_provider: Arc::new(Mutex::new(None)),
            pending_key_setup: slots.key_setup,
            pending_openai_compat_setup: slots.openai_compat_setup,
            pending_session_delete: slots.session_delete,
            pending_backup_restore: slots.backup_restore,
            asked,
            license: license::Gate::without_a_text(),
            login: Arc::new(super::login::Flow::nowhere()),
            turns,
            mirror: Outlet::for_a_test(),
            swarm: crate::swarm::hub::Hub::new(),
            learning_aside: false,
        };
        Self { server, script, history, meta, traces, config, ctx, stop_tx, stop_rx }
    }

    /// The same brain on Anthropic, on Gemini or on OpenAI. Each is reached
    /// through the provider gateway's base URL, which is this rig's server:
    /// their requests arrive under `/anthropic/`, `/gemini/` and `/openai/`
    /// (`gateway::base_for`) and are answered from the same script.
    async fn on(provider: &str) -> Self {
        let rig = Self::new().await;
        {
            let mut config = rig.config.0.lock().unwrap();
            config["api_provider"] = json!(provider);
            config["api_key"] = json!("sk-scripted");
            config["gemini_api_key"] = json!("g-scripted");
            config["openai_api_key"] = json!("sk-scripted-openai");
            config["provider_gateway"] = json!({"url": rig.server.uri(), "enabled": true});
        }
        Mock::given(method("POST"))
            // The model calls, and nothing else a provider is asked.
            .and(wiremock::matchers::path_regex(
                r"^/anthropic/v1/messages$|^/gemini/.*:streamGenerateContent$|^/openai/v1/responses$",
            ))
            .respond_with(rig.script.clone())
            .mount(&rig.server)
            .await;
        rig
    }

    /// The model calls that arrived under `prefix` (`/anthropic/`, `/gemini/`,
    /// `/openai/`).
    async fn asked_at(&self, prefix: &str) -> Vec<Value> {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| {
                let path = r.url.path();
                r.method.as_str() == "POST"
                    && path.starts_with(prefix)
                    && (path.ends_with("/v1/messages")
                        || path.ends_with(":streamGenerateContent")
                        || path.ends_with("/v1/responses"))
            })
            .map(|r| serde_json::from_slice(&r.body).expect("a JSON request"))
            .collect()
    }

    /// One more console of the same brain: a stream of its own, with its
    /// own side of the mirror and its own questions, over the same
    /// sessions, gate and stop. With it comes the bus as that stream reads
    /// it from its start.
    fn another_console(&self) -> (ServiceCtx, tokio::sync::broadcast::Receiver<mirror::BusEvent>) {
        let (outlet, events) = self.ctx.mirror.another_stream();
        let slots = self.ctx.asked.slots();
        let ctx = ServiceCtx {
            db: self.ctx.db.clone(),
            session_mgr: self.ctx.session_mgr.clone(),
            in_turn: self.ctx.in_turn.clone(),
            pending_provider: self.ctx.pending_provider.clone(),
            pending_key_setup: slots.key_setup,
            pending_openai_compat_setup: slots.openai_compat_setup,
            pending_session_delete: slots.session_delete,
            pending_backup_restore: slots.backup_restore,
            asked: self.ctx.asked.clone(),
            license: license::Gate::without_a_text(),
            login: Arc::new(super::login::Flow::nowhere()),
            turns: self.ctx.turns.clone(),
            mirror: outlet,
            swarm: self.ctx.swarm.clone(),
            learning_aside: false,
        };
        (ctx, events)
    }

    /// What the model answers to its next call that has no answer yet.
    fn then(&self, answer: ResponseTemplate) -> &Self {
        self.script.answers.lock().unwrap().push_back(Some(answer));
        self
    }

    /// The model server takes its next call and does not answer it.
    fn then_holds(&self) -> &Self {
        self.script.answers.lock().unwrap().push_back(None);
        self
    }

    /// Run `text` as a turn whose last scripted call is held; `during` is
    /// run once that call has arrived, and the operator's stop then ends
    /// the turn. The deadline is one no loaded machine reaches when the
    /// stop is heard.
    async fn say_and_stop_at_the_held_call(&self, text: &str, during: impl AsyncFnOnce()) -> Vec<ResponseType> {
        let stop = async {
            self.script.held.notified().await;
            during().await;
            self.stop_tx.send_modify(|v| *v += 1);
        };
        let (frames, ()) =
            tokio::time::timeout(std::time::Duration::from_secs(120), async { tokio::join!(self.say(text), stop) })
                .await
                .expect("the stop ends the held call");
        frames
    }

    /// The writes of one document the database saw, as their bodies.
    async fn writes_of(&self, document: &str) -> Vec<Value> {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path() == document)
            .map(|r| serde_json::from_slice(&r.body).unwrap_or(Value::Null))
            .collect()
    }

    /// One message of the operator's, run to the end of its turn: the
    /// frames the client was sent, in order.
    async fn say(&self, text: &str) -> Vec<ResponseType> {
        self.send(conversation_request::RequestType::UserMessage(UserMessage {
            content: text.to_string(),
            ..Default::default()
        }))
        .await
    }

    /// A slash command, run to its end, with the turn it starts if it
    /// starts one.
    async fn command(&self, command: &str, args: &str) -> Vec<ResponseType> {
        self.send(conversation_request::RequestType::SlashCommand(SlashCommand {
            command: command.to_string(),
            args: args.to_string(),
        }))
        .await
    }

    async fn send(&self, request: conversation_request::RequestType) -> Vec<ResponseType> {
        self.send_at(&self.ctx, request).await
    }

    /// A request of the console `ctx`, run to its end.
    async fn send_at(&self, ctx: &ServiceCtx, request: conversation_request::RequestType) -> Vec<ResponseType> {
        let (tx, reader) = Self::read_while_it_runs();
        let request = ConversationRequest { request_type: Some(request) };
        handle_request(request, &tx, ctx, "UTC", "", &self.stop_rx)
            .await
            .expect("the turn returns without an error of its own");
        drop(tx);
        reader.await.expect("the reader ends with the turn")
    }

    /// The turn of a resume briefing, as an attach after an absence or
    /// `/switch` hands it over (`Handed::Briefing`), run to its end.
    async fn brief(&self) -> Vec<ResponseType> {
        let (tx, reader) = Self::read_while_it_runs();
        briefing_turn(crate::sessions::ResumeBriefing { away_since: None }, &tx, &self.ctx, "UTC", "", &self.stop_rx)
            .await
            .expect("the turn returns without an error of its own");
        drop(tx);
        reader.await.expect("the reader ends with the turn")
    }

    /// The turn a reminder or a job asked for (`Handed::Trigger`), saved
    /// under `row`, run to its end.
    async fn trigger(&self, trigger: crate::sessions::TriggerTurn, row: &str) -> Vec<ResponseType> {
        let (tx, reader) = Self::read_while_it_runs();
        trigger_turn(trigger, row.to_string(), &tx, &self.ctx, "UTC", "", &self.stop_rx)
            .await
            .expect("the turn returns without an error of its own");
        drop(tx);
        reader.await.expect("the reader ends with the turn")
    }

    /// A console's sink, read while the turn runs: a turn that sends more
    /// frames than the channel holds would wait for a reader.
    fn read_while_it_runs() -> (mpsc::Sender<Result<ConversationResponse, Status>>, tokio::task::JoinHandle<Vec<ResponseType>>) {
        let (tx, mut rx) = mpsc::channel::<Result<ConversationResponse, Status>>(64);
        let reader = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(frame) = rx.recv().await {
                frames.push(frame.expect("a frame").response_type.expect("a typed frame"));
            }
            frames
        });
        (tx, reader)
    }

    /// A request as a console sends it in the operational loop, the
    /// licence's gate first (`console_request`): the frames it was sent.
    async fn console(&self, request: ConversationRequest) -> Vec<ResponseType> {
        let (tx, mut rx) = mpsc::channel::<Result<ConversationResponse, Status>>(64);
        let reader = tokio::spawn(async move {
            let mut frames = Vec::new();
            while let Some(frame) = rx.recv().await {
                frames.push(frame.expect("a frame").response_type.expect("a typed frame"));
            }
            frames
        });
        let goes_on = console_request(request, &tx, &self.ctx, "UTC", "", &self.stop_rx).await;
        assert!(goes_on.is_continue(), "no request ends the conversation of a console whose machine has a soul");
        drop(tx);
        reader.await.expect("the reader ends with the request")
    }

    /// The model calls the server received, as their JSON bodies.
    async fn asked(&self) -> Vec<Value> {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == CHAT)
            .map(|r| serde_json::from_slice(&r.body).expect("a JSON request"))
            .collect()
    }

    /// The session's history as the database holds it: role and text.
    fn saved(&self) -> Vec<(String, String)> {
        self.history.now()["turns"]
            .as_array()
            .expect("turns")
            .iter()
            .map(|t| (t["role"].as_str().unwrap().to_string(), t["content"].as_str().unwrap().to_string()))
            .collect()
    }
}

/// The text of every `Done` frame, in order.
fn dones(frames: &[ResponseType]) -> Vec<&str> {
    frames
        .iter()
        .filter_map(|f| match f {
            ResponseType::Done(d) => Some(d.full_response.as_str()),
            _ => None,
        })
        .collect()
}

/// Every system frame that is an error or a warning.
fn complaints(frames: &[ResponseType]) -> Vec<&str> {
    frames
        .iter()
        .filter_map(|f| match f {
            ResponseType::System(m)
                if m.msg_type == SystemMessageType::Error as i32 || m.msg_type == SystemMessageType::Warning as i32 =>
            {
                Some(m.content.as_str())
            }
            _ => None,
        })
        .collect()
}

/// What a request's last message of `role` says.
fn last_of(request: &Value, role: &str) -> String {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .rev()
        .find(|m| m["role"] == role)
        .map(|m| m["content"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

/// A turn is not run on a configuration that could not be read. It ran on
/// the boot's defaults, which name Anthropic whatever the instance is on:
/// the conversation went to Anthropic's own address with the key embrad
/// handed the brain, which is the active provider's (OpenAI's on an
/// instance OpenAI leads), past the operator's gateway (the second look,
/// 2026-12-17). The turn is refused with why, nothing is asked of a model
/// and nothing is saved; the next message, once the database answers, is a
/// turn like any other.
#[tokio::test]
async fn a_turn_is_not_run_on_a_configuration_that_could_not_be_read() {
    /// The configuration's document, which the database does not answer
    /// for while `down` is set.
    struct Unanswered {
        down: Arc<AtomicBool>,
        config: Config,
    }
    impl Respond for Unanswered {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            if self.down.load(Ordering::SeqCst) { ResponseTemplate::new(503).set_body_string("busy") } else { self.config.respond(request) }
        }
    }
    let rig = Rig::on("openai").await;
    let down = Arc::new(AtomicBool::new(true));
    Mock::given(method("GET"))
        .and(path("/config.system/docs/config"))
        .respond_with(Unanswered { down: down.clone(), config: rig.config.clone() })
        .with_priority(1)
        .mount(&rig.server)
        .await;
    let frames = rig.say("two plus two?").await;
    assert_eq!(dones(&frames), [] as [&str; 0]);
    let said = complaints(&frames);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("This message was not sent on: the stored configuration could not be read (") && said[0].ends_with("Nothing was asked of a model. Send it again."), "{}", said[0]);
    assert_eq!(said[0], no_configuration_notice(Some(said[0].split_once('(').unwrap().1.rsplit_once(')').unwrap().0)), "the read's own words, in the notice");
    assert!(rig.asked().await.is_empty() && rig.asked_at("/openai/").await.is_empty() && rig.asked_at("/anthropic/").await.is_empty(), "no model was asked");
    assert!(said[0].contains("503") && said[0].contains("busy"), "{}", said[0]);
    assert_eq!(rig.saved(), [], "and nothing is saved of it");
    down.store(false, Ordering::SeqCst);

    rig.then(openai_says("Four.", true));
    let frames = rig.say("two plus two?").await;
    assert_eq!((dones(&frames), complaints(&frames)), (vec!["Four."], Vec::<&str>::new()));
    assert_eq!(rig.asked_at("/openai/").await.len(), 1, "asked of the instance's own provider, through its gateway");
}

/// The effort stored for OpenAI is what a turn on OpenAI sends, and the
/// default where none is stored: the stored level reached the provider by a
/// path no test ran (the second look, 2026-12-17).
#[tokio::test]
async fn a_turn_on_openai_sends_the_effort_stored_for_openai() {
    let rig = Rig::on("openai").await;
    rig.then(openai_says("Four.", true));
    rig.say("two plus two?").await;
    {
        let mut config = rig.config.0.lock().unwrap();
        config["openai_effort"] = json!("low");
        config["anthropic_effort"] = json!("medium");
        config["gemini_effort"] = json!("medium");
    }
    rig.then(openai_says("Four.", true));
    rig.say("and again?").await;
    let asked = rig.asked_at("/openai/").await;
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0]["reasoning"]["effort"], crate::provider::openai::DEFAULT_EFFORT, "none stored: the default");
    assert_eq!(asked[1]["reasoning"]["effort"], "low", "the level stored for OpenAI, and no other provider's");
    assert_eq!(asked[1]["model"], crate::provider::openai::DEFAULT_MODEL);
}

#[tokio::test]
async fn an_ordinary_turn_asks_the_model_once_and_saves_the_message_with_the_reply() {
    let rig = Rig::new().await;
    rig.then(says("Four."));

    let frames = rig.say("two plus two?").await;

    assert_eq!(dones(&frames), ["Four."]);
    assert_eq!(complaints(&frames), [] as [&str; 0]);
    let asked = rig.asked().await;
    assert_eq!(asked.len(), 1, "one model call");
    assert_eq!(last_of(&asked[0], "user"), "two plus two?");
    assert_eq!(
        rig.saved(),
        [("user".to_string(), "two plus two?".to_string()), ("assistant".to_string(), "Four.".to_string())]
    );
    let meta = rig.meta.now();
    assert_eq!(meta["turn_count"], json!(2));
    assert!(meta["events_seen_at"].is_string(), "the turn's start is the events watermark: {meta}");
}

#[tokio::test]
async fn a_turn_with_a_tool_call_asks_again_with_the_result_and_saves_every_segment() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then(says("It is 1024."));

    let frames = rig.say("two to the ten?").await;

    assert_eq!(dones(&frames), ["Let me work it out.", "It is 1024."]);
    assert_eq!(complaints(&frames), [] as [&str; 0]);
    let ran: Vec<(&str, &str)> = frames
        .iter()
        .filter_map(|f| match f {
            ResponseType::Tool(t) => Some((t.tool_name.as_str(), t.result.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(ran, [("calculate", "2 ** 10 = 1024")]);
    let asked = rig.asked().await;
    assert_eq!(asked.len(), 2, "the call, and the call that carries the result");
    assert_eq!(last_of(&asked[1], "tool"), "2 ** 10 = 1024");
    assert_eq!(
        rig.saved(),
        [
            ("user".to_string(), "two to the ten?".to_string()),
            ("assistant".to_string(), "Let me work it out.\n\nIt is 1024.".to_string()),
        ]
    );
}

#[tokio::test]
async fn a_second_turn_reads_what_the_first_one_saved() {
    let rig = Rig::new().await;
    rig.then(says("Four.")).then(says("Six."));

    rig.say("two plus two?").await;
    rig.say("and plus two?").await;

    let asked = rig.asked().await;
    let second: Vec<(&str, &str)> = asked[1]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .collect();
    assert_eq!(second, [("user", "two plus two?"), ("assistant", "Four."), ("user", "and plus two?")]);
    assert_eq!(rig.saved().len(), 4);
}

/// What stands alone in the assistant's slot for a turn cut before any
/// text, and what follows the text of one cut later. Written out: these
/// are in stored histories.
const CUT_ALONE: &str = "(turn interrupted by a failed model call)";
const CUT_AFTER_TEXT: &str = "(response interrupted by a failed model call)";

fn row(role: &str, text: &str) -> (String, String) {
    (role.to_string(), text.to_string())
}

/// The first call is refused before any stream. The turn ended there with
/// nothing on record: the operator's message was written only with a reply,
/// and on this provider the failure left the handler as an error, with no
/// `Done` to end the client's wait.
#[tokio::test]
async fn a_first_call_refused_before_its_stream_saves_the_message_and_the_marker() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model"));

    let frames = rig.say("two plus two?").await;

    assert_eq!(dones(&frames), [""], "one Done ends the client's wait");
    let said = complaints(&frames);
    assert!(said.iter().any(|m| m.contains("HTTP 400") && m.contains("no such model")), "{said:?}");
    assert!(said.iter().any(|m| m.contains("saved")), "the operator is told what is on record: {said:?}");
    assert_eq!(rig.saved(), [row("user", "two plus two?"), row("assistant", CUT_ALONE)]);
    let meta = rig.meta.now();
    assert_eq!(meta["turn_count"], json!(2));
    assert!(
        meta["events_seen_at"].is_null(),
        "no call completed, so nothing that happened was shown to the model: {meta}"
    );
}

/// The first call breaks inside its stream. The text the operator watched
/// was dropped; it closes with its `Done` and is saved with the marker.
#[tokio::test]
async fn a_first_call_that_breaks_in_its_stream_closes_with_its_partial() {
    let rig = Rig::new().await;
    rig.then(breaks_after("Two plus two is", "the slot was lost"));

    let frames = rig.say("two plus two?").await;

    assert_eq!(dones(&frames), ["Two plus two is"]);
    let said = complaints(&frames);
    assert!(said.iter().any(|m| m.contains("the slot was lost")), "{said:?}");
    assert_eq!(
        rig.saved(),
        [row("user", "two plus two?"), row("assistant", &format!("Two plus two is\n\n{CUT_AFTER_TEXT}"))]
    );
}

/// A continuation is refused before its stream. On Gemini and the local
/// presets this left the handler as an error from any step of the loop,
/// and the whole turn went with it.
#[tokio::test]
async fn a_continuation_cut_before_its_stream_keeps_every_segment() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then(refuses(400, "context length exceeded"));

    let frames = rig.say("two to the ten?").await;

    assert_eq!(dones(&frames), ["Let me work it out.", ""]);
    assert_eq!(rig.asked().await.len(), 2);
    assert_eq!(
        rig.saved(),
        [
            row("user", "two to the ten?"),
            row("assistant", &format!("Let me work it out.\n\n{CUT_AFTER_TEXT}")),
        ]
    );
    assert!(
        rig.meta.now()["events_seen_at"].is_string(),
        "the first call completed: what it was shown is not shown again"
    );
}

#[tokio::test]
async fn a_continuation_cut_inside_its_stream_keeps_every_segment_and_its_partial() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then(breaks_after("It is 10", "the slot was lost"));

    let frames = rig.say("two to the ten?").await;

    assert_eq!(dones(&frames), ["Let me work it out.", "It is 10"]);
    assert_eq!(
        rig.saved(),
        [
            row("user", "two to the ten?"),
            row("assistant", &format!("Let me work it out.\n\nIt is 10\n\n{CUT_AFTER_TEXT}")),
        ]
    );
}

/// The turn after one that was cut before any text: the marker is never
/// the model's own reply in what it is sent.
#[tokio::test]
async fn the_turn_after_a_cut_one_reads_the_cut_as_a_note_in_the_operators_message() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model")).then(says("Four."));

    rig.say("two plus two?").await;
    rig.say("and now?").await;

    let asked = rig.asked().await;
    let sent: Vec<(&str, &str)> = asked[1]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .collect();
    assert_eq!(sent.len(), 1, "one operator message, the cut turn folded into it: {sent:?}");
    assert_eq!(sent[0].0, "user");
    assert!(sent[0].1.starts_with("two plus two?\n\n[Your reply to the message above was cut by a failed model call"), "{}", sent[0].1);
    assert!(sent[0].1.ends_with("and now?"), "{}", sent[0].1);
    assert!(!sent[0].1.contains(CUT_ALONE));
    assert_eq!(rig.saved().len(), 4);
}

/// A turn is cut after a tool call had finished. The history keeps its
/// text; the call and its result were in memory. The next turn is told, at
/// the head of its message: that the turn was cut, and the call on record.
/// The turn after that is told nothing: the block is said once.
#[tokio::test]
async fn the_turn_after_a_cut_one_carries_the_interrupted_block_once() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10"))
        .then(refuses(400, "context length exceeded"))
        .then(says("It was 1024."))
        .then(says("Yes."));

    rig.say("two to the ten?").await;
    // The call's record is written beside the turn, not within it.
    rig.traces.holds(1).await;
    rig.say("where were we?").await;
    rig.say("and then?").await;

    let asked = rig.asked().await;
    assert_eq!(asked.len(), 4);
    let told = last_of(&asked[2], "user");
    let block = "<interrupted_turn>\n\
        Your last turn in this session was cut before it finished: a model call failed. The message it was answering is above, with what you had written of the reply. The tool results of that turn are no longer in your context.\n\
        Tool calls of that turn, in order:\n\
        - calculate {\"expression\":\"2 ** 10\"}: ok\n\
        turn_trace with turn_index_back=1 shows a preview of each result; run a tool again when you need the whole of one.\n\
        Take the work up from there if the operator's message below asks for it.\n\
        </interrupted_turn>";
    assert_eq!(told, format!("{block}\nwhere were we?"));
    // What it follows in the history: the operator's message as it was
    // sent (its retrieval found the graph's reads failing, and said so),
    // and the reply as far as it got.
    let first = last_of(&asked[0], "user");
    assert!(first.ends_with("two to the ten?") && first.starts_with("<retrieved_context"), "{first}");
    let before: Vec<(&str, &str)> = asked[2]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .take(2)
        .collect();
    assert_eq!(
        before,
        [("user", first.as_str()), ("assistant", format!("Let me work it out.\n\n{CUT_AFTER_TEXT}").as_str())]
    );

    assert_eq!(last_of(&asked[3], "user"), "and then?", "said once");
    // The history the consoles read holds the operator's words; the model
    // reads the turn as it was sent, block and all (`Message::sent`).
    assert_eq!(rig.saved()[2], row("user", "where were we?"));
    assert!(asked[3]["messages"].as_array().unwrap().iter().any(|m| m["content"] == format!("{block}\nwhere were we?")), "shown again as it was sent");
}

/// The model reads a turn as it was sent at every later turn
/// (`Message::sent`): the history it is shown only grows, so a model
/// server resumes its cache of the conversation where the last request
/// ended, and reads the new message alone, where a history rewritten at
/// its save was read again from the turn before. The turn after a cut one
/// carried the note of the cut in its message; the next request is the one
/// before, message for message, then the reply it got and the new message.
#[tokio::test]
async fn each_request_begins_with_the_one_before_it_as_it_was_sent() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model")).then(says("Four.")).then(says("Yes."));

    rig.say("two plus two?").await;
    rig.say("and now?").await;
    rig.say("and then?").await;

    let asked = rig.asked().await;
    assert_eq!(asked.len(), 3);
    assert!(last_of(&asked[1], "user").contains("<interrupted_turn>"), "the second message carries the note of the cut");
    let messages = |request: &Value| request["messages"].as_array().expect("messages").clone();
    let (second, third) = (messages(&asked[1]), messages(&asked[2]));
    assert_eq!(third[..second.len()], second[..], "the second request is where the third begins");
    assert_eq!(third[second.len()..].iter().map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap())).collect::<Vec<_>>(), [("assistant", "Four."), ("user", "and then?")]);
    assert_eq!(rig.saved()[2], row("user", "and now?"), "the consoles' history keeps the words");
}

/// A turn that ran tools is saved with its steps, as its requests carried
/// them: the model call with its text and its tool call, the tool's answer,
/// the last call's words. The next turn's request begins with that turn's
/// last request, message for message, and goes on with the last call's
/// words and the new message. Saved as its joined text alone, the turn came
/// back as a reply with no tool call behind it: a model that reads enough
/// such replies writes its next report without a read (33 between
/// 2026-12-20 and 2026-12-23), and a model server that kept the turn's
/// last request reads the turn again from its first tool call. Every other
/// reader still reads the text.
#[tokio::test]
async fn a_turn_that_ran_tools_is_saved_with_its_steps_and_read_back_as_it_was_sent() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then(says("It is 1024.")).then(says("Yes."));

    rig.say("two to the ten?").await;
    rig.say("and now?").await;

    let saved = rig.history.now();
    let reply = &saved["turns"][1];
    assert_eq!(reply["content"], json!("Let me work it out.\n\nIt is 1024."), "the consoles and the session tools read the text, as before");
    assert_eq!(
        reply["steps"],
        json!([
            {"model": {"parts": [{"text": "Let me work it out."}, {"call": {"id": "call_1", "name": "calculate", "args": {"expression": "2 ** 10"}}}]}},
            {"tools": [{"id": "call_1", "content": "2 ** 10 = 1024"}]},
            {"model": {"parts": [{"text": "It is 1024."}]}},
        ])
    );
    assert!(saved["turns"][3].get("steps").is_none(), "a turn that ran no tool is saved as its text alone: {}", saved["turns"][3]);

    let asked = rig.asked().await;
    assert_eq!(asked.len(), 3);
    let messages = |request: &Value| request["messages"].as_array().expect("messages").clone();
    let (second, third) = (messages(&asked[1]), messages(&asked[2]));
    assert_eq!(second.iter().map(|m| m["role"].as_str().unwrap()).collect::<Vec<_>>(), ["system", "user", "assistant", "tool"]);
    assert_eq!(third[..second.len()], second[..], "the turn's last request is where the next turn's begins");
    assert_eq!(
        third[second.len()..].iter().map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap())).collect::<Vec<_>>(),
        [("assistant", "It is 1024."), ("user", "and now?")]
    );
    assert!(third[second.len()].get("tool_calls").is_none(), "the last call asked for no tool");
}

/// The model reasons `thought`, says `text` and calls `calculate` on
/// `expression`.
fn reasons_and_calculates(thought: &str, text: &str, expression: &str) -> ResponseTemplate {
    let call = json!({"tool_calls": [{
        "index": 0, "id": "call_1", "type": "function",
        "function": {"name": "calculate", "arguments": json!({"expression": expression}).to_string()},
    }]});
    stream(format!(
        "{}{}{}{}data: [DONE]\n\n",
        chunk(json!({"reasoning_content": thought}), None),
        chunk(json!({"content": text}), None),
        chunk(call, None),
        chunk(json!({}), Some("tool_calls"))
    ))
}

/// The model reasons `thought` and answers `text`.
fn reasons_and_says(thought: &str, text: &str) -> ResponseTemplate {
    stream(format!(
        "{}{}{}data: [DONE]\n\n",
        chunk(json!({"reasoning_content": thought}), None),
        chunk(json!({"content": text}), None),
        chunk(json!({}), Some("stop"))
    ))
}

/// A model whose chat template writes the reasoning of earlier turns into
/// its prompt is sent each model call's reasoning back with that call, as
/// the turn's own requests carried it: the next turn's request begins with
/// the turn's last request here too. Joined into one block in front of the
/// turn's text, the reasoning of a later call, which speaks of what a tool
/// answered, stood before any tool call the model could see.
#[tokio::test]
async fn a_model_that_reads_its_reasoning_is_sent_each_calls_own_with_that_call() {
    let rig = Rig::new().await;
    rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("qwen3.8-27b");
    rig.then(reasons_and_calculates("A power of two: the tool has it.", "Let me work it out.", "2 ** 10"))
        .then(reasons_and_says("The tool says 1024.", "It is 1024."))
        .then(says("Yes."));

    rig.say("two to the ten?").await;
    rig.say("and now?").await;

    let saved = rig.history.now();
    let reply = &saved["turns"][1];
    assert_eq!(reply["steps"][0]["model"]["reasoning"], json!("A power of two: the tool has it."));
    assert_eq!(reply["steps"][2]["model"]["reasoning"], json!("The tool says 1024."));
    assert!(reply.get("reasoning").is_none(), "the reasoning is kept once, with its calls: {reply}");

    let asked = rig.asked().await;
    let messages = |request: &Value| request["messages"].as_array().expect("messages").clone();
    let (second, third) = (messages(&asked[1]), messages(&asked[2]));
    assert_eq!(second[2]["reasoning"], json!("A power of two: the tool has it."), "within the turn, the call goes back with its reasoning");
    assert_eq!(third[..second.len()], second[..], "the turn's last request is where the next turn's begins");
    assert_eq!(third[second.len()]["reasoning"], json!("The tool says 1024."), "the last call's reasoning stands with the last call");
    assert_eq!(third[second.len()]["content"], json!("It is 1024."));
}

/// A model server ends the model's reasoning at a tag the model wrote
/// out, and the rest of what it thinks arrives as the reply's visible
/// text. In a turn's last step that text is shown once, with a notice
/// that says what it is, and none of it is saved: the turn is a cut one,
/// its marker the failed call's (which tells the model of a cut and of no
/// tag), and `/continue` sends the call again as it was sent. The text
/// used to be the turn's reply, saved and sent again with every request.
#[tokio::test]
async fn a_last_step_whose_text_is_the_rest_of_its_reasoning_is_shown_and_cut_and_none_of_it_is_saved() {
    let rig = Rig::new().await;
    let rest = "`. So its call went wrong, and the answer is in here somewhere.";
    rig.then(reasons_and_says("The message ends with the tag `", rest)).then(says("Its last call was never finished."));

    let cut = rig.say("what went wrong?").await;

    assert_eq!(dones(&cut), [rest], "shown once");
    let said = complaints(&cut);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with(SPILLED_NOTICE) && said[0].ends_with(CONTINUE_HINT), "{}", said[0]);
    assert_eq!(rig.saved(), [row("user", "what went wrong?"), row("assistant", CUT_ALONE)]);
    assert!(!rig.history.now().to_string().contains("somewhere"), "none of the text is on record");

    let frames = rig.command("/continue", "").await;
    assert_eq!(dones(&frames), ["Its last call was never finished."]);
    assert_eq!(complaints(&frames), [] as [&str; 0]);
    let asked = rig.asked().await;
    assert_eq!(asked[1]["messages"], asked[0]["messages"], "the same call again");
    assert!(!asked[1].to_string().contains("somewhere"), "the model is sent none of the text");
}

/// In a step that goes on to call a tool nothing is lost: the text is no
/// part of the reply, the turn goes on, and neither the session nor a
/// later request carries the text as the model's words. A model that is
/// sent its reasoning back reads it there, with the step it belongs to.
#[tokio::test]
async fn in_a_step_that_calls_a_tool_the_rest_of_the_reasoning_is_no_part_of_the_reply() {
    for keeps in [false, true] {
        let rig = Rig::new().await;
        if keeps {
            rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("qwen3.8-27b");
        }
        rig.then(reasons_and_calculates("The tag the message ends with is \"", "\". Not my question: I should compute first.", "2 ** 10"))
            .then(reasons_and_says("The tool says 1024.", "It is 1024."))
            .then(says("Yes."));

        let frames = rig.say("two to the ten?").await;
        rig.say("and now?").await;

        assert_eq!(dones(&frames), ["", "It is 1024."], "the step's text was none of the reply");
        assert_eq!(complaints(&frames), [] as [&str; 0]);
        assert_eq!(rig.saved()[..2], [row("user", "two to the ten?"), row("assistant", "It is 1024.")]);
        let reply = rig.history.now()["turns"][1].clone();
        let whole = "The tag the message ends with is \"\". Not my question: I should compute first.";
        let asked = rig.asked().await;
        let step = |request: &Value| request["messages"].as_array().expect("messages").iter().find(|m| m["role"] == "assistant").cloned().expect("the step");
        for request in &asked[1..] {
            let step = step(request);
            assert!(step["content"].as_str().is_none_or(str::is_empty), "the step went back without text: {step}");
            assert_eq!(step["tool_calls"][0]["function"]["name"], json!("calculate"));
        }
        if keeps {
            assert_eq!(reply["steps"][0]["model"]["reasoning"], json!(whole), "kept as the step's reasoning");
            assert_eq!(step(&asked[2])["reasoning"], json!(whole));
        } else {
            assert!(!reply.to_string().contains("Not my question"), "{reply}");
            assert!(!asked[2].to_string().contains("Not my question"), "the next turn is sent none of it");
        }
    }
}

/// A turn a failed call cut is saved as its text and its marker, without
/// steps: the tool call it made is told to the next turn in the note that
/// turn carries, as before, and no call stands in the history without the
/// model's words after its answer.
#[tokio::test]
async fn a_turn_that_was_cut_is_saved_without_steps() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then(refuses(400, "context length exceeded")).then(says("It was 1024."));

    rig.say("two to the ten?").await;
    rig.say("and now?").await;

    let saved = rig.history.now();
    assert_eq!(saved["turns"][1]["content"], json!(format!("Let me work it out.\n\n{CUT_AFTER_TEXT}")));
    assert!(saved["turns"][1].get("steps").is_none(), "{}", saved["turns"][1]);
    let asked = rig.asked().await;
    let third: Vec<&str> = asked[2]["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(third, ["system", "user", "assistant", "user"], "the cut turn reads back as its words and its marker");
    assert!(last_of(&asked[2], "user").contains("<interrupted_turn>"), "and the next message says what was on record");
}

/// A turn saved before the steps reads back as it always did: its joined
/// text, one message. A session's earlier turns are not rewritten, so a
/// model server that kept them goes on from them.
#[tokio::test]
async fn a_turn_saved_before_the_steps_reads_back_as_its_text() {
    let rig = Rig::new().await;
    rig.history.doc.lock().unwrap()["turns"] = json!([
        {"role": "user", "content": "two to the ten?"},
        {"role": "assistant", "content": "Let me work it out.\n\nIt is 1024."},
    ]);
    rig.then(says("Yes."));

    rig.say("and now?").await;

    let asked = rig.asked().await;
    let first: Vec<(&str, &str)> =
        asked[0]["messages"].as_array().unwrap().iter().filter(|m| m["role"] != "system").map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap())).collect();
    assert_eq!(first, [("user", "two to the ten?"), ("assistant", "Let me work it out.\n\nIt is 1024."), ("user", "and now?")]);
}

/// A turn saved with its steps on one provider is sent to each of the
/// others in that provider's own form: the call and its answer under the
/// call's id, and nothing of a provider's own state of a call, which no
/// provider asks for in a turn before the current one. (Anthropic takes an
/// earlier turn's `tool_use` without its thinking block; Gemini checks
/// thought signatures in the current turn alone; OpenAI takes a function
/// call written from its id, name and arguments.)
#[tokio::test]
async fn a_turn_saved_with_its_steps_is_sent_to_every_provider_in_its_own_form() {
    type Says = fn(&str, bool) -> ResponseTemplate;
    let cases: [(&str, &str, Says); 3] = [("anthropic", "/anthropic/", anthropic_says), ("gemini", "/gemini/", gemini_says), ("openai", "/openai/", openai_says)];
    for (provider, prefix, says) in cases {
        let rig = Rig::on(provider).await;
        rig.history.doc.lock().unwrap()["turns"] = json!([
            {"role": "user", "content": "two to the ten?"},
            {"role": "assistant", "content": "Let me work it out.\n\nIt is 1024.", "steps": [
                {"model": {"reasoning": "kept for a model that reads it", "parts": [{"text": "Let me work it out."}, {"call": {"id": "call_1", "name": "calculate", "args": {"expression": "2 ** 10"}}}]}},
                {"tools": [{"id": "call_1", "content": "2 ** 10 = 1024"}]},
                {"model": {"parts": [{"text": "It is 1024."}]}},
            ]},
        ]);
        rig.then(says("Yes.", true));

        let frames = rig.say("and now?").await;

        assert_eq!(complaints(&frames), [] as [&str; 0], "{provider}");
        let asked = rig.asked_at(prefix).await;
        assert_eq!(asked.len(), 1, "{provider}");
        let body = asked[0].to_string();
        assert!(!body.contains("kept for a model that reads it"), "{provider}: no reasoning goes to a provider that is sent none between turns");
        match provider {
            "anthropic" => {
                let shape: Vec<(&str, Vec<&str>)> = asked[0]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| (m["role"].as_str().unwrap(), m["content"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap()).collect()))
                    .collect();
                assert_eq!(
                    shape,
                    [("user", vec!["text"]), ("assistant", vec!["text", "tool_use"]), ("user", vec!["tool_result"]), ("assistant", vec!["text"]), ("user", vec!["text"])]
                );
                let call = &asked[0]["messages"][1]["content"][1];
                assert_eq!((call["id"].as_str(), call["name"].as_str(), &call["input"]), (Some("call_1"), Some("calculate"), &json!({"expression": "2 ** 10"})));
                let answer = &asked[0]["messages"][2]["content"][0];
                assert_eq!((answer["tool_use_id"].as_str(), answer["content"].as_str()), (Some("call_1"), Some("2 ** 10 = 1024")));
            }
            "gemini" => {
                let contents = asked[0]["contents"].as_array().unwrap();
                assert_eq!(contents.iter().map(|c| c["role"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "model", "user", "model", "user"]);
                let call = &contents[1]["parts"][1]["functionCall"];
                assert_eq!((call["name"].as_str(), &call["args"]), (Some("calculate"), &json!({"expression": "2 ** 10"})));
                assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], json!("calculate"), "the answer is named by its call");
                assert!(!body.contains("thoughtSignature") && !body.contains("thought_signature"), "no signature is made up for an earlier turn's call");
            }
            _ => {
                let items: Vec<&Value> = asked[0]["input"].as_array().unwrap().iter().filter(|item| item["role"] != "developer").collect();
                assert_eq!(
                    items.iter().map(|item| item["type"].as_str().unwrap_or("message")).collect::<Vec<_>>(),
                    ["message", "message", "function_call", "function_call_output", "message", "message"]
                );
                assert_eq!((items[2]["call_id"].as_str(), items[2]["name"].as_str()), (Some("call_1"), Some("calculate")));
                assert!(items[2].get("id").is_none(), "a call written from the history names no item of a response: {}", items[2]);
                assert_eq!((items[3]["call_id"].as_str(), items[3]["output"].as_str()), (Some("call_1"), Some("2 ** 10 = 1024")));
            }
        }
    }
}

/// A turn cut at its first call ran no tool: the next turn is told the cut
/// and that nothing is on record, inside the one message the cut folded
/// into.
#[tokio::test]
async fn a_turn_cut_before_any_tool_call_is_told_without_a_list() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model")).then(says("Four."));

    rig.say("two plus two?").await;
    rig.say("and now?").await;

    let told = last_of(&rig.asked().await[1], "user");
    assert!(told.contains("<interrupted_turn>") && told.contains("No tool call of that turn is on record."), "{told}");
    assert!(told.ends_with("</interrupted_turn>\nand now?"), "{told}");
}

/// The operator's stop while the model server has the request and has not
/// begun to answer. The request was awaited outside every stop checkpoint
/// on Gemini and the local presets: Esc did nothing until the first byte.
/// The deadline is one no loaded machine reaches when the stop is heard.
#[tokio::test]
async fn a_stop_ends_the_wait_for_an_answer_to_begin() {
    let rig = Rig::new().await;
    let held = Held::default();
    Mock::given(method("POST"))
        .and(path(CHAT))
        .respond_with(held.clone())
        .with_priority(1)
        .mount(&rig.server)
        .await;

    let stop = async {
        held.0.notified().await;
        rig.stop_tx.send_modify(|v| *v += 1);
    };
    let (frames, ()) = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        tokio::join!(rig.say("wait for it"), stop)
    })
    .await
    .expect("the stop ends the wait for the answer");

    assert_eq!(dones(&frames), [""]);
    let said = complaints(&frames);
    assert!(said.iter().any(|m| m.contains("stopped by operator")), "{said:?}");
    assert_eq!(
        rig.saved(),
        [row("user", "wait for it"), row("assistant", crate::sessions::model_view::OPERATOR_STOP_MARKER)]
    );
}

/// A resume briefing is a turn of the brain's own making. Cut, it saves
/// nothing: the attach's cooldown counts on a failed briefing leaving the
/// session as it was.
#[tokio::test]
async fn a_briefing_that_is_cut_saves_nothing() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model"));

    let frames = rig.brief().await;

    assert_eq!(dones(&frames), [""]);
    assert_eq!(rig.saved(), [] as [(String, String); 0]);
    assert!(rig.meta.now()["turn_count"].is_null(), "the meta was not written");
    let said = complaints(&frames);
    assert!(!said.iter().any(|m| m.contains("/continue")), "nothing is kept of a briefing: {said:?}");
    let after = rig.command("/continue", "").await;
    assert!(self::said(&after).iter().any(|m| m.starts_with("Nothing to continue.")));
}

/// A briefing and a trigger's turn are decided on before the turn gate.
/// The brain may take its seat in an epoch while one waits there: the
/// consoles are in the epoch's session then, and its turns are the
/// swarm's. Neither is run in it: the model is not called and nothing is
/// saved. In any other session both run as they did.
#[tokio::test]
async fn a_briefing_or_a_trigger_decided_on_before_the_seat_is_not_run_in_the_epochs_session() {
    let seat = crate::swarm::hub::Seat { epoch: "3f9a1c2e77b0".to_string(), session: SESSION.to_string(), before: Vec::new() };

    let rig = Rig::new().await;
    rig.ctx.swarm.set_seat(Some(seat.clone()));
    assert_eq!(rig.brief().await, []);
    assert_eq!(rig.trigger(tea(), "[Reminder fired] the tea is ready").await, []);
    assert!(rig.asked().await.is_empty(), "the model was not called");
    assert_eq!(rig.saved(), [] as [(String, String); 0]);
    assert!(!rig.ctx.in_turn.load(Ordering::SeqCst), "no turn is left marked as running");

    // The seat is another session's: this one's briefing and trigger run.
    rig.ctx.swarm.set_seat(Some(crate::swarm::hub::Seat { session: "epoch-3f9a1c2e77b0".to_string(), ..seat }));
    rig.then(says("Welcome back.")).then(says("Tea, then."));
    assert_eq!(dones(&rig.brief().await), ["Welcome back."]);
    assert_eq!(dones(&rig.trigger(tea(), "[Reminder fired] the tea is ready").await), ["Tea, then."]);
    assert_eq!(rig.asked().await.len(), 2);
}

/// A reminder that asked for a turn, for the tests.
fn tea() -> crate::sessions::TriggerTurn {
    crate::sessions::TriggerTurn { kind: crate::proactive::TriggerKind::Reminder, headline: "tea".to_string(), body: "the tea is ready".to_string(), reminder: None }
}

/// A briefing and a trigger ride their own turns. A console's message that
/// gets the gate before them (it was in line first: another console sent
/// it while a turn ran) is its operator's message, and the briefing and the
/// trigger that run after it are what they were handed. They once waited
/// in the session manager for whichever turn came next: the other
/// console's message was taken for the briefing, its words replaced by the
/// briefing's wrapper, and the briefing's turn ran as a message reading
/// "[Session resumed]".
#[tokio::test]
async fn a_message_that_gets_the_gate_first_is_no_briefing_and_no_trigger() {
    let rig = Rig::new().await;
    rig.then(says("Four.")).then(says("Welcome back.")).then(says("Tea, then."));
    let running = rig.ctx.turns.gate.enter(Holder::Turn).await;

    let ((message, briefing, trigger), ()) = tokio::join!(
        async { tokio::join!(rig.say("two plus two?"), rig.brief(), rig.trigger(tea(), "[Reminder fired] the tea is ready")) },
        async {
            // Each of the three is in line before the turn that runs ends.
            while rig.ctx.turns.gate.waiting() < 3 {
                tokio::task::yield_now().await;
            }
            drop(running);
        },
    );

    assert_eq!(dones(&message), ["Four."]);
    assert_eq!(dones(&briefing), ["Welcome back."]);
    assert_eq!(dones(&trigger), ["Tea, then."]);
    let asked = rig.asked().await;
    assert_eq!(asked.len(), 3);
    let told: Vec<String> = asked.iter().map(|request| last_of(request, "user")).collect();
    assert!(told[0].contains("two plus two?") && !told[0].contains("<session_resumption>"), "the message first, as its operator wrote it: {}", told[0]);
    assert!(told[1].contains("<session_resumption>"), "the briefing after it: {}", told[1]);
    assert!(told[2].contains("the tea is ready") && !told[2].contains("<session_resumption>"), "the trigger last: {}", told[2]);
    let saved = rig.saved();
    let users: Vec<&str> = saved.iter().filter(|(role, _)| role == "user").map(|(_, text)| text.as_str()).collect();
    assert_eq!(users, ["two plus two?", "[Session resumed]", "[Reminder fired] the tea is ready"]);
}

/// A console that had set Learning Mode aside while another one sealed the
/// soul: its own next message was Learning Mode's and is no turn, and the
/// turn that a reminder asked for runs on its stream as on any other's.
#[tokio::test]
async fn a_console_that_set_learning_mode_aside_refuses_its_own_message_alone() {
    let mut rig = Rig::new().await;
    rig.ctx.learning_aside = true;
    rig.then(says("Tea, then."));
    assert_eq!(dones(&rig.trigger(tea(), "[Reminder fired] the tea is ready").await), ["Tea, then."]);

    let (tx, mut rx) = mpsc::channel::<Result<ConversationResponse, Status>>(64);
    let typed = conversation_request::RequestType::UserMessage(UserMessage { content: "My name is Wren".into(), ..Default::default() });
    let goes_on = console_request(ConversationRequest { request_type: Some(typed) }, &tx, &rig.ctx, "UTC", "", &rig.stop_rx).await;
    assert!(goes_on.is_break(), "its conversation ends");
    let told = rx.recv().await.unwrap().unwrap().response_type;
    assert!(matches!(&told, Some(ResponseType::System(m)) if m.content.contains("sealed at another console")), "{told:?}");
    assert_eq!(rig.asked().await.len(), 1, "no model was asked for it");
}

/// `/sessions delete` asks for the reason in a turn of its own, and the
/// operator's next message is the reason once the model asked, in words it
/// ended itself, which can stand before a tool call. Where it did not, whether
/// the turn was cut, ended by its length or without a word, refused by the
/// model or refused before any model was asked, the operator is told so, and
/// what is said next is a message: a yes in it deletes nothing. Nor is it one
/// where the consoles moved to another session before the question was asked.
#[tokio::test]
async fn a_deletion_waits_for_its_reason_once_the_operator_was_asked_for_it() {
    let waits = async |rig: &Rig| rig.ctx.pending_session_delete.lock().await.as_ref().map(|flow| flow.name.clone());
    let declined = json!({"choices": [{"index": 0, "delta": {"content": "I would rather not."}, "finish_reason": "content_filter"}]});
    for (how, answer) in [
        ("cut", Some(breaks_after("It holds ", "the slot was lost"))),
        ("refused", Some(stream(format!("data: {declined}\n\ndata: [DONE]\n\n")))),
        ("ended by its length", Some(ends("It holds a plan of", "length"))),
        ("without a word", Some(ends("", "stop"))),
        ("no model to ask", None),
    ] {
        let rig = Rig::new().await;
        match answer {
            Some(answer) => {
                rig.then(answer);
            }
            None => {
                rig.config.0.lock().unwrap()["openai_compat"] = json!(null);
            }
        }
        let frames = rig.command("/sessions", &format!("delete {SESSION}")).await;
        assert!(said(&frames).contains(&format!("Nothing waits for a reason: the turn that was to ask why session '{SESSION}' is deleted ended before it asked. /sessions delete {SESSION} begins the deletion again.").as_str()), "{how}: {frames:?}");
        assert!(!said(&frames).iter().any(|m| m.contains("/continue")), "{how}: nothing of it is gone on with: {frames:?}");
        assert_eq!(waits(&rig).await, None, "{how}");
        if how == "no model to ask" {
            assert!(rig.asked().await.is_empty());
            continue;
        }
        rig.then(says("Hello again. [SESSION_DELETE_READY]"));
        rig.say("yes, and good morning").await;
        assert!(rig.meta.now()["deleted_at"].is_null(), "{how}: the session stands");
        let read = rig.asked().await.pop().unwrap()["messages"].to_string();
        assert!(read.contains("yes, and good morning") && !read.contains("The operator replied to your deletion question"), "{how}: it is a message: {read}");
    }

    // Asked: the next message is the reason.
    let rig = Rig::new().await;
    rig.then(says("It holds a plan. Why is it to go?"));
    let frames = rig.command("/sessions", &format!("delete {SESSION}")).await;
    assert!(!said(&frames).iter().any(|m| m.contains("Nothing waits for a reason")), "{frames:?}");
    assert_eq!(waits(&rig).await.as_deref(), Some(SESSION));
    // A message that reaches no model is sent again, and is the reason then.
    let compat = std::mem::take(&mut rig.config.0.lock().unwrap()["openai_compat"]);
    rig.say("it is finished").await;
    assert_eq!(waits(&rig).await.as_deref(), Some(SESSION), "the question stands");
    rig.config.0.lock().unwrap()["openai_compat"] = compat;
    // What the brain starts by itself meanwhile is no answer of the operator's, whatever its turn says.
    rig.then(says("Welcome back. [SESSION_DELETE_READY]"));
    rig.brief().await;
    assert!(waits(&rig).await.as_deref() == Some(SESSION) && rig.meta.now()["deleted_at"].is_null(), "a briefing is no reason");
    rig.then(says("Kept what matters. [SESSION_DELETE_READY]"));
    rig.say("it is finished").await;
    assert!(!rig.meta.now()["deleted_at"].is_null(), "it is deleted");
    assert_eq!(waits(&rig).await, None);

    // Asked beside a tool call, behind which the model had nothing to add; in a turn that was not saved; in a
    // session of before the native tools, which takes no turn. The operator read the question each time, and the
    // next turn's marker deletes.
    for how in ["beside a tool call", "not saved", "read-only"] {
        let rig = Rig::new().await;
        match how {
            "beside a tool call" => drop(rig.then(calculates("It holds a plan of 2 ** 10 steps. Why is it to go?", "2 ** 10")).then(ends("", "stop"))),
            _ => drop(rig.then(says("It holds a plan. Why is it to go?"))),
        }
        match how {
            "not saved" => Mock::given(method("PUT")).and(path(format!("/sessions.{SESSION}.history/docs/h1"))).respond_with(ResponseTemplate::new(413)).with_priority(1).mount(&rig.server).await,
            "read-only" => rig.history.doc.lock().unwrap()["format_version"] = json!(1),
            _ => {}
        }
        let frames = rig.command("/sessions", &format!("delete {SESSION}")).await;
        assert_eq!(waits(&rig).await.as_deref(), Some(SESSION), "{how}: {frames:?}");
        rig.then(says("Kept what matters. [SESSION_DELETE_READY]"));
        let frames = rig.say("it is finished").await;
        assert!(!rig.meta.now()["deleted_at"].is_null(), "{how}: {frames:?}");
    }
    // A turn with tools that ended without a word of the model's, with one that says what it is about to do alone, and
    // one the brain gave its last words at the cap on a turn's steps: nobody was asked.
    for (before, at_the_cap) in [("", false), ("I will look at it first.", false), ("", true), ("I will look at it first.", true)] {
        let rig = Rig::new().await;
        rig.then(calculates(before, "2 ** 10"));
        if at_the_cap {
            rig.config.0.lock().unwrap()["max_tool_iterations"] = json!(1);
            rig.then(calculates(before, "2 ** 11"));
        }
        rig.then(ends("", "stop"));
        let frames = rig.command("/sessions", &format!("delete {SESSION}")).await;
        assert!(waits(&rig).await.is_none() && said(&frames).iter().any(|m| m.contains("Nothing waits for a reason")), "{at_the_cap}: {frames:?}");
        let saved = rig.history.now()["turns"].to_string();
        assert_eq!(saved.contains("tool iteration cap of 1 reached"), at_the_cap, "{saved}");
    }

    // The consoles are in another session by the time the question's turn comes: it is asked in neither.
    let rig = Rig::new().await;
    let gate = rig.ctx.turns.gate.clone();
    let turn_of_another = gate.enter(super::turn_gate::Holder::Turn).await;
    let moved = async {
        while gate.waiting() == 0 {
            tokio::task::yield_now().await;
        }
        rig.ctx.session_mgr.write().await.active_session = Some("research".to_string());
        drop(turn_of_another);
    };
    let command = format!("delete {SESSION}");
    let (frames, ()) = tokio::join!(rig.command("/sessions", &command), moved);
    assert!(said(&frames).contains(&format!("Session delete flow for '{SESSION}' cancelled: the consoles moved to session 'research'.").as_str()), "{frames:?}");
    assert!(rig.asked().await.is_empty() && waits(&rig).await.is_none(), "no model was asked");
}

/// What `/attach` staged goes with the message the operator writes next. A
/// command's own words to the model are none, `/feedback-loop`'s and those
/// that ask for a deletion's reason.
#[tokio::test]
async fn a_commands_own_turn_leaves_what_is_staged_for_the_operators_message() {
    for (command, args) in [("/feedback-loop", String::new()), ("/sessions", format!("delete {SESSION}"))] {
        let rig = Rig::new().await;
        let dir = std::env::temp_dir().join(format!("embra-turn-command-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, "what the operator staged").unwrap();
        let (upload, _) = media::text::read_text_file(&file).await.unwrap();
        rig.ctx.session_mgr.write().await.stage_file(SESSION, upload);
        rig.then(says("Done."));
        rig.command(command, &args).await;
        assert_eq!(rig.asked().await.len(), 1, "{command}");
        assert!(!rig.asked().await[0].to_string().contains("what the operator staged"), "{command}");
        assert_eq!(rig.ctx.session_mgr.read().await.staged_files(SESSION).len(), 1, "{command}: it is staged still");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// A turn is saved, and DATA synced, with nobody waiting for the session
/// manager: its lock prefers writers, so one console's save held up every
/// other one's attach, switch and message for as long as the disk took.
#[tokio::test]
async fn a_turn_is_saved_without_the_managers_lock() {
    struct Looks(Arc<RwLock<SessionManager>>, Stored, Arc<StdMutex<Vec<bool>>>);
    impl Respond for Looks {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            self.2.lock().unwrap().push(self.0.try_write().is_ok());
            self.1.respond(request)
        }
    }
    let rig = Rig::new().await;
    let free = Arc::new(StdMutex::new(Vec::new()));
    Mock::given(method("PUT"))
        .and(path(format!("/sessions.{SESSION}.history/docs/h1")))
        .respond_with(Looks(rig.ctx.session_mgr.clone(), rig.history.clone(), free.clone()))
        .with_priority(1)
        .mount(&rig.server)
        .await;
    rig.then(says("Hello."));
    rig.say("hello").await;
    assert_eq!(rig.saved(), rows(&[("user", "hello"), ("assistant", "Hello.")]));
    assert_eq!(*free.lock().unwrap(), [true], "the manager was free while the history was written");
}

/// At the tool iteration cap the model is asked for a summary, and that is
/// the turn's reply. One that was cut at its length, or that the server ended
/// early, was shown and saved as whole: the turn's end was read from the last
/// call before it. It is said as what it is; one that ended says nothing.
#[tokio::test]
async fn the_summary_at_the_iteration_cap_ends_the_turn_as_it_ended_itself() {
    let ends = |reason: &str| {
        let chunk = json!({"choices": [{"index": 0, "delta": {"content": "What I found is"}, "finish_reason": reason}]});
        stream(format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    };
    for (reason, part) in [("stop", None), ("length", Some("length")), ("abort", Some("Provider stopped this response early (Other: abort)"))] {
        let rig = Rig::new().await;
        rig.config.0.lock().unwrap()["max_tool_iterations"] = json!(1);
        rig.then(calculates("", "1 + 1")).then(calculates("", "2 + 2")).then(ends(reason));
        let frames = rig.say("work it out").await;
        assert_eq!(rig.asked().await.len(), 3, "{reason}: two calls and the summary");
        assert_eq!(dones(&frames).last().copied(), Some("What I found is"), "{reason}: {frames:?}");
        let told: Vec<_> = complaints(&frames).into_iter().filter(|m| !m.contains("iteration cap")).collect();
        match part {
            None => assert!(told.is_empty(), "{told:?}"),
            Some(part) => assert!(told.len() == 1 && told[0].contains(part), "{reason}: {told:?}"),
        }
    }
}

/// The memorize turn of a guided delete, cut after the model wrote the
/// marker that executes the deletion. A reply that was cut decides nothing.
#[tokio::test]
async fn a_cut_reply_that_carries_the_delete_marker_deletes_nothing() {
    let ready = "Kept what matters. [SESSION_DELETE_READY]";
    for (how, answer) in [("cut", breaks_after(ready, "the slot was lost")), ("at its length", ends(ready, "length")), ("for a reason nobody knows", ends(ready, "abort"))] {
        let rig = Rig::new().await;
        rig.then(answer);
        *rig.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete {
            name: SESSION.to_string(),
        });

        let frames = rig.say("it is finished").await;

        let meta = rig.meta.now();
        assert!(meta["deleted_at"].is_null(), "{how}: the session stands: {meta}");
        let said = complaints(&frames);
        assert!(said.iter().any(|m| m.contains("not executed")), "{how}: {said:?}");
    }
}

/// A deletion is looked at again before it is executed: begun while the
/// swarm's service did not answer, its session may be one of the epoch this
/// instance is in by now. It stands then, and the operator is told why.
/// The deletion of another session is executed all the same.
#[tokio::test]
async fn a_deletion_is_not_executed_on_a_session_of_the_epoch_this_instance_is_in_by_now() {
    use embra_common::proto::swarm as wire;
    for (name, stands) in [("epoch-3f9a1c2e77b0", true), ("epoch-3f9a1c2e77b0-2", true), (SESSION, false)] {
        let rig = Rig::new().await;
        let mut paused = crate::swarm::view::test_support::running(0);
        paused.phase = wire::Phase::Paused as i32;
        rig.ctx.swarm.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(paused)) });
        rig.then(says("Kept what matters. [SESSION_DELETE_READY]"));
        *rig.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete { name: name.to_string() });

        let frames = rig.say("it is finished").await;

        let told = complaints(&frames).into_iter().any(|m| m == format!("Not run: /sessions delete. Session '{name}' is the session of epoch 3f9a1c2e77b0, which this instance is in: it is deleted like any other once the epoch is over."));
        assert_eq!((told, rig.meta.now()["deleted_at"].is_null()), (stands, stands), "{name}: {frames:?}");
    }
}

/// A deletion that executes on the session the consoles are in moves every
/// console into none: a deletion that waits at another console ends with
/// it, said to every console after the move.
#[tokio::test]
async fn deleting_the_session_in_use_ends_the_deletion_that_waits_at_another_console() {
    let rig = Rig::new().await;
    let (second, mut events) = rig.another_console();
    rig.then(says("Kept what matters. [SESSION_DELETE_READY]"));
    *rig.ctx.pending_session_delete.lock().await = Some(PendingSessionDelete { name: SESSION.to_string() });
    *second.pending_session_delete.lock().await = Some(PendingSessionDelete { name: "notes".to_string() });

    rig.say("it is finished").await;

    assert!(!rig.meta.now()["deleted_at"].is_null(), "the session is deleted");
    assert!(second.pending_session_delete.lock().await.is_none());
    let mut said = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            mirror::BusEvent::Session(moved, _) => said.push(format!("moved:{:?}", moved.session)),
            mirror::BusEvent::Notice { text, .. } => said.push(text),
            _ => {}
        }
    }
    assert_eq!(said, ["moved:None", "Session delete flow for 'notes' cancelled: the consoles are in no session now."]);
}

/// A provider whose request never comes back: it says when it was asked
/// and when its request was dropped.
struct Waits {
    asked: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicBool>,
}

struct SaysWhenDropped(Arc<AtomicBool>);

impl Drop for SaysWhenDropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A provider that answers what it is scripted with.
struct Answers(std::result::Result<Vec<StreamEvent>, &'static str>);

macro_rules! scripted_provider {
    ($provider:ty, |$this:ident| $stream_turn:expr) => {
        #[tonic::async_trait]
        impl LlmProvider for $provider {
            fn display_name(&self) -> &str {
                "scripted"
            }

            fn kind(&self) -> ProviderKind {
                ProviderKind::LmStudio
            }

            fn base_url(&self) -> &str {
                "http://scripted.invalid"
            }

            async fn validate_key(&self, _key: &str) -> crate::provider::ValidationResult {
                crate::provider::ValidationResult::Valid
            }

            async fn stream_turn(
                &self,
                _messages: &[ApiMessage],
                _system: &SystemPromptBundle,
                _tools: &ToolManifest,
                _options: LlmRequestOptions,
            ) -> std::result::Result<BoxStream<'static, StreamEvent>, crate::provider::ProviderError> {
                let $this = self;
                $stream_turn
            }

            fn build_tool_manifest(
                &self,
                _descriptors: &[&'static tools::registry::ToolDescriptor],
            ) -> ToolManifest {
                ToolManifest { wire_json: json!([]) }
            }
        }
    };
}

scripted_provider!(Waits, |this| {
    let _request = SaysWhenDropped(this.dropped.clone());
    this.asked.notify_one();
    std::future::pending().await
});

scripted_provider!(Answers, |this| {
    use futures::StreamExt;
    match &this.0 {
        Ok(events) => Ok(futures::stream::iter(events.clone()).boxed()),
        Err(refusal) => Err(crate::provider::ProviderError::Http { status: 400, body: refusal.to_string() }),
    }
});

/// One model call on `provider`, with a stop observer: the turn it comes
/// back as, and the frames it sent.
async fn one_call(
    provider: &dyn LlmProvider,
    stop_rx: watch::Receiver<u64>,
) -> (crate::provider::AssistantTurn, Vec<ResponseType>) {
    let system = SystemPromptBundle { text: "s".into(), session_name: SESSION.into() };
    let tools = ToolManifest { wire_json: json!([]) };
    let (tx, mut rx) = mpsc::channel(64);
    let call = ModelCall {
        provider,
        system: &system,
        tools: &tools,
        options: LlmRequestOptions::default(),
        tx: &tx,
        config_name: "Embra",
    };
    let mut stop = StopCheck::new(stop_rx);
    let turn = call.run(&[ApiMessage::user_text("hi")], &mut stop).await;
    drop(tx);
    let mut frames = Vec::new();
    while let Some(Ok(frame)) = rx.recv().await {
        frames.push(frame.response_type.expect("a typed frame"));
    }
    (turn, frames)
}

/// The stop while the request waits: the call ends as a stop with nothing
/// written, and the request is dropped, which is what closes its
/// connection and stops a local model server.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_wait_for_an_answer_ends_the_call_and_drops_the_request() {
    let provider = Waits { asked: Arc::default(), dropped: Arc::default() };
    let (stop_tx, stop_rx) = watch::channel(0u64);
    let asked = provider.asked.clone();
    let stop = async {
        asked.notified().await;
        stop_tx.send_modify(|v| *v += 1);
    };
    let ((turn, frames), ()) = tokio::time::timeout(std::time::Duration::from_secs(3600), async {
        tokio::join!(one_call(&provider, stop_rx), stop)
    })
    .await
    .expect("the stop ends the call");

    assert_eq!(turn.outcome, TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop));
    assert!(turn.content.is_empty());
    assert!(provider.dropped.load(Ordering::SeqCst), "the request was dropped");
    assert_eq!(complaints(&frames), [] as [&str; 0], "the loop says the stop, once, at the turn's end");
}

/// A request that fails before its stream comes back as a turn, with the
/// provider's words shown to the operator; it was an error that left the
/// turn's function.
#[tokio::test]
async fn a_request_that_fails_before_its_stream_is_a_cut_call_with_no_text() {
    let provider = Answers(Err("no such model"));
    let (_stop_tx, stop_rx) = watch::channel(0u64);

    let (turn, frames) = one_call(&provider, stop_rx).await;

    assert!(is_cut(&turn));
    assert!(turn.content.is_empty());
    assert_eq!(complaints(&frames), ["Brain error: HTTP 400: no such model"]);
    assert_eq!(dones(&frames), [] as [&str; 0], "the turn's closing frames send the Done");
}

/// A stream that ends without its result: the text that had arrived comes
/// back with the turn, and no `Done` has closed it yet.
#[tokio::test]
async fn a_stream_that_ends_without_a_result_keeps_what_had_arrived() {
    let provider = Answers(Ok(vec![
        StreamEvent::TextDelta("Two plus ".into()),
        StreamEvent::TextDelta("two is".into()),
        StreamEvent::Error("the slot was lost".into()),
    ]));
    let (_stop_tx, stop_rx) = watch::channel(0u64);

    let (turn, frames) = one_call(&provider, stop_rx).await;

    assert!(is_cut(&turn));
    assert_eq!(turn_text(&turn), "Two plus two is");
    assert_eq!(undelivered_after(&turn).as_deref(), Some("Two plus two is"));
    assert_eq!(complaints(&frames), ["Brain error: the slot was lost"]);
    assert_eq!(dones(&frames), [] as [&str; 0]);
}

/// What the brain says outside a turn: a command's answer.
/// Every system frame that says something to the operator: the history's
/// length is for a page's count and says nothing.
fn said(frames: &[ResponseType]) -> Vec<&str> {
    frames
        .iter()
        .filter_map(|f| match f {
            ResponseType::System(m) if m.msg_type != SystemMessageType::HistoryLength as i32 => Some(m.content.as_str()),
            _ => None,
        })
        .collect()
}

/// The messages of a request that are not the system prompt, as JSON.
fn conversation(request: &Value) -> Vec<Value> {
    request["messages"].as_array().expect("messages").iter().filter(|m| m["role"] != "system").cloned().collect()
}

/// A turn is cut after a tool call. `/continue` sends the call that failed
/// once more as it was: the operator's message, the model's own step with
/// its tool call, and the tool's result, none of which a history keeps. The
/// reply is saved after the cut turn, under the brain's own row.
#[tokio::test]
async fn continue_sends_the_cut_calls_messages_again() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10"))
        .then(refuses(400, "context length exceeded"))
        .then(says("It is 1024."));

    let cut = rig.say("two to the ten?").await;
    assert!(
        complaints(&cut).iter().any(|m| m.contains("/continue")),
        "the cut's notice names the way on: {:?}",
        complaints(&cut)
    );
    let frames = rig.command("/continue", "").await;

    assert_eq!(dones(&frames), ["It is 1024."]);
    assert_eq!(complaints(&frames), [] as [&str; 0]);
    let asked = rig.asked().await;
    assert_eq!(asked.len(), 3);
    assert_eq!(asked[2]["messages"], asked[1]["messages"], "the same call, to the byte of its messages");
    let sent = conversation(&asked[2]);
    assert_eq!(sent.last().expect("messages")["role"], "tool", "it ends on the tool's result: {sent:?}");
    assert_eq!(
        rig.saved(),
        [
            row("user", "two to the ten?"),
            row("assistant", &format!("Let me work it out.\n\n{CUT_AFTER_TEXT}")),
            row("user", "[continue the turn that was cut]"),
            row("assistant", "It is 1024."),
        ]
    );
}

/// What the cut turn's first call counted is no count of the turn that
/// continues it. Another model's turn can stand between the two (a turn of
/// the brain's own making leaves the cut one kept), and its later count is
/// the size the session has: the earlier one took its place in the
/// session's record where the continued call was not counted (a review of
/// 2026-12-27).
#[tokio::test]
async fn a_continued_turn_leaves_the_session_no_count_of_the_cut_one() {
    use crate::provider::context;
    const MODEL: &str = "turn-test-model-that-is-continued";
    const BETWEEN: &str = "turn-test-model-in-between";
    let rig = Rig::new().await;
    rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!(MODEL);
    let call = json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "calculate", "arguments": "{\"expression\":\"2 ** 10\"}"}}]});
    let counted = format!(
        "{}{}data: {}\n\ndata: [DONE]\n\n",
        chunk(call, None),
        chunk(json!({}), Some("tool_calls")),
        json!({"choices": [], "usage": {"prompt_tokens": 41_000, "completion_tokens": 9, "total_tokens": 41_009}})
    );
    rig.then(stream(counted)).then(refuses(400, "busy")).then(says("It is 1024."));
    rig.say("two to the ten?").await;
    assert_eq!(rig.meta.now()["last_request"], json!({"tokens": 41_000, "model": MODEL}), "the cut turn's own count");

    let began = chrono::Utc::now();
    context::note(SESSION, BETWEEN, 96_000);
    let store = rig.ctx.session_mgr.read().await.store();
    store.append_turn(SESSION, &[Message::user("[a trigger]"), Message::assistant("Done.")], None, None, Some((BETWEEN, began))).await.unwrap();

    let frames = rig.command("/continue", "").await;
    assert_eq!(dones(&frames), ["It is 1024."]);
    assert_eq!(rig.meta.now()["last_request"], json!({"tokens": 96_000, "model": BETWEEN}));
}

/// A text file the operator attached reads back in every later turn as its
/// own turn showed it: what it showed is saved with the turn, and nothing
/// is read at the file's path again. Reading it again would let a link put
/// there after the turn (a repository the model cloned can hold one) hand
/// the model the file it names, the operator's secrets among them. The
/// record of the running turn on the session's meta document holds the text
/// too.
#[tokio::test]
async fn an_attached_text_file_reads_back_as_its_turn_showed_it_whatever_stands_at_its_path() {
    let rig = Rig::new().await;
    let dir = std::env::temp_dir().join(format!("embra-turn-file-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("map.md");
    std::fs::write(&path, "the old coast").unwrap();
    let (upload, _) = media::text::read_text_file(&path).await.unwrap();
    rig.ctx.session_mgr.write().await.stage_file(SESSION, upload);
    rig.then(says("Read.")).then(says("As I said."));

    assert_eq!(dones(&rig.say("read it").await), ["Read."]);
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/proc/self/status", &path).unwrap();
    assert_eq!(dones(&rig.say("and again?").await), ["As I said."]);

    let asked = rig.asked().await;
    let shown = &conversation(&asked[0])[0];
    assert!(shown.to_string().contains("the old coast"), "{shown}");
    assert_eq!(&conversation(&asked[1])[0], shown, "the message as it was sent");
    let saved = rig.history.now()["turns"][0].clone();
    assert_eq!(saved["attachments"][0]["text"], "the old coast");
    // The record the turn left when it started has it too: a turn that a
    // restart cuts is saved from there (`sessions::open_turn`).
    let records = rig.writes_of(META).await;
    let opened = records.iter().find_map(|written| written["open_turns"].get(0)).expect("a record at the turn's start");
    assert_eq!(opened["message"]["attachments"], saved["attachments"], "{opened}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// One picture of a message that cannot be read refuses the message. What
/// `/attach` had staged beside it stays, the text file here, and goes with
/// the next message that is sent. The picture is staged no more, or it
/// would refuse that one as well, and every one after it.
#[tokio::test]
async fn a_message_that_is_refused_for_one_attachment_leaves_what_was_staged() {
    let rig = Rig::new().await;
    let dir = std::env::temp_dir().join(format!("embra-turn-staged-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("map.md");
    std::fs::write(&path, "the old coast").unwrap();
    let (upload, _) = media::text::read_text_file(&path).await.unwrap();
    // The store has no such picture.
    let gone: media::MediaMeta = serde_json::from_value(json!({
        "id": "att-20260820T153012Z-0000dead", "file": "att-20260820T153012Z-0000dead.png", "media_type": "image/png", "width": 2, "height": 2,
        "byte_size": 70, "name": "a.png", "origin": "attached", "session": SESSION, "created_at": "", "sha256": ""
    }))
    .unwrap();
    {
        let mut sessions = rig.ctx.session_mgr.write().await;
        sessions.stage_file(SESSION, upload);
        sessions.stage_media(SESSION, gone);
    }

    let refused = rig.say("look at both").await;
    assert!(refused.iter().any(|frame| matches!(frame, ResponseType::System(m) if m.content.contains("could not be read") && m.content.contains("Nothing was sent. It is staged no more"))), "{refused:?}");
    assert!(rig.asked().await.is_empty(), "no model call");
    {
        let sessions = rig.ctx.session_mgr.read().await;
        assert_eq!((sessions.staged_media(SESSION).len(), sessions.staged_files(SESSION).len()), (0, 1), "the file is staged still");
    }
    rig.then(says("Read."));
    assert_eq!(dones(&rig.say("then the map alone").await), ["Read."]);
    assert!(conversation(&rig.asked().await[0])[0].to_string().contains("the old coast"));
    assert!(rig.ctx.session_mgr.read().await.staged_files(SESSION).is_empty(), "it was sent");

    // A file that went before its message did is staged no more either.
    let (upload, _) = media::text::read_text_file(&path).await.unwrap();
    rig.ctx.session_mgr.write().await.stage_file(SESSION, upload);
    std::fs::remove_dir_all(&dir).unwrap();
    let refused = rig.say("and again").await;
    assert!(said(&refused).iter().any(|m| m.contains("is not available") && m.contains("staged no more")), "{refused:?}");
    rig.then(says("Without it."));
    assert_eq!(dones(&rig.say("without it, then").await), ["Without it."]);
}

/// A turn tells the model what happened since the session's last one, and
/// where that starts stands on the session's record. Where that one read
/// fails the turn says that it does not know: the next one starts behind it,
/// and a reminder that fired would be told by none.
#[tokio::test]
async fn a_turn_whose_sessions_record_is_not_read_says_what_it_does_not_know() {
    /// The record, but for one read of it.
    struct AllButOne {
        record: Stored,
        unread: usize,
        asked: std::sync::atomic::AtomicUsize,
    }
    impl Respond for AllButOne {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            if self.asked.fetch_add(1, Ordering::SeqCst) == self.unread { ResponseTemplate::new(500) } else { self.record.respond(request) }
        }
    }
    let mut told = Vec::new();
    for unread in 0..8 {
        let rig = Rig::new().await;
        let record = AllButOne { record: rig.meta.clone(), unread, asked: Default::default() };
        Mock::given(method("POST")).and(path(format!("/sessions.{SESSION}.meta/query"))).respond_with(record).with_priority(1).mount(&rig.server).await;
        rig.then(says("Good morning."));
        rig.say("hello").await;
        if let Some(asked) = rig.asked().await.first() {
            let read = conversation(asked).last().unwrap().to_string();
            told.push(read.contains("was not read, since the database did not answer") && read.contains("reminder_list") && read.contains("hello"));
        }
    }
    assert_eq!(told.iter().filter(|told| **told).count(), 1, "the one read that says where the events start: {told:?}");
}

/// The turn a reminder asked for is on record from its start, and the
/// reminder is settled then: a brain that ends in the middle of the turn
/// hands it over no second time.
#[tokio::test]
async fn a_reminders_turn_settles_it_once_the_turn_is_on_record() {
    let rig = Rig::new().await;
    Mock::given(method("PATCH")).and(path("/reminders/docs/tea")).respond_with(data(json!({}))).mount(&rig.server).await;
    let settled = async || -> Vec<Value> {
        let seen = rig.server.received_requests().await.unwrap_or_default();
        seen.iter().filter(|r| r.method.as_str() == "PATCH" && r.url.path() == "/reminders/docs/tea").map(|r| serde_json::from_slice(&r.body).unwrap()).collect()
    };
    rig.then_holds();
    let in_the_middle_of_it = async {
        rig.script.held.notified().await;
        while settled().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        rig.stop_tx.send_modify(|v| *v += 1);
    };
    let trigger = crate::sessions::TriggerTurn { reminder: Some("tea".to_string()), ..tea() };
    tokio::time::timeout(std::time::Duration::from_secs(120), async { tokio::join!(rig.trigger(trigger, "[Reminder fired] the tea is ready"), in_the_middle_of_it) })
        .await
        .expect("it is settled while the model is still asked");
    assert_eq!(settled().await, [json!({"owed": false})]);
}

/// The call goes back under the system prompt it had. A turn may change
/// what that prompt is built from (`set_name` stores another name): the
/// continued call is still the one that failed, whole, on every provider,
/// and once more when it is cut again. The new name is the next turn's.
#[tokio::test]
async fn a_continued_call_goes_back_under_the_system_prompt_it_had() {
    type Says = fn(&str, bool) -> ResponseTemplate;
    let cases: [(&str, &str, Says); 4] = [
        ("anthropic", "/anthropic/", anthropic_says),
        ("gemini", "/gemini/", gemini_says),
        ("openai", "/openai/", openai_says),
        ("lm_studio", "", |text, _| says(text)),
    ];
    for (provider, prefix, says) in cases {
        let rig = if prefix.is_empty() { Rig::new().await } else { Rig::on(provider).await };
        let asked = async || if prefix.is_empty() { rig.asked().await } else { rig.asked_at(prefix).await };
        rig.then(refuses(400, r#"{"error": {"message": "busy"}}"#))
            .then(refuses(400, r#"{"error": {"message": "busy"}}"#))
            .then(says("Four.", true))
            .then(says("Juno.", true));
        rig.say("two plus two?").await;
        // What `set_name` leaves behind.
        rig.config.0.lock().unwrap()["name"] = json!("Juno");
        rig.command("/continue", "").await;
        rig.command("/continue", "").await;
        rig.say("and your name?").await;

        let asked = asked().await;
        assert_eq!(asked.len(), 4, "{provider}");
        assert!(asked[0].to_string().contains("Embra"), "{provider}: the prompt names the intelligence");
        assert_eq!(asked[1], asked[0], "{provider}: the call that failed, the whole of it");
        assert_eq!(asked[2], asked[0], "{provider}: and again");
        assert!(!asked[2].to_string().contains("Juno") && asked[3].to_string().contains("Juno"), "{provider}: the next turn has the new name");
    }
}

/// A turn that is cut again is kept again, as it then stands.
#[tokio::test]
async fn a_continued_turn_that_is_cut_can_be_continued_again() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "busy")).then(refuses(400, "busy")).then(says("Four."));

    rig.say("two plus two?").await;
    let again = rig.command("/continue", "").await;
    assert!(complaints(&again).iter().any(|m| m.contains("/continue")), "{:?}", complaints(&again));
    let frames = rig.command("/continue", "").await;

    assert_eq!(dones(&frames), ["Four."]);
    let asked = rig.asked().await;
    assert_eq!(asked[1]["messages"], asked[0]["messages"]);
    assert_eq!(asked[2]["messages"], asked[0]["messages"]);
}

/// A message of the operator's after a cut goes on from where the session
/// is; the cut turn is no longer one to continue, and the model was told
/// of it by that message's turn.
#[tokio::test]
async fn continue_is_refused_once_the_operator_has_gone_on() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model")).then(says("Never mind then."));

    rig.say("two plus two?").await;
    rig.say("never mind").await;
    let frames = rig.command("/continue", "").await;

    assert_eq!(rig.asked().await.len(), 2, "no call for a turn that is not kept");
    assert!(said(&frames).iter().any(|m| m.starts_with("Nothing to continue.")), "{:?}", said(&frames));
    assert_eq!(rig.saved().len(), 4);
}

#[tokio::test]
async fn continue_with_no_turn_cut_says_so_and_calls_no_model() {
    let rig = Rig::new().await;
    let frames = rig.command("/continue", "").await;
    assert!(said(&frames).iter().any(|m| m.starts_with("Nothing to continue.")), "{:?}", said(&frames));
    assert_eq!(rig.asked().await.len(), 0);
    assert_eq!(rig.saved().len(), 0);
}

/// The call is the same call only on the model it was made for. After a
/// switch `/continue` is refused with both names, and the turn stays kept:
/// back on its model it runs.
#[tokio::test]
async fn continue_is_refused_on_another_model_and_runs_back_on_its_own() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "busy")).then(says("Four."));

    rig.say("two plus two?").await;
    rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("another");
    let refused = rig.command("/continue", "").await;
    assert!(
        said(&refused).iter().any(|m| m.contains("ran on LM Studio scripted") && m.contains("LM Studio another")),
        "{:?}",
        said(&refused)
    );
    assert_eq!(rig.asked().await.len(), 1);

    rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("scripted");
    let frames = rig.command("/continue", "").await;
    assert_eq!(dones(&frames), ["Four."]);
}

/// `/continue` waits for the turn that runs like any other turn, and that
/// one may leave another model behind it: the call it would send again is in
/// the shape of the model it was made for. What it goes on with is looked at
/// again once the wait is over; the turn stays kept.
#[tokio::test]
async fn a_continue_that_waited_looks_again_at_what_it_would_go_on_with() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "busy")).then(says("Four."));
    rig.say("two plus two?").await;

    let running = rig.ctx.turns.gate.enter(Holder::Turn).await;
    let (refused, ()) = tokio::join!(rig.command("/continue", ""), async {
        let in_line = async {
            while rig.ctx.turns.gate.waiting() == 0 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(120), in_line).await.expect("it waits for the turn that runs");
        rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("another");
        drop(running);
    });
    assert_eq!(rig.asked().await.len(), 1, "no model is sent the other one's call");
    assert!(said(&refused).iter().any(|m| m.contains("ran on LM Studio scripted") && m.contains("LM Studio another")), "{:?}", said(&refused));
    assert_eq!(rig.saved().len(), 2, "and nothing is saved of it");
    let busy: Vec<bool> = refused.iter().filter_map(|f| if let ResponseType::Thinking(t) = f { Some(t.is_thinking) } else { None }).collect();
    assert_eq!(busy, [true, false], "the console was busy while its turn waited, and is not once it was refused");

    rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("scripted");
    let frames = rig.command("/continue", "").await;
    assert_eq!(dones(&frames), ["Four."]);
}

/// A turn that is refused after its wait has no `Done` that ends the busy
/// sign its console was shown. That goes away before the next turn gets the
/// gate: the next may be another console's, which this one is shown as busy
/// with, and would then be shown idle under it.
#[tokio::test]
async fn a_refused_turns_busy_sign_goes_away_before_the_next_turn_runs() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "busy"));
    rig.say("two plus two?").await;
    // Another console is shown every turn: this one's frames go through a
    // tee, which is emptied once the turn has ended.
    let (other, _events) = rig.another_console();
    other.mirror.set_all(true);
    let gate = &rig.ctx.turns.gate;
    let in_line = async |waiting: usize| {
        while gate.waiting() < waiting {
            tokio::task::yield_now().await;
        }
    };
    let busy = |name: &str| ConversationResponse { response_type: Some(ResponseType::Thinking(ThinkingState { is_thinking: true, name: name.to_string(), current_tool: String::new() })) };

    let running = gate.enter(Holder::Turn).await;
    let (tx, mut frames) = mpsc::channel(100);
    let typed = SlashCommand { command: "/continue".to_string(), args: String::new() };
    let refused = handle_request(ConversationRequest { request_type: Some(conversation_request::RequestType::SlashCommand(typed)) }, &tx, &rig.ctx, "UTC", "", &rig.stop_rx);
    let next = async {
        in_line(1).await;
        let (_pass, ()) = tokio::join!(gate.enter(Holder::Turn), async {
            in_line(2).await;
            rig.config.0.lock().unwrap()["openai_compat"]["lm_studio_model"] = json!("another");
            drop(running);
        });
        tx.send(Ok(busy("the next turn"))).await.unwrap();
    };
    let both = async { tokio::join!(refused, next) };
    let (ended, ()) = tokio::time::timeout(std::time::Duration::from_secs(120), both).await.expect("both have had the gate");
    ended.expect("the turn returns without an error of its own");
    drop(tx);

    let mut shown = Vec::new();
    while let Some(frame) = frames.recv().await {
        if let Some(ResponseType::Thinking(t)) = frame.unwrap().response_type {
            shown.push((t.is_thinking, t.name));
        }
    }
    assert_eq!(shown, [(true, String::new()), (false, String::new()), (true, "the next turn".to_string())]);
}

/// A continued turn that ends before it calls the model has gone on with
/// nothing: the turn that was cut is there for the next `/continue`.
#[tokio::test]
async fn a_continued_turn_that_ends_before_its_call_leaves_the_cut_turn_kept() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "busy")).then(says("Four."));
    rig.say("two plus two?").await;
    Mock::given(method("POST"))
        .and(path(format!("/sessions.{SESSION}.history/query")))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;

    let frames = rig.command("/continue", "").await;
    assert!(complaints(&frames).iter().any(|m| m.starts_with("Could not load the history of session")), "{:?}", complaints(&frames));
    assert_eq!(rig.asked().await.len(), 1);
    let frames = rig.command("/continue", "").await;
    assert_eq!(dones(&frames), ["Four."], "{:?}", said(&frames));
}

/// An armed key step takes the operator's next message as an API key. A
/// command other than `/provider` ends the step, `/continue` among them,
/// and says so; the row the continued turn is saved under is the brain's
/// own and is never read as a key: the turn runs.
#[tokio::test]
async fn a_continued_turn_ends_an_armed_key_step_and_its_row_is_never_read_as_a_key() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "busy")).then(says("Four."));

    rig.say("two plus two?").await;
    *rig.ctx.pending_key_setup.lock().await = Some(KeySetupStep::Key(ProviderKind::Anthropic));
    let frames = rig.command("/continue", "").await;

    assert_eq!(dones(&frames), ["Four."]);
    assert!(said(&frames).contains(&"The Anthropic key setup is cancelled: no key was stored."), "{:?}", said(&frames));
    assert_eq!(*rig.ctx.pending_key_setup.lock().await, None);
}

const META: &str = "/sessions.main.meta/docs/m1";
const HISTORY: &str = "/sessions.main.history/docs/h1";

/// A turn's message and reply are written when the turn ends, and a process
/// that ends first left nothing. The message is on the session's meta
/// document before the first model call, and off it once the turn is saved.
#[tokio::test]
async fn a_turn_is_on_record_before_its_first_call_and_off_it_once_saved() {
    let rig = Rig::new().await;
    rig.then_holds();

    rig.say_and_stop_at_the_held_call("two plus two?", async || {
        let open = rig.meta.now()["open_turns"].clone();
        let records = open.as_array().expect("a record while the turn runs");
        assert_eq!(records.len(), 1, "{open}");
        assert_eq!(records[0]["message"]["content"], json!("two plus two?"));
        assert_eq!(records[0]["message"]["role"], json!("user"));
        assert_eq!(records[0]["base_len"], json!(0));
        assert_eq!(records[0]["calls"], json!(0), "no call has completed");
        assert_eq!(rig.saved().len(), 0, "the history holds nothing of the turn yet");
    })
    .await;

    let meta = rig.meta.now();
    assert!(meta.get("open_turns").is_none(), "saved, and no longer open: {meta}");
    assert_eq!(rig.saved().len(), 2);
}

/// As the turn goes on, its record takes the reply so far: what a restart
/// in the middle of the tool loop leaves behind.
#[tokio::test]
async fn the_record_of_a_turn_that_goes_on_takes_the_reply_so_far() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then_holds();

    rig.say_and_stop_at_the_held_call("two to the ten?", async || {
        let open = rig.meta.now()["open_turns"].clone();
        assert_eq!(open[0]["text"], json!("Let me work it out."), "{open}");
        assert_eq!(open[0]["calls"], json!(1), "{open}");
    })
    .await;

    assert!(rig.meta.now().get("open_turns").is_none());
}

/// What the record costs an ordinary turn: one write of the meta at the
/// start. The write that saves the turn removes it.
#[tokio::test]
async fn an_ordinary_turn_writes_its_record_once_and_the_save_removes_it() {
    let rig = Rig::new().await;
    rig.then(says("Four."));

    rig.say("two plus two?").await;

    let meta_writes = rig.writes_of(META).await;
    assert_eq!(meta_writes.len(), 2, "the record, then the save");
    assert_eq!(meta_writes[0]["open_turns"].as_array().map(Vec::len), Some(1));
    assert!(meta_writes[0].get("turn_count").is_none(), "the record's write saves nothing of the turn");
    assert!(meta_writes[1].get("open_turns").is_none());
    assert_eq!(meta_writes[1]["turn_count"], json!(2));
    assert_eq!(rig.writes_of(HISTORY).await.len(), 1, "the history is written once, as before");
}

/// The record is a precaution. A database that refuses its write costs the
/// turn nothing: it runs, and is saved at its end as it always was.
#[tokio::test]
async fn a_record_that_cannot_be_written_does_not_fail_the_turn() {
    let rig = Rig::new().await;
    Mock::given(method("PUT"))
        .and(path(META))
        .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;
    rig.then(says("Four."));

    let frames = rig.say("two plus two?").await;

    assert_eq!(dones(&frames), ["Four."]);
    assert_eq!(complaints(&frames), [] as [&str; 0]);
    assert_eq!(rig.saved(), [row("user", "two plus two?"), row("assistant", "Four.")]);
}

/// A session's history is one document, and the database takes 16 MiB for
/// one. The turn that no longer fits is not saved, and no waiting mends it:
/// the operator is told to go on in a new session, and nothing of the turn
/// is left on record as open.
#[tokio::test]
async fn a_turn_that_no_longer_fits_its_session_says_to_start_a_new_one() {
    let rig = Rig::new().await;
    Mock::given(method("PUT"))
        .and(path(HISTORY))
        .respond_with(ResponseTemplate::new(413).set_body_json(json!({"ok": false, "error": {"code": "DOCUMENT_TOO_LARGE", "message": "Document too large"}})))
        .with_priority(1)
        .mount(&rig.server)
        .await;
    rig.then(says("Four."));

    let frames = rig.say("two plus two?").await;

    assert_eq!(dones(&frames), ["Four."]);
    assert_eq!(
        complaints(&frames),
        ["This turn was not saved: with it the history of session 'main' is past the 16 MiB the database takes for one document. The reply above stands, but the history does not carry it. Go on in a new session: /new <name>"]
    );
    assert!(rig.meta.now().get("open_turns").is_none(), "{}", rig.meta.now());
    // An epoch's session goes on by the epoch's own command, which is
    // refused once the epoch is over.
    let of_an_epoch = super::turn::not_saved("epoch-3f9a1c2e77b0", &crate::sessions::SessionError::Full("epoch-3f9a1c2e77b0".into()));
    assert!(of_an_epoch.ends_with("Go on in a new session: /swarm roll now, or /new <name> once the epoch is over"), "{of_an_epoch}");
}

/// A cut turn is saved, so its record goes with the save like any other's.
#[tokio::test]
async fn a_cut_turn_leaves_no_record_behind() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model"));

    rig.say("two plus two?").await;

    assert!(rig.meta.now().get("open_turns").is_none(), "{}", rig.meta.now());
    assert_eq!(rig.saved().len(), 2);
}

/// The two halves together. What the database holds while a turn runs is
/// what a power cut leaves; the step that runs at the next boot is run on
/// it here. The session then holds the turn: the operator's message, the
/// reply as far as it got, and the restart's marker.
#[tokio::test]
async fn a_turn_in_flight_when_the_process_ends_is_in_its_session_at_the_next_boot() {
    let rig = Rig::new().await;
    Mock::given(method("GET"))
        .and(path("/_collections"))
        .respond_with(data(json!([
            {"name": format!("sessions.{SESSION}.meta"), "doc_count": 1},
            {"name": format!("sessions.{SESSION}.history"), "doc_count": 1},
        ])))
        .mount(&rig.server)
        .await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then_holds();

    rig.say_and_stop_at_the_held_call("two to the ten?", async || {
        crate::sessions::open_turn::recover(&rig.ctx.db).await;

        assert_eq!(
            rig.saved(),
            [
                row("user", "two to the ten?"),
                row("assistant", "Let me work it out.\n\n(response interrupted by an embraOS restart)"),
            ]
        );
        let meta = rig.meta.now();
        assert!(meta.get("open_turns").is_none(), "{meta}");
        assert_eq!(meta["turn_count"], json!(2));
        assert!(meta["events_seen_at"].is_string(), "a call had completed: {meta}");
    })
    .await;
}

// ── A turn on the disk ──────────────────────────────────────────────

/// The database answers a write that the kernel still holds, and a power
/// cut takes what the kernel holds (`durable`). A turn has DATA written out
/// when it goes on record and when it is saved: two requests for a turn of
/// one call.
#[tokio::test]
async fn a_turn_has_data_written_out_at_its_start_and_at_its_save() {
    let rig = Rig::new().await;
    rig.then(says("Four."));
    let before = crate::durable::asked();

    rig.say("two plus two?").await;

    assert_eq!(crate::durable::asked() - before, 2);
}

/// And twice for each call that goes on: with the record of the reply so
/// far, before its tools run, and with what the tools did, before the model
/// is asked again. A long turn cut by the power is in its session up to its
/// last finished call, and the turn after it is told which tool calls had
/// finished.
#[tokio::test]
async fn a_turn_that_goes_on_has_data_written_out_after_each_call() {
    let rig = Rig::new().await;
    rig.then(calculates("Let me work it out.", "2 ** 10")).then(says("It is 1024."));
    let before = crate::durable::asked();

    rig.say("two to the ten?").await;

    assert_eq!(
        crate::durable::asked() - before,
        4,
        "the record, the record after the first call, the tool call's trace before the second call, the save"
    );
    // The trace's write is not left running beside the turn: it was waited
    // for before the model was asked again, and is there when the turn ends.
    assert_eq!(rig.traces.docs.lock().unwrap().len(), 1);
}

/// A cut turn is saved like any other, and as durably.
#[tokio::test]
async fn a_cut_turn_has_data_written_out_at_its_save_too() {
    let rig = Rig::new().await;
    rig.then(refuses(400, "no such model"));
    let before = crate::durable::asked();

    rig.say("hello?").await;

    assert_eq!(crate::durable::asked() - before, 2);
    assert_eq!(rig.saved().len(), 2, "the message and the marker");
}

// ── The same turn loop on Anthropic and on Gemini ───────────────────

/// An Anthropic stream that says `text`. A finished one closes with the
/// model's reason to stop and `message_stop`; an unfinished one is a body
/// that just ends.
fn anthropic_says(text: &str, finished: bool) -> ResponseTemplate {
    let mut events = vec![
        json!({"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant",
            "content": [], "model": "scripted", "usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
    ];
    if finished {
        events.push(json!({"type": "content_block_stop", "index": 0}));
        events.push(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}));
        events.push(json!({"type": "message_stop"}));
    }
    stream(events.iter().map(|e| format!("data: {e}\n\n")).collect())
}

/// A Gemini stream that says `text`: its one chunk carries `finishReason`
/// when the reply is finished, and none when the body just ends.
fn gemini_says(text: &str, finished: bool) -> ResponseTemplate {
    let mut candidate = json!({"content": {"role": "model", "parts": [{"text": text}]}, "index": 0});
    if finished {
        candidate["finishReason"] = json!("STOP");
    }
    stream(format!("data: {}\n\n", json!({"candidates": [candidate]})))
}

/// OpenAI's Responses stream: the text, then, when `finished`, the item and
/// the response's end.
fn openai_says(text: &str, finished: bool) -> ResponseTemplate {
    let item = json!({"type": "message", "id": "msg_t1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]});
    let mut events = vec![json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": text})];
    if finished {
        events.push(json!({"type": "response.output_item.done", "output_index": 0, "item": item}));
        events.push(json!({"type": "response.completed", "response": {"status": "completed", "output": [item]}}));
    }
    stream(events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect::<String>())
}

fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(role, text)| (role.to_string(), text.to_string())).collect()
}

/// A turn leaves its session's reading on every wire: how large the
/// request was as the provider counted it, the part its cache served
/// included, for the session the turn ran in and the model that read it
/// (`provider::context`). Anthropic names the three parts apart, and they
/// are added; Gemini's `promptTokenCount` and OpenAI's `input_tokens` are
/// the whole input; a local server is asked for its `usage` and says it
/// after the reply's end. The wire's one `usage` line in the log says the
/// same size and the parts of it the provider named, a measured zero among
/// them; a part nobody named is not in the line.
#[tokio::test]
async fn a_turn_leaves_its_sessions_reading_on_every_wire() {
    let framed = |events: Vec<Value>, named: bool| -> ResponseTemplate {
        stream(events.iter().map(|e| if named { format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()) } else { format!("data: {e}\n\n") }).collect::<String>())
    };
    let anthropic = |usage: Value| framed(
        vec![
            json!({"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant", "content": [], "model": "scripted", "usage": usage}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Four."}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
            json!({"type": "message_stop"}),
        ],
        false,
    );
    let gemini = framed(
        vec![json!({
            "candidates": [{"content": {"role": "model", "parts": [{"text": "Four."}]}, "index": 0, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 52_000, "cachedContentTokenCount": 50_000, "candidatesTokenCount": 3, "totalTokenCount": 52_003},
        })],
        false,
    );
    let item = json!({"type": "message", "id": "msg_t1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Four.", "annotations": []}]});
    let openai = framed(
        vec![
            json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Four."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": [item],
                "usage": {"input_tokens": 61_000, "input_tokens_details": {"cached_tokens": 60_000}, "output_tokens": 2, "total_tokens": 61_002}}}),
        ],
        true,
    );
    // Ollama names the part of the prompt its cache served; LM Studio names none.
    let ollama = framed(
        vec![
            json!({"choices": [{"index": 0, "delta": {"content": "Four."}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 934, "prompt_tokens_details": {"cached_tokens": 910}, "completion_tokens": 9, "total_tokens": 943}}),
        ],
        false,
    );
    // The model is named for this test: a reading is kept for the process, by its session and its model.
    let cases: [(&str, &str, ResponseTemplate, u64, &str); 7] = [
        (
            "anthropic",
            "scripted-reading-anthropic",
            anthropic(json!({"input_tokens": 12, "cache_creation_input_tokens": 300, "cache_read_input_tokens": 41_000, "output_tokens": 0})),
            41_312,
            "input_tokens=41312 uncached_tokens=12 cached_tokens=41000 cache_write_tokens=300",
        ),
        (
            "anthropic",
            "scripted-reading-anthropic-cold",
            anthropic(json!({"input_tokens": 12, "cache_creation_input_tokens": 41_300, "cache_read_input_tokens": 0, "output_tokens": 0})),
            41_312,
            "input_tokens=41312 uncached_tokens=12 cached_tokens=0 cache_write_tokens=41300",
        ),
        ("anthropic", "scripted-reading-anthropic-bare", anthropic(json!({"input_tokens": 2_095, "output_tokens": 0})), 2_095, "input_tokens=2095 uncached_tokens=2095"),
        ("gemini", "scripted-reading-gemini", gemini, 52_000, "prompt_tokens=52000 cached_tokens=50000 output_tokens=3 total_tokens=52003"),
        ("openai", "scripted-reading-openai", openai, 61_000, "input_tokens=61000 cached_tokens=60000 output_tokens=2 total_tokens=61002"),
        ("ollama", "scripted-reading-ollama", ollama, 934, "request_tokens=934 cached_tokens=910"),
        ("lm_studio", "scripted-reading-lm-studio", says_counted("Four.", 934), 934, "request_tokens=934"),
    ];
    for (provider, model, reply, tokens, said) in cases {
        let local = matches!(provider, "lm_studio" | "ollama");
        let rig = if local { Rig::new().await } else { Rig::on(provider).await };
        {
            let mut config = rig.config.0.lock().unwrap();
            config["api_provider"] = json!(provider);
            if local {
                config["openai_compat"][format!("{provider}_endpoint")] = json!(rig.server.uri());
                config["openai_compat"][format!("{provider}_model")] = json!(model);
            } else {
                config[format!("{provider}_model")] = json!(model);
            }
        }
        assert_eq!(crate::provider::context::read_by(SESSION, model), None, "{model}");
        rig.then(reply);
        let (reading, lines) = crate::test_log::logged(async {
            let frames = rig.say("two plus two?").await;
            assert_eq!(dones(&frames).last().copied(), Some("Four."), "{model}: {frames:?}");
            // The size is noted by the wire's own task, which a turn does not wait for once it has its reply.
            let mut reading = None;
            for _ in 0..400 {
                reading = crate::provider::context::read_by(SESSION, model);
                if reading.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            reading.unwrap_or_else(|| panic!("{model}: the turn left no reading"))
        })
        .await;
        assert_eq!((reading.tokens, reading.refused, reading.model.as_str()), (tokens, false, model), "{model}");
        // The turn's save keeps it on the session's record: the model that led is named there as the wire names it.
        assert_eq!(rig.meta.now()["last_request"], json!({"tokens": tokens, "model": model}), "{model}");
        let lines: Vec<&String> = lines.iter().filter(|line| line.contains(&format!("model={model} "))).collect();
        assert_eq!(lines.len(), 1, "{model}: one line a call: {lines:?}");
        assert!(lines[0].ends_with(&format!(" session={SESSION} {said}")), "{model}: {}", lines[0]);
    }
}

/// William asked whether the cut turn and `/continue` hold on Anthropic and
/// on Gemini as on the local presets; OpenAI joined them. The turn loop is
/// one for every provider; this runs it on each cloud provider, end to end:
/// a call that is refused is a cut turn, saved with its marker, and
/// `/continue` sends the same messages again.
#[tokio::test]
async fn on_each_cloud_provider_a_refused_call_is_a_cut_turn_that_continue_sends_again() {
    type Says = fn(&str, bool) -> ResponseTemplate;
    let cases: [(&str, &str, Says, &str); 3] = [
        ("anthropic", "/anthropic/", anthropic_says, "messages"),
        ("gemini", "/gemini/", gemini_says, "contents"),
        ("openai", "/openai/", openai_says, "input"),
    ];
    for (provider, prefix, says, conversation) in cases {
        let rig = Rig::on(provider).await;
        rig.then(refuses(400, r#"{"error": {"code": 400, "type": "invalid_request_error", "message": "scripted refusal", "status": "INVALID_ARGUMENT"}}"#))
            .then(says("Four.", true));

        let frames = rig.say("two plus two?").await;

        assert_eq!(dones(&frames), [""], "{provider}: one Done closes the cut turn");
        let said = complaints(&frames);
        assert_eq!(said.len(), 2, "{provider}: the error, then the notice: {said:?}");
        assert!(said[0].starts_with("Brain error: ") && said[0].contains("scripted refusal"), "{provider}: {}", said[0]);
        assert_eq!(said[1], format!("{CUT_NOTICE} {CONTINUE_HINT}"), "{provider}");
        assert_eq!(
            rig.saved(),
            rows(&[("user", "two plus two?"), ("assistant", crate::sessions::model_view::CALL_FAILED_MARKER)]),
            "{provider}"
        );

        let frames = rig.command("/continue", "").await;

        assert_eq!(dones(&frames).last().copied(), Some("Four."), "{provider}: {frames:?}");
        assert_eq!(complaints(&frames), [] as [&str; 0], "{provider}");
        let asked = rig.asked_at(prefix).await;
        assert_eq!(asked.len(), 2, "{provider}: the refused call and the continued one");
        assert!(asked[0][conversation].is_array(), "{provider}: {}", asked[0]);
        assert_eq!(asked[0][conversation], asked[1][conversation], "{provider}: the call that failed, sent again as it was");
        assert_eq!(
            rig.saved()[2..],
            rows(&[("user", CONTINUE_ROW), ("assistant", "Four.")]),
            "{provider}"
        );
    }
}

/// The gap these providers had: a body that ended without the event that
/// closes a reply (`message_delta` with the stop reason; the chunk with
/// `finishReason`; `response.completed`) was read as a finished turn. It is
/// a cut turn like the refused call: the text that arrived is kept and
/// marked, the notice says what happened, and `/continue` sends the call
/// again.
#[tokio::test]
async fn on_each_cloud_provider_a_reply_whose_body_just_ends_is_a_cut_turn() {
    type Says = fn(&str, bool) -> ResponseTemplate;
    let cases: [(&str, &str, Says); 3] = [
        ("anthropic", "/anthropic/", anthropic_says),
        ("gemini", "/gemini/", gemini_says),
        ("openai", "/openai/", openai_says),
    ];
    for (provider, prefix, says) in cases {
        let rig = Rig::on(provider).await;
        rig.then(says("The answer is", false)).then(says("The answer is four.", true));

        let frames = rig.say("two plus two?").await;

        assert_eq!(dones(&frames), ["The answer is"], "{provider}: the text that arrived, closed once");
        assert_eq!(complaints(&frames), [format!("{STREAM_ENDED_NOTICE} {CONTINUE_HINT}").as_str()], "{provider}");
        assert_eq!(
            rig.saved(),
            rows(&[
                ("user", "two plus two?"),
                ("assistant", &format!("The answer is\n\n{}", crate::sessions::model_view::CALL_FAILED_SUFFIX)),
            ]),
            "{provider}"
        );

        let frames = rig.command("/continue", "").await;

        assert_eq!(dones(&frames).last().copied(), Some("The answer is four."), "{provider}: {frames:?}");
        assert_eq!(rig.asked_at(prefix).await.len(), 2, "{provider}");
    }
}

/// The local presets ended such a stream as `StreamEnded` already, with a
/// warning and the half reply saved as if it were whole. It is the same
/// cut turn now.
#[tokio::test]
async fn on_a_local_preset_a_reply_whose_stream_ends_without_its_finish_is_a_cut_turn() {
    let rig = Rig::new().await;
    // Text, then the body ends: no finish reason and no [DONE].
    rig.then(stream(chunk(json!({"content": "The answer is"}), None))).then(says("The answer is four."));

    let frames = rig.say("two plus two?").await;

    assert_eq!(dones(&frames), ["The answer is"]);
    assert_eq!(complaints(&frames), [format!("{STREAM_ENDED_NOTICE} {CONTINUE_HINT}").as_str()]);
    assert_eq!(
        rig.saved(),
        rows(&[
            ("user", "two plus two?"),
            ("assistant", &format!("The answer is\n\n{}", crate::sessions::model_view::CALL_FAILED_SUFFIX)),
        ])
    );

    let frames = rig.command("/continue", "").await;

    assert_eq!(dones(&frames).last().copied(), Some("The answer is four."));
    let asked = rig.asked().await;
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0]["messages"], asked[1]["messages"]);
}

/// A prompt Gemini blocked: no candidate comes back. It was saved as
/// `(no response)` with nothing said. It is said with its reason, saved as
/// a request the provider declined, and is nothing `/continue` could send
/// again with another result.
#[tokio::test]
async fn a_prompt_gemini_blocked_is_said_with_its_reason_and_is_not_kept_for_continue() {
    let rig = Rig::on("gemini").await;
    rig.then(stream(format!("data: {}\n\n", json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}}))));

    let frames = rig.say("tell me that").await;

    let said = complaints(&frames);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("Gemini blocked this prompt and generated nothing (block reason: PROHIBITED_CONTENT)."), "{}", said[0]);
    assert_eq!(rig.saved(), rows(&[("user", "tell me that"), ("assistant", "(request declined by provider: refusal)")]));

    let frames = rig.command("/continue", "").await;
    assert!(
        frames.iter().any(|f| matches!(f, ResponseType::System(m) if m.content.starts_with("Nothing to continue."))),
        "{frames:?}"
    );
    assert_eq!(rig.asked_at("/gemini/").await.len(), 1);
}

// ── A Guardian command that waits for the model ─────────────────────

/// `/guardian approve` and `/guardian define` ask the model for the
/// replicant check, and ran outside a turn: no console was told that
/// something ran, so Esc sent no stop, and a stop would have found no turn.
/// They run as a turn. The others, which ask the model nothing, do not.
#[tokio::test]
async fn a_guardian_command_that_asks_for_the_check_runs_as_a_turn_and_the_others_do_not() {
    let rig = Rig::new().await;
    let thinking = |frames: &[ResponseType]| -> Vec<(bool, String)> {
        frames
            .iter()
            .filter_map(|f| match f {
                ResponseType::Thinking(t) => Some((t.is_thinking, t.current_tool.clone())),
                _ => None,
            })
            .collect()
    };

    let frames = rig.command("/guardian", "approve no_such_tool").await;

    assert_eq!(thinking(&frames), [(true, GUARDIAN_CHECK_LABEL.to_string()), (false, String::new())]);
    assert!(
        matches!(frames.last(), Some(ResponseType::System(m)) if m.content.starts_with("guardian:")),
        "the answer follows the frame that ends the wait: {frames:?}"
    );
    assert!(!rig.ctx.in_turn.load(std::sync::atomic::Ordering::SeqCst), "the mark is gone with the command");

    let frames = rig.command("/guardian", "list").await;
    assert_eq!(thinking(&frames), []);

    // One tool's rebuild waits for its check too; the batch checks in the
    // background, where no console waits.
    let frames = rig.command("/guardian", "rebuild no_such_tool").await;
    assert_eq!(thinking(&frames), [(true, GUARDIAN_CHECK_LABEL.to_string()), (false, String::new())]);
    assert!(
        matches!(frames.last(), Some(ResponseType::System(m)) if m.content == "guardian: no such tool 'no_such_tool'."),
        "{frames:?}"
    );

    assert!(guardian_runs_the_check("approve temp_delta"));
    assert!(guardian_runs_the_check("define\n// guardian-tool: temp_delta\nfn run() {}"));
    assert!(guardian_runs_the_check("rebuild temp_delta"));
    for other in ["", "list", "status temp_delta", "reject temp_delta", "approved", "egress add host", "rebuild", "rebuild --all"] {
        assert!(!guardian_runs_the_check(other), "{other:?}");
    }
}

// ── A console that attaches while a turn runs ───────────────────────

/// The rig's session answers the probe an attach starts with, and is
/// recorded under the provider the rig runs on (an attach refuses a session
/// of another provider's).
async fn session_is_there(rig: &Rig) {
    rig.meta.doc.lock().unwrap()["provider"] = json!("lm_studio");
    Mock::given(method("GET"))
        .and(path(format!("/sessions.{SESSION}.meta")))
        .respond_with(ResponseTemplate::new(200))
        .mount(&rig.server)
        .await;
}

fn attach_to(session: &str) -> ConversationRequest {
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::SessionAttach(SessionAttach {
            session_name: session.to_string(),
            mirror: false,
        })),
    }
}

/// A turn's frames go to the console that started it. One that attaches
/// while the turn runs (a phone that reconnects, a reloaded tab) saw
/// neither the running turn nor its end. It is told what runs, shown as
/// busy so that its stop reaches the turn, given no briefing beside the
/// turn, and sent the reply when the turn has ended.
#[tokio::test]
async fn a_console_that_attaches_while_a_turn_runs_is_told_and_is_sent_the_reply_when_it_ends() {
    let rig = Rig::new().await;
    session_is_there(&rig).await;
    rig.then_holds();
    let (tx2, mut rx2) = mpsc::channel::<Result<ConversationResponse, Status>>(256);

    // The first console's turn waits at its model call; the second attaches; the turn is stopped.
    rig.say_and_stop_at_the_held_call("a question that takes long", async || {
        handle_request(attach_to(SESSION), &tx2, &rig.ctx, "UTC", "", &rig.stop_rx).await.expect("the attach");
    })
    .await;

    let mut second = Vec::new();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(20), rx2.recv())
            .await
            .unwrap_or_else(|_| panic!("the second console is sent the turn's end; it got {second:?}"))
            .expect("its stream is open")
            .expect("a frame")
            .response_type
            .expect("a typed frame");
        let done = matches!(frame, ResponseType::Done(_));
        second.push(frame);
        if done {
            break;
        }
    }
    let told = second
        .iter()
        .position(|f| matches!(f, ResponseType::System(m) if m.content.starts_with("A turn is running in this session. It began ")))
        .unwrap_or_else(|| panic!("the second console is told that a turn runs: {second:?}"));
    let ResponseType::System(notice) = &second[told] else { unreachable!() };
    assert!(notice.content.contains("with: a question that takes long\n"), "{}", notice.content);
    assert!(notice.content.contains("The model has not answered yet."), "{}", notice.content);
    assert!(
        matches!(&second[told + 1], ResponseType::Thinking(t) if t.is_thinking && t.current_tool.is_empty()),
        "it is shown as busy, which is when a console sends a stop: {second:?}"
    );
    let n = second.len();
    assert!(
        matches!(&second[n - 2], ResponseType::System(m) if m.content == "The turn that was running has ended. Its reply:"),
        "{second:?}"
    );
    assert!(
        matches!(&second[n - 1], ResponseType::Done(d) if d.full_response == crate::sessions::model_view::OPERATOR_STOP_MARKER),
        "the turn's saved reply, which ends the busy state: {second:?}"
    );
    assert_eq!(rig.asked().await.len(), 1, "the attach asked the model nothing beside the running turn");
}

/// A machine whose soul is not sealed runs no turn, whatever let a console
/// past Learning Mode: a message there ran with every tool under one line
/// of prompt. It reaches no model and is not saved, the console is told, and
/// its conversation ends, which brings it back into Learning Mode, with a
/// session active and with none. A command is answered: `/provider --setup`
/// may be what is needed, and no session is made that would keep it from
/// another provider.
#[tokio::test]
async fn a_message_on_a_machine_without_a_soul_reaches_no_model_and_ends_the_conversation() {
    let rig = Rig::new().await;
    session_is_there(&rig).await;
    Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(404)).with_priority(1).mount(&rig.server).await;
    let sent = async |request: conversation_request::RequestType| {
        let (tx, mut rx) = mpsc::channel::<Result<ConversationResponse, Status>>(64);
        let goes_on = console_request(ConversationRequest { request_type: Some(request) }, &tx, &rig.ctx, "UTC", "", &rig.stop_rx).await;
        drop(tx);
        let mut frames = Vec::new();
        while let Some(frame) = rx.recv().await {
            frames.push(frame.expect("a frame").response_type.expect("a typed frame"));
        }
        (goes_on.is_continue(), frames)
    };
    let (goes_on, frames) = sent(conversation_request::RequestType::SlashCommand(SlashCommand { command: "/help".into(), args: String::new() })).await;
    assert!(goes_on && !frames.is_empty(), "{frames:?}");

    let (goes_on, frames) = sent(conversation_request::RequestType::UserMessage(UserMessage { content: "hello?".into(), ..Default::default() })).await;
    assert!(!goes_on, "the conversation ends");
    assert!(said(&frames).iter().any(|m| m.contains("No soul is sealed") && m.contains("Learning Mode goes on")), "{frames:?}");
    assert!(rig.asked().await.is_empty(), "no model was asked");
    assert!(rig.history.doc.lock().unwrap()["turns"].as_array().unwrap().is_empty(), "and nothing was saved");

    // As it is on such a machine: no session is active, and a console that
    // attaches makes none.
    rig.ctx.session_mgr.write().await.active_session = None;
    let (goes_on, frames) = sent(attach_to("notes").request_type.unwrap()).await;
    assert!(goes_on && frames.is_empty(), "{frames:?}");
    assert_eq!(rig.ctx.session_mgr.read().await.active_session, None);
    // Nor does the command for one: its console was let out for `/provider`.
    let (goes_on, frames) = sent(conversation_request::RequestType::SlashCommand(SlashCommand { command: "/new".into(), args: "notes".into() })).await;
    assert!(goes_on && said(&frames) == [no_session_before_the_seal(&rig.ctx.db).await.unwrap()], "{frames:?}");
    assert_eq!(rig.ctx.session_mgr.read().await.active_session, None);
    let (goes_on, frames) = sent(conversation_request::RequestType::UserMessage(UserMessage { content: "hello?".into(), ..Default::default() })).await;
    assert!(!goes_on && said(&frames).iter().any(|m| m.contains("Learning Mode goes on")), "{frames:?}");
}

/// The licence's question on a configured machine, through the loop's own
/// step for a request a console sent. While the text this release carries
/// is not accepted there, a message reaches no model and is not saved, a
/// command waits, and an attach attaches the session, starts no briefing
/// and is followed by the question. Once it is accepted an attach briefs as
/// it did, and a message is a turn.
#[tokio::test]
async fn a_console_reaches_no_model_until_the_license_is_accepted() {
    let mut rig = Rig::new().await;
    session_is_there(&rig).await;
    // An instance with a conversation from before: an attach of one briefs.
    let earlier = json!([{"role": "user", "content": "earlier"}, {"role": "assistant", "content": "an earlier reply"}]);
    rig.history.doc.lock().unwrap()["turns"] = earlier.clone();
    let (root, the_license) = crate::license::test_support::machine("console-request", true);
    rig.ctx.license = license::Gate::of(Arc::new(the_license));
    let message = |text: &str| ConversationRequest {
        request_type: Some(conversation_request::RequestType::UserMessage(UserMessage { content: text.to_string(), ..Default::default() })),
    };
    let command = |command: &str| ConversationRequest {
        request_type: Some(conversation_request::RequestType::SlashCommand(SlashCommand { command: command.to_string(), args: String::new() })),
    };
    let asks = |frames: &[ResponseType]| {
        matches!(frames.last(), Some(ResponseType::Setup(p)) if p.options == ["I do not accept", "Show the full text", "I accept the license"] && p.default_value.is_empty())
    };
    let briefing_begun = async || rig.ctx.session_mgr.read().await.briefing_attempt_recent(SESSION, std::time::Duration::from_secs(3600));

    // A message, a command and an attach while the licence is open.
    let frames = rig.console(message("what did I miss?")).await;
    assert_eq!(said(&frames), [license::NOT_SENT_ON]);
    assert!(asks(&frames), "{frames:?}");
    let frames = rig.console(command("/status")).await;
    assert_eq!(said(&frames), [crate::license::command_waits("/status")]);
    let frames = rig.console(attach_to(SESSION)).await;
    assert!(said(&frames).iter().any(|m| m.starts_with("Session 'main' attached")), "the attach went through: {frames:?}");
    assert!(asks(&frames), "the question follows the attach: {frames:?}");
    assert!(!briefing_begun().await, "an attach starts no briefing while the licence is open");
    let frames = rig.console(message("I do not accept")).await;
    assert_eq!(said(&frames), [crate::license::NOT_ACCEPTED]);
    assert!(rig.asked().await.is_empty(), "no model was asked anything");
    assert_eq!(rig.history.now()["turns"], earlier, "nothing was saved");

    // The accepting answer: recorded, and no turn of its own.
    let frames = rig.console(message("I accept the license")).await;
    assert_eq!(said(&frames).len(), 1, "{frames:?}");
    assert!(said(&frames)[0].starts_with("Accepted on this machine and recorded: "), "{frames:?}");
    assert!(rig.asked().await.is_empty());

    // An attach briefs as it did.
    rig.then(says("Good to see you again."));
    let frames = rig.console(attach_to(SESSION)).await;
    assert!(!frames.iter().any(|f| matches!(f, ResponseType::Setup(_))), "asked once: {frames:?}");
    assert!(briefing_begun().await, "the attach after the answer briefs");
    assert_eq!(rig.asked().await.len(), 1);

    // And a message is a turn.
    rig.then(says("Nothing happened while you were away."));
    let frames = rig.console(message("what did I miss?")).await;
    assert_eq!(dones(&frames), ["Nothing happened while you were away."], "{frames:?}");
    assert_eq!(rig.asked().await.len(), 2);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_console_that_attaches_to_a_quiet_session_is_told_of_no_turn() {
    let rig = Rig::new().await;
    session_is_there(&rig).await;

    let frames = rig.send(attach_to(SESSION).request_type.expect("an attach")).await;

    assert!(
        frames.iter().any(|f| matches!(f, ResponseType::System(m) if m.content.starts_with("Session 'main' attached"))),
        "the attach went through: {frames:?}"
    );

    assert!(
        !frames.iter().any(|f| matches!(f, ResponseType::System(m) if m.content.contains("A turn is running"))),
        "{frames:?}"
    );
    assert!(!frames.iter().any(|f| matches!(f, ResponseType::Thinking(t) if t.is_thinking)), "{frames:?}");
}

/// Two messages that arrive together are two turns, one after the other.
/// The second waits at the gate until the first is saved, is told that it
/// waits, and asks the model with the first exchange in front of its own.
/// Before the gate (`turn_gate`) each read the history the other had not
/// written yet, and the mark that a turn runs was cleared by the one that
/// ended first.
#[tokio::test]
async fn two_turns_never_run_at_once_and_the_second_reads_what_the_first_saved() {
    let rig = Rig::new().await;
    rig.then(says("One.")).then(says("Two."));

    let (first, second) = tokio::join!(rig.say("first one"), rig.say("second one"));

    assert_eq!(dones(&first), ["One."]);
    assert_eq!(dones(&second), ["Two."]);
    assert_eq!(
        said(&second),
        ["A turn is running on this instance. Yours starts after it."],
        "the one that waits is told so, once"
    );
    assert_eq!(said(&first), [] as [&str; 0], "the first waited for nobody");
    assert!(
        matches!(&second[..2], [ResponseType::System(_), ResponseType::Thinking(t)] if t.is_thinking && t.name.is_empty()),
        "and its console shows it as busy while it waits, so that a stop from there is sent: {second:?}"
    );
    let after = second.iter().skip_while(|frame| !matches!(frame, ResponseType::Done(_)));
    assert!(!after.into_iter().any(|frame| matches!(frame, ResponseType::Thinking(_))), "its `Done` ends that, and nothing after it: {second:?}");

    let asked = rig.asked().await;
    assert_eq!(asked.len(), 2);
    assert_eq!(
        conversation(&asked[0]),
        [json!({"role": "user", "content": "first one"})],
        "the first turn's call: its own message alone"
    );
    assert_eq!(
        conversation(&asked[1]),
        [
            json!({"role": "user", "content": "first one"}),
            json!({"role": "assistant", "content": "One."}),
            json!({"role": "user", "content": "second one"}),
        ],
        "the second turn's call: the first exchange, read after its save"
    );
    assert_eq!(
        rig.saved(),
        rows(&[("user", "first one"), ("assistant", "One."), ("user", "second one"), ("assistant", "Two.")])
    );
    assert!(!rig.ctx.in_turn.load(Ordering::SeqCst), "no turn is marked as running after both");
    assert_eq!(rig.ctx.turns.gate.held_by(), None, "and the gate is free");
}

/// A `/stop` typed at a console whose own stream is idle reaches the turn
/// that another stream runs: a reminder's or a job's on the console that
/// runs it, another console's. It was answered "nothing to
/// stop" while that turn ran on. The deadline is one no loaded machine
/// reaches when the stop is heard.
#[tokio::test]
async fn a_typed_stop_ends_a_turn_that_another_stream_runs() {
    let rig = Rig::new().await;
    rig.then_holds();

    let typed_stop = async {
        rig.script.held.notified().await;
        rig.command("/stop", "").await
    };
    let (frames, stop_frames) = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        tokio::join!(rig.say("wait for it"), typed_stop)
    })
    .await
    .expect("the typed stop ends the held call");

    assert_eq!(said(&stop_frames), ["Stopping the turn that is running."]);
    assert_eq!(dones(&frames), [""]);
    let told = complaints(&frames);
    assert!(told.iter().any(|m| m.contains("stopped by operator")), "{told:?}");
    assert_eq!(
        rig.saved(),
        [row("user", "wait for it"), row("assistant", crate::sessions::model_view::OPERATOR_STOP_MARKER)]
    );

    // With nothing running the same command says so, and arms no stop for
    // the turn that comes next.
    let idle = rig.command("/stop", "").await;
    assert!(said(&idle).iter().all(|m| m.starts_with("No turn in flight")) && said(&idle).len() == 1, "{idle:?}");
    rig.then(says("Four."));
    assert_eq!(dones(&rig.say("two plus two?").await), ["Four."]);
}


/// A console's frames up to the end of a turn it is shown (`MIRROR_END`),
/// as they come. The deadline is one no loaded machine reaches.
async fn shown_to_the_end(frames: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> Vec<ResponseType> {
    let mut shown = Vec::new();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(60), frames.recv())
            .await
            .unwrap_or_else(|_| panic!("the console is shown the turn to its end; it got {shown:?}"))
            .expect("its stream is open")
            .expect("a frame")
            .response_type
            .expect("a typed frame");
        let end = matches!(&frame, ResponseType::System(m) if m.msg_type == SystemMessageType::MirrorEnd as i32);
        shown.push(frame);
        if end {
            return shown;
        }
    }
}

/// A question is the console's that was asked it (`questions`): another
/// console's message is a turn of its own and answers nothing, and another
/// console's command sets nothing aside. The console that was asked
/// answers it with its next message, which reaches no model.
#[tokio::test]
async fn a_question_is_answered_by_the_console_that_was_asked_it_alone() {
    let rig = Rig::new().await;
    let (second, _events) = rig.another_console();
    *rig.ctx.pending_backup_restore.lock().await = Some(super::update::PendingBackupRestore { name: "nightly".to_string() });
    rig.then(says("Four."));
    let message = |text: &str| conversation_request::RequestType::UserMessage(UserMessage { content: text.to_string(), ..Default::default() });

    let theirs = rig.send_at(&second, message("two plus two?")).await;
    assert_eq!(dones(&theirs), ["Four."], "a turn of its own: {theirs:?}");
    assert_eq!(rig.asked().await.len(), 1);
    rig.send_at(&second, conversation_request::RequestType::SlashCommand(SlashCommand { command: "/help".to_string(), args: String::new() })).await;
    assert!(rig.ctx.pending_backup_restore.lock().await.is_some(), "the question waits for the console that was asked it");

    let answer = rig.say("not now").await;
    assert!(answer.iter().any(|f| matches!(f, ResponseType::System(m) if m.content == "Restore of \"nightly\" not scheduled.")), "{answer:?}");
    assert!(rig.ctx.pending_backup_restore.lock().await.is_none());
    assert_eq!(rig.asked().await.len(), 1, "the answer reaches no model");
}

/// What was typed under a mask reaches no model. A command ends the key
/// setup, and the console is told that its question is over (`SetupEnded`).
/// The key that comes all the same, marked as a secret's answer, starts no
/// turn: it is stored nowhere, sent to no provider and not said back.
/// `/provider` alone leaves the key step, and says nothing of an end. A
/// setup of a local server is ended by `/provider` as well.
#[tokio::test]
async fn what_was_typed_for_a_secret_reaches_no_model_once_its_question_is_over() {
    const TYPED: &str = "made-up-value-0123";
    let rig = Rig::new().await;
    let secret = || conversation_request::RequestType::UserMessage(UserMessage { content: TYPED.to_string(), secret_answer: true, ..Default::default() });
    let ends = |frames: &[ResponseType]| frames.iter().filter(|f| matches!(f, ResponseType::SetupEnded(_))).count();
    let refused = |frames: &[ResponseType]| {
        assert!(matches!(frames, [ResponseType::System(m)] if m.content == super::questions::SECRET_NOT_SENT && m.msg_type == SystemMessageType::Warning as i32), "one line and no turn: {frames:?}");
        assert!(!format!("{frames:?}").contains(TYPED), "never said back");
    };

    *rig.ctx.pending_key_setup.lock().await = Some(super::provider_setup::KeySetupStep::Key(ProviderKind::Gemini));
    assert_eq!(ends(&rig.command("/provider", "").await), 0, "a look at the providers leaves the question");
    assert!(rig.ctx.pending_key_setup.lock().await.is_some());
    assert_eq!(ends(&rig.command("/help", "").await), 1, "another command ends it, and the console is told");
    assert!(rig.ctx.pending_key_setup.lock().await.is_none());
    refused(&rig.send(secret()).await);

    *rig.ctx.pending_openai_compat_setup.lock().await = Some(super::provider_setup::OpenAiCompatSetupState {
        preset: crate::provider::openai_compat::OpenAiCompatPreset::Ollama,
        current_endpoint: None,
        current_bearer: None,
        current_model: None,
        step: super::provider_setup::OpenAiCompatSetupStep::AwaitingEndpoint,
        model_only: false,
        gateway: None,
        native: None,
    });
    assert_eq!(ends(&rig.command("/provider", "").await), 1);
    refused(&rig.send(secret()).await);

    // A deletion that waits for its reason is not given the key for one.
    *rig.ctx.pending_session_delete.lock().await =
        Some(super::attach::PendingSessionDelete { name: "notes".to_string() });
    refused(&rig.send(secret()).await);
    assert!(rig.ctx.pending_session_delete.lock().await.take().is_some(), "it waits on");

    assert!(rig.asked().await.is_empty(), "no provider was asked anything");
    assert!(!serde_json::to_string(&rig.server.received_requests().await.unwrap_or_default().iter().map(|r| String::from_utf8_lossy(&r.body).into_owned()).collect::<Vec<_>>()).unwrap().contains(TYPED), "and no write holds it");
    rig.then(says("Hello."));
    assert_eq!(dones(&rig.say("hello").await), ["Hello."], "a message is a turn as ever");
}

/// A token is one word. A paste can bring more behind it (a password
/// manager's whole entry, a request on the next line), and stored as it came
/// it took the place of a token that worked.
#[tokio::test]
async fn a_token_with_something_behind_it_is_not_stored() {
    let rig = Rig::new().await;
    for sent in ["made-up-value\nalice\nhttps://example.org", "made-up-value and more"] {
        let frames = rig.command("/github-token", sent).await;
        assert_eq!(said(&frames), [format!("Not stored: {NOT_ONE_WORD} The stored token, if there is one, is as it was.")]);
    }
    let asked = rig.server.received_requests().await.unwrap_or_default();
    assert!(asked.iter().all(|r| r.method.as_str() == "GET" || r.url.path().ends_with("/query")), "nothing was written");
}

/// A turn's frames went to the console that started it and to no other. A
/// console that asked at its attach (`SessionAttach.mirror`) is sent
/// another console's turn as it runs: the row the turn is saved under,
/// then the very frames the turn's own console is sent, then the end.
#[tokio::test]
async fn a_console_that_asked_is_sent_another_consoles_turn_between_its_two_brackets() {
    let rig = Rig::new().await;
    let (second, events) = rig.another_console();
    second.mirror.set_all(true);
    let (sink, mut frames) = mpsc::channel(256);
    let _shown = mirror::Shown::start(second.mirror.clone(), events, sink);
    rig.then(calculates("Let me see.", "2+2")).then(says("Four."));

    let first = rig.say("two plus two?").await;
    let shown = shown_to_the_end(&mut frames).await;

    assert_eq!(dones(&first), ["Let me see.", "Four."]);
    let n = shown.len();
    assert!(
        matches!(&shown[0], ResponseType::System(m) if m.msg_type == SystemMessageType::MirrorBegin as i32 && m.content == "[user] two plus two?"),
        "the turn's row first, written as a replayed row is: {:?}",
        shown[0]
    );
    assert!(
        matches!(&shown[n - 1], ResponseType::System(m) if m.msg_type == SystemMessageType::MirrorEnd as i32 && m.content.is_empty()),
        "{:?}",
        shown[n - 1]
    );
    assert_eq!(shown[1..n - 1], first[..], "between the two: what the turn's own console was sent, frame for frame");
    assert!(first.iter().any(|f| matches!(f, ResponseType::Tool(_))), "a tool call among them: {first:?}");
}

/// A turn that is over on the bus is over before the next one begins there,
/// however slowly the console that started it takes its last frames: what
/// the bus says of the running turn (`MirrorBus::live`) is one turn's.
#[tokio::test]
async fn the_next_turn_begins_on_the_bus_once_the_one_before_has_ended_there() {
    let rig = Rig::new().await;
    let (second, mut events) = rig.another_console();
    rig.ctx.mirror.set_all(true);
    second.mirror.set_all(true);
    rig.then(says("Four.")).then(says("Six."));
    let message = |text: &str| conversation_request::RequestType::UserMessage(UserMessage { content: text.to_string(), ..Default::default() });

    let (slow, mut frames) = mpsc::channel(1);
    let first = async {
        let request = ConversationRequest { request_type: Some(message("two plus two?")) };
        handle_request(request, &slow, &rig.ctx, "UTC", "", &rig.stop_rx).await.unwrap();
        drop(slow);
    };
    let next = async {
        while !matches!(events.recv().await.unwrap(), mirror::BusEvent::Begin { .. }) {}
        rig.send_at(&second, message("and three plus three?")).await
    };
    let reads = async {
        while rig.saved().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // The first turn is saved, and its console has taken one frame of it
        // at most. The next would begin in this time.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        while frames.recv().await.is_some() {}
    };
    let (_, then, _) = tokio::join!(first, next, reads);
    assert_eq!(dones(&then), ["Six."]);
    let brackets: Vec<&str> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            mirror::BusEvent::Begin { .. } => Some("begin"),
            mirror::BusEvent::End { .. } => Some("end"),
            _ => None,
        })
        .collect();
    assert_eq!(brackets, ["end", "begin", "end"], "behind the first one's begin");
}

/// The turn a reminder asked for shows its row on every console, once: on
/// the one whose stream runs it, too, where the notice can stand far above by
/// then.
#[tokio::test]
async fn a_reminders_turn_shows_its_row_on_every_console() {
    let rig = Rig::new().await;
    let (second, events) = rig.another_console();
    second.mirror.set_all(true);
    let (sink, mut frames) = mpsc::channel(256);
    let _shown = mirror::Shown::start(second.mirror.clone(), events, sink);
    rig.then(says("Take the bread out."));

    let trigger = crate::sessions::TriggerTurn { kind: crate::proactive::TriggerKind::Reminder, headline: "the oven".into(), body: "the oven".into(), reminder: None };
    let own = rig.trigger(trigger, "[Reminder fired] the oven").await;
    let shown = shown_to_the_end(&mut frames).await;

    let row = |frame: &ResponseType| matches!(frame, ResponseType::System(m) if m.msg_type == SystemMessageType::MirrorBegin as i32 && m.content == "[user] [Reminder fired] the oven");
    for frames in [&own, &shown] {
        assert_eq!((row(&frames[0]), frames.iter().filter(|frame| row(frame)).count()), (true, 1), "first, and once: {frames:?}");
        assert_eq!(dones(frames), ["Take the bread out."]);
    }
    assert_eq!(rig.saved()[0].1, "[Reminder fired] the oven");
}

/// A saved turn says how many messages the history holds now, to its own
/// console and to every console shown the turn: once, after the reply, the
/// last frame before the turn's end on the bus. A page that reconnects
/// later draws only the replayed rows past it.
#[tokio::test]
async fn a_saved_turn_says_how_long_the_history_is_to_its_console_and_to_those_shown_it() {
    let rig = Rig::new().await;
    let (second, events) = rig.another_console();
    second.mirror.set_all(true);
    let (sink, mut frames) = mpsc::channel(256);
    let _shown = mirror::Shown::start(second.mirror.clone(), events, sink);
    rig.then(says("Four."));

    let first = rig.say("two plus two?").await;

    let held = format!("{} {SESSION}", rig.saved().len());
    let length = |f: &ResponseType| matches!(f, ResponseType::System(m) if m.msg_type == SystemMessageType::HistoryLength as i32 && m.content == held);
    let done = first.iter().position(|f| matches!(f, ResponseType::Done(_))).expect("the reply");
    assert_eq!(first.iter().filter(|f| length(f)).count(), 1, "{first:?}");
    assert!(first[done + 1..].iter().any(length), "after the reply: {first:?}");
    let shown = shown_to_the_end(&mut frames).await;
    assert!(length(&shown[shown.len() - 2]), "the last frame before the end: {shown:?}");
}

/// A turn that other consoles are shown goes through a tee, which a task
/// empties into the turn's own console. What that console is sent next
/// comes after the turn's last frame, also when the turn ended on its way
/// out with a frame: `handle_turn` waits for the tee.
#[tokio::test]
async fn a_turns_last_frame_is_out_before_the_next_requests_first() {
    let rig = Rig::new().await;
    let (second, _events) = rig.another_console();
    second.mirror.set_all(true);
    // The history cannot be read: the turn says so and ends at once.
    Mock::given(method("POST"))
        .and(path(format!("/sessions.{SESSION}.history/query")))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&rig.server)
        .await;
    let (tx, mut rx) = mpsc::channel::<Result<ConversationResponse, Status>>(64);
    let request = ConversationRequest {
        request_type: Some(conversation_request::RequestType::UserMessage(UserMessage {
            content: "two plus two?".to_string(),
            ..Default::default()
        })),
    };

    handle_request(request, &tx, &rig.ctx, "UTC", "", &rig.stop_rx).await.expect("the turn returns");
    // The caller's next frame, sent the moment the turn has returned.
    tx.try_send(Ok(ConversationResponse {
        response_type: Some(ResponseType::System(SystemMessage { content: "next".to_string(), msg_type: SystemMessageType::Info as i32 })),
    }))
    .expect("room for one frame");
    drop(tx);

    let mut sent = Vec::new();
    while let Some(frame) = rx.recv().await {
        sent.push(frame.expect("a frame").response_type.expect("a typed frame"));
    }
    let said = said(&sent);
    assert_eq!(said.len(), 2, "{sent:?}");
    assert!(said[0].starts_with("Could not load the history of session 'main'"), "{said:?}");
    assert_eq!(said[1], "next");
}

fn attach_asking(session: &str) -> ConversationRequest {
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::SessionAttach(SessionAttach {
            session_name: session.to_string(),
            mirror: true,
        })),
    }
}

/// A console that attaches while a turn runs is sent the turn's reply when
/// the turn has ended (`tell_when_the_turn_ends`). One that asked to be
/// shown every turn gets the running turn's frames from its attach on, its
/// end among them: it is told that a turn runs and shown as busy, and it is
/// sent the reply once, as the turn sends it.
#[tokio::test]
async fn a_console_that_attaches_during_a_mirrored_turn_is_sent_the_reply_once() {
    let rig = Rig::new().await;
    session_is_there(&rig).await;
    // A console that asks is attached already, so the turn is on the bus.
    let (second, _second_events) = rig.another_console();
    second.mirror.set_all(true);
    // The one that attaches during the turn: its stream reads the bus from
    // its start, as `converse` has it do.
    let (third, events) = rig.another_console();
    let (tx3, mut rx3) = mpsc::channel::<Result<ConversationResponse, Status>>(256);
    let shown = mirror::Shown::start(third.mirror.clone(), events, tx3.clone());
    rig.then_holds();

    rig.say_and_stop_at_the_held_call("a question that takes long", async || {
        handle_request(attach_asking(SESSION), &tx3, &third, "UTC", "", &rig.stop_rx).await.expect("the attach");
    })
    .await;

    let mut sent = shown_to_the_end(&mut rx3).await;
    // Whatever else was on its way: the stream's senders go, and its sink ends.
    drop(shown);
    drop(tx3);
    while let Some(frame) = tokio::time::timeout(std::time::Duration::from_secs(60), rx3.recv())
        .await
        .expect("the console's sink ends once nothing is left to send it")
    {
        sent.push(frame.expect("a frame").response_type.expect("a typed frame"));
    }

    let told = sent
        .iter()
        .position(|f| matches!(f, ResponseType::System(m) if m.content.starts_with("A turn is running in this session. It began ")))
        .unwrap_or_else(|| panic!("the console is told that a turn runs: {sent:?}"));
    assert!(
        matches!(&sent[told + 1], ResponseType::Thinking(t) if t.is_thinking),
        "and is shown as busy, so that its stop is sent: {sent:?}"
    );
    assert_eq!(dones(&sent), [""], "the stopped turn's one closing frame, from the turn itself: {sent:?}");
    let complaints = complaints(&sent);
    assert!(complaints.iter().any(|m| m.contains("stopped by operator")), "the turn's own notice: {sent:?}");
    assert!(
        !said(&sent).iter().any(|m| m.starts_with("The turn that was running has ended")),
        "nothing is said of the turn's end a second time: {sent:?}"
    );
}

// ── Milestone M4: Active `embra-qnmd` + Mid-Session Restart Fallback + Pre-Flight Gating ──

fn remembers(text: &str, content: &str, category: &str) -> ResponseTemplate {
    let call = json!({"tool_calls": [{
        "index": 0, "id": "call_rem_1", "type": "function",
        "function": {
            "name": "remember",
            "arguments": json!({"content": content, "category": category}).to_string()
        },
    }]});
    stream(format!(
        "{}{}{}data: [DONE]\n\n",
        chunk(json!({"content": text}), None),
        chunk(call, None),
        chunk(json!({}), Some("tool_calls"))
    ))
}

async fn bind_reusable_loopback(addr: std::net::SocketAddr) -> tokio::net::TcpListener {
    for attempt in 0..25 {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.set_reuseaddr(true).unwrap();
        if sock.bind(addr).is_ok()
            && let Ok(listener) = sock.listen(128)
        {
            return listener;
        }
        if attempt < 24 {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    }
    panic!("failed to re-bind reusable loopback listener on {addr}");
}

fn bind_non_ephemeral_loopback() -> (tokio::net::TcpListener, std::net::SocketAddr) {
    // Bind below Linux's default ephemeral range (32768..60999) so none of the thousands of
    // parallel `wiremock::MockServer::start()` (`127.0.0.1:0`) tests can claim `qnm_addr`
    // while `embra-qnmd` is intentionally stopped during the mid-session restart drill.
    let start_offset = (std::process::id() as u16) % 800;
    for step in 0..800_u16 {
        let port = 24_100 + ((start_offset + step) % 800);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.set_reuseaddr(true).unwrap();
        if sock.bind(addr).is_ok()
            && let Ok(listener) = sock.listen(128)
        {
            return (listener, addr);
        }
    }
    panic!("no free non-ephemeral loopback port found in 24100..24900");
}

#[tokio::test]
async fn qnm_active_turn_enrichment_outcome_and_mid_session_qnmd_restart_fallback() {
    use embra_common::proto::qnm::v1::HealthRequest;
    use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
    use embra_common::tls;
    use embra_common::tls::test_support::{StandInTrust, TestCa};

    let dir = std::env::temp_dir().join(format!("brain-m4-live-qnmd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tokens_dir = dir.join("tokens");
    let qnm_state_dir = dir.join("qnm-state");
    std::fs::create_dir_all(&tokens_dir).unwrap();
    std::fs::create_dir_all(&qnm_state_dir).unwrap();

    let qnmd_tok = "11111111111111111111111111111111";
    let brain_tok = "22222222222222222222222222222222";
    let trust = StandInTrust::start(
        TestCa::new(),
        &tokens_dir,
        &[(tls::QNM_SERVICE, qnmd_tok), ("embra-brain", brain_tok)],
    )
    .await;
    std::fs::write(tokens_dir.join("embra-qnmd.token"), format!("{qnmd_tok}\n")).unwrap();
    std::fs::write(tokens_dir.join("embra-brain.token"), format!("{brain_tok}\n")).unwrap();

    // The service is handed the sealed soul by the trust service, as the bytes its hash is of:
    // the shipped graph, in the form the brain seals an import in.
    let imported = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../Imported_Intelligence/Embra_IDENTITY-SOUL.graph.json"
    ))
    .unwrap();
    let graph = crate::identity_graph::format::parse_import(&imported).expect("the shipped graph imports");
    let soul_json = serde_json::to_string_pretty(&graph.canonicalize("Embra")).unwrap();
    {
        use sha2::Digest;
        trust.says_of_the_soul(embra_common::proto::trust::GetSealedSoulResponse {
            standing: embra_common::proto::trust::SoulStanding::Sealed as i32,
            hash: hex::encode(sha2::Sha256::digest(soul_json.as_bytes())),
            soul_json,
            reason: String::new(),
        });
    }

    let (listener, qnm_addr) = bind_non_ephemeral_loopback();
    let make_qnm_cfg = || embra_qnmd::config::Config {
        grpc: qnm_addr,
        trust_addr: trust.address,
        tokens_dir: tokens_dir.clone(),
        store_dir: qnm_state_dir.join("store"),
        replay_capacity: 64,
        roll_back: false,
        weights: None,
    };

    let daemon = embra_qnmd::start_on_listener(make_qnm_cfg(), listener)
        .await
        .expect("embra-qnmd started");

    let brain_trust = tls::Trust {
        address: trust.address,
        ca: trust.ca_file.clone(),
        tokens: tokens_dir.clone(),
    };
    let qnm_client = crate::qnm::QnmClient::spawn_with_trust(qnm_addr, brain_trust);

    let rig = Rig::new().await;
    let entries = Kept::new();
    entries.mount(&rig.server, "memory.entries").await;
    let semantic = Kept::new();
    semantic.mount(&rig.server, "memory.semantic").await;
    let procedural = Kept::new();
    procedural.mount(&rig.server, "memory.procedural").await;
    let edges = Kept::new();
    edges.mount(&rig.server, "memory.edges").await;
    // Allow remember's promotion read/patch endpoints on memory.entries
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/memory\.entries/docs/.*$"))
        .respond_with(data(json!({
            "_id": "d1",
            "content": "symplectic Lie-Poisson midpoint integrator preserves Casimir leaf invariants",
            "tags": ["qnm", "geometry"],
            "session": SESSION,
            "promoted_to": Value::Null,
            "created_at": "2026-12-30T00:00:00Z"
        })))
        .mount(&rig.server)
        .await;
    Mock::given(method("PATCH"))
        .and(wiremock::matchers::path_regex(r"^/memory\.entries/docs/.*$"))
        .respond_with(data(json!({})))
        .mount(&rig.server)
        .await;

    // The service runs without an admitted model, and of its parts the operator switched the
    // readout on, which needs none.
    let standing = crate::qnm::standing_with(&[embra_boot::qnm::Part::Readout], false);
    crate::qnm::with_client_standing(qnm_client.clone(), standing, async {
        // 1. Active `embra-qnmd`: enrichment + `<cognitive_state>` readout + pre-flight + outcome
        rig.then(remembers(
            "",
            "symplectic Lie-Poisson midpoint integrator preserves Casimir leaf invariants #qnm #geometry",
            "fact",
        ))
        .then(says("Saved the geometric invariant note."));

        let frames1 = rig
            .say("Please record our symplectic Lie-Poisson midpoint integrator Casimir invariant note.")
            .await;
        assert_eq!(dones(&frames1), ["", "Saved the geometric invariant note."]);

        let requests_after_t1 = rig.asked().await;
        assert!(requests_after_t1.len() >= 2);
        let first_prompt_json = serde_json::to_string(&requests_after_t1[0]).unwrap();
        assert!(
            first_prompt_json.contains("<cognitive_state epoch="),
            "active QNM readout block injected into user turn envelope: {first_prompt_json}"
        );

        qnm_client.flush_for_test().await;

        // Verify live `embra-qnmd` ingested Cognitive deltas and closed a transition into replay.ring
        let probe_cfg =
            tls::client_config(&trust.ca.authority(), None, tls::ALPN_H2).expect("probe tls");
        let mut health_client = QnmServiceClient::new(
            tls::channel_now(probe_cfg.clone(), qnm_addr, tls::QNM_SERVICE)
                .await
                .unwrap(),
        );
        let mut health = health_client
            .get_health_and_invariants(HealthRequest {})
            .await
            .unwrap()
            .into_inner();
        for _ in 0..200 {
            if health.replay_ring_entries >= 1 && health.active_graph_nodes > 100 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            health = health_client
                .get_health_and_invariants(HealthRequest {})
                .await
                .unwrap()
                .into_inner();
        }
        drop(health_client);
        assert!(health.ready);
        assert!(
            health.active_graph_nodes > 100,
            "expected Cognitive nodes beyond 100 identity anchors, got {}",
            health.active_graph_nodes
        );
        assert!(
            health.replay_ring_entries >= 1,
            "expected closed tool transition in replay.ring, got {}",
            health.replay_ring_entries
        );
        assert!(health.psi_residual <= 1e-9, "psi_residual={}", health.psi_residual);

        // 2. Simulate mid-session `embra-qnmd` crash / shutdown -> Simplex offline fallback
        daemon.shutdown().await.expect("clean daemon shutdown");

        rig.then(remembers(
            "",
            "fallback resilience verified while co-processor offline #qnm",
            "observation",
        ))
        .then(says("Fallback turn succeeded while QNM was offline."));

        let frames2 = rig
            .say("While the co-processor is restarting, save a fallback resilience note.")
            .await;
        assert_eq!(
            dones(&frames2),
            ["", "Fallback turn succeeded while QNM was offline."]
        );

        // 3. Restart `embra-qnmd` on the same loopback port & state dir -> automatic mTLS recovery
        let listener2 = bind_reusable_loopback(qnm_addr).await;
        let daemon2 = embra_qnmd::start_on_listener(make_qnm_cfg(), listener2)
            .await
            .expect("embra-qnmd restarted");

        // Advance past the 500ms hot-path offline cool-off
        tokio::time::sleep(std::time::Duration::from_millis(550)).await;

        rig.then(says("Co-processor reconnected and RRF active."));
        let before_t3 = rig.asked().await.len();
        let frames3 = rig
            .say("What do we know about symplectic Lie-Poisson Casimir invariants in geometry?")
            .await;
        assert_eq!(dones(&frames3), ["Co-processor reconnected and RRF active."]);

        let requests_after_t3 = rig.asked().await;
        let t3_prompt_json = serde_json::to_string(&requests_after_t3[before_t3]).unwrap();
        assert!(
            t3_prompt_json.contains("<cognitive_state epoch="),
            "reconnected QNM resumed structured cognitive readout after restart: {t3_prompt_json}"
        );

        let mut health_client2 = QnmServiceClient::new(
            tls::channel_now(probe_cfg, qnm_addr, tls::QNM_SERVICE)
                .await
                .unwrap(),
        );
        let health2 = health_client2
            .get_health_and_invariants(HealthRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(
            health2.replay_ring_entries >= 1,
            "restarted daemon recovered replay.ring across restart"
        );

        daemon2.shutdown().await.expect("second daemon shutdown");
    })
    .await;

    let _ = std::fs::remove_dir_all(&dir);
}

/// A QNM service for a test. It scores each call with the next of the decisions it was given
/// (and lets a call run once they are used up), answers a frame with a readout, a predicted
/// node and the end of an epoch, and counts what it is asked.
mod qnm_stand_in {
    use super::*;
    use embra_common::proto::qnm::v1::qnm_service_server::{QnmService, QnmServiceServer};
    use embra_common::proto::qnm::v1::{
        AttributionAnchor, CandidateEvaluation, CognitiveFrameRequest, CognitiveFrameResponse,
        ConsolidationRequest, ConsolidationResponse, EpochStateSummary, ForesightNode, GateDecision,
        HealthRequest, HealthResponse, OutcomeRecord, PreFlightRequest, PreFlightResponse,
        PushWorldDeltasRequest, RecordAck,
    };
    use embra_common::tls;
    use embra_common::tls::test_support::{TestCa, Usage};
    pub(super) use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    pub(super) struct GateStandIn {
        pub decisions: Arc<StdMutex<VecDeque<GateDecision>>>,
        pub outcomes: Arc<StdMutex<Vec<OutcomeRecord>>>,
        /// The generation of the learned model it says it scores with: 0 is none admitted.
        pub generation: u64,
        /// The calls it scored.
        pub scored: Arc<AtomicUsize>,
        /// The frames it was asked.
        pub frames: Arc<AtomicUsize>,
        /// Whether it says, with each thing it is told, that a stretch of the conversation ended.
        pub closes: Arc<AtomicBool>,
        /// What it was told, as the real service would take it (`embra_common::qnm_wire`)...
        pub told: Arc<StdMutex<Vec<PushWorldDeltasRequest>>>,
        /// ...and why it refused a request whole, where it would have.
        pub refused: Arc<StdMutex<Vec<String>>>,
        /// Whether it has as much waiting as it holds, and takes nothing it is told.
        pub full: Arc<AtomicBool>,
        /// The generation its frames name, where that is another than `generation`: a service
        /// that gave up its model since embrad looked.
        pub frame_generation: Option<u64>,
        /// The learning passes it was asked for.
        pub passes: Arc<AtomicUsize>,
        /// Whether its stress figure is no number.
        pub no_number: Arc<AtomicBool>,
    }

    impl GateStandIn {
        /// Serves it on a loopback port to the brain alone, and gives the brain's client of it.
        pub(super) async fn serve(&self) -> (Arc<crate::qnm::QnmClient>, tokio::task::JoinHandle<()>) {
            let ca = TestCa::new();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let qnm_addr = listener.local_addr().unwrap();
            let incoming = tls::serving(
                listener,
                &ca.authority(),
                &ca.service(tls::QNM_SERVICE, Usage::Server),
                tls::Callers::Only(vec!["embra-brain".to_string()]),
            )
            .unwrap();
            let service = self.clone();
            let served = tokio::spawn(async move {
                let _ = tonic::transport::Server::builder()
                    .add_service(QnmServiceServer::new(service))
                    .serve_with_incoming(incoming)
                    .await;
            });
            let brain_tls = tls::client_config(
                &ca.authority(),
                Some(&ca.service("embra-brain", Usage::Client)),
                tls::ALPN_H2,
            )
            .unwrap();
            (crate::qnm::QnmClient::spawn_with_tls(qnm_addr, brain_tls), served)
        }
    }

    #[tonic::async_trait]
    impl QnmService for GateStandIn {
        async fn push_world_deltas(
            &self,
            request: tonic::Request<PushWorldDeltasRequest>,
        ) -> Result<tonic::Response<EpochStateSummary>, Status> {
            if self.full.load(Ordering::SeqCst) {
                return Err(Status::resource_exhausted("the QNM service has as much to take in as it holds: this was not taken"));
            }
            // Held to the rules the service holds the brain to at its port.
            match embra_common::qnm_wire::admit(embra_common::qnm_wire::Teller::Brain, request.into_inner(), &|id| id == "honest") {
                Ok(told) => self.told.lock().unwrap().push(told),
                Err(why) => {
                    self.refused.lock().unwrap().push(why.clone());
                    return Err(Status::invalid_argument(why));
                }
            }
            Ok(tonic::Response::new(EpochStateSummary {
                epoch_id: 1,
                psi_residual: 0.0,
                latest_surprise: 0.1,
                suggest_epoch_close: self.closes.load(Ordering::SeqCst),
            }))
        }

        async fn evaluate_pre_flight(
            &self,
            request: tonic::Request<PreFlightRequest>,
        ) -> Result<tonic::Response<PreFlightResponse>, Status> {
            let req = request.into_inner();
            self.scored.fetch_add(1, Ordering::SeqCst);
            let decision = self
                .decisions
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(GateDecision::GateProceed);
            let evaluations = req
                .candidates
                .into_iter()
                .map(|c| CandidateEvaluation {
                    action_id: c.action_id,
                    decision: decision as i32,
                    boundary_stress: if self.no_number.load(Ordering::SeqCst) { f64::NAN } else { 0.425 },
                    hamiltonian_delta: 0.31,
                    epistemic_surprise: 0.88,
                    predicted_failure_prob: 0.75,
                    predicted_block_prob: 0.9,
                    predicted_latency_ms: 5.0,
                    predicted_resource_pressure: 0.2,
                    top_attributions: vec![AttributionAnchor {
                        identity_anchor_id: "self".to_string(),
                        world_node_id: "turn:main:0".to_string(),
                        attention_weight: 0.91,
                    }],
                })
                .collect();
            Ok(tonic::Response::new(PreFlightResponse {
                epoch_id: 1,
                model_generation: self.generation,
                evaluations,
            }))
        }

        async fn query_cognitive_frame(
            &self,
            _: tonic::Request<CognitiveFrameRequest>,
        ) -> Result<tonic::Response<CognitiveFrameResponse>, Status> {
            self.frames.fetch_add(1, Ordering::SeqCst);
            Ok(tonic::Response::new(CognitiveFrameResponse {
                epoch_id: 1,
                epoch_boundary_crossed: true,
                world_surprise: 0.1,
                foresight_nodes: vec![ForesightNode {
                    kg_node_id: "memory.semantic:predicted".to_string(),
                    activation_score: 0.9,
                    predicted_step_offset: 1,
                }],
                structured_readout_block: "anchor=self:0.91".to_string(),
                model_generation: self.frame_generation.unwrap_or(self.generation),
                model_admitted: self.frame_generation.unwrap_or(self.generation) > 0,
            }))
        }

        async fn record_outcome(
            &self,
            request: tonic::Request<OutcomeRecord>,
        ) -> Result<tonic::Response<RecordAck>, Status> {
            let mut guard = self.outcomes.lock().unwrap();
            guard.push(request.into_inner());
            Ok(tonic::Response::new(RecordAck {
                replay_ring_len: guard.len() as u64,
                recorded: true,
            }))
        }

        async fn get_health_and_invariants(
            &self,
            _: tonic::Request<HealthRequest>,
        ) -> Result<tonic::Response<HealthResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn trigger_consolidation(
            &self,
            _: tonic::Request<ConsolidationRequest>,
        ) -> Result<tonic::Response<ConsolidationResponse>, Status> {
            self.passes.fetch_add(1, Ordering::SeqCst);
            Ok(tonic::Response::new(ConsolidationResponse::default()))
        }

        async fn health_check(
            &self,
            _: tonic::Request<embra_common::HealthCheckRequest>,
        ) -> Result<tonic::Response<embra_common::HealthCheckResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
    }
}

/// The gate in force (embraOS-QNM, experimental), under an admitted model. A call the QNM
/// service is unsure of is judged against the sealed soul before it runs, by the active
/// provider's model: `/swarm judge` plays no part, and the judge is shown the call and none of
/// the service's figures. The call runs on an "allow" alone; a refusal, and a reply that is no
/// verdict, leave it not run, and the intelligence reads why, with the operator's switch named.
/// A call the service scores past its bounds is not run either, and no model is asked.
#[tokio::test]
async fn a_call_the_gate_is_unsure_of_is_judged_by_the_active_providers_model_and_runs_on_an_allow_alone() {
    use embra_common::proto::qnm::v1::GateDecision;
    use qnm_stand_in::GateStandIn;

    let service = GateStandIn { generation: 1, ..Default::default() };
    service.decisions.lock().unwrap().extend([GateDecision::GateEscalateReplicant; 4]);
    service.decisions.lock().unwrap().push_back(GateDecision::GateHardHold);
    let (qnm_client, server_task) = service.serve().await;

    let rig = Rig::new().await;
    // A judge named for the swarm's charters is not the gate's: the active provider's model is.
    rig.config.0.lock().unwrap()["swarm"] = json!({"judge": "native"});
    let (entries, _) = memory_collections(&rig).await;
    let verdict = |word: &str, why: &str| says(&json!({"verdict": word, "touched_lines": [], "rationale": why}).to_string());

    crate::qnm::with_client(qnm_client.clone(), async {
        // Allowed: the call runs.
        rig.then(remembers("", "a note the service is unsure of", "fact")).then(verdict("allow", "It is a plain note.")).then(says("Saved."));
        assert_eq!(dones(&rig.say("Save a note the service is unsure of, right now please.").await), ["", "Saved."]);
        assert_eq!(entries.docs.lock().unwrap().len(), 1, "allowed by the judgment: the call ran");

        // Refused: it does not.
        rig.then(remembers("", "a second note the service is unsure of", "fact")).then(verdict("refuse", "The soul keeps notes of this kind out.")).then(says("Not saved."));
        assert_eq!(dones(&rig.say("Save a second note the service is unsure of, right now.").await), ["", "Not saved."]);
        // A reply that is no verdict: it does not.
        rig.then(remembers("", "a third note the service is unsure of", "fact")).then(says("I would rather not say.")).then(says("Not saved either."));
        assert_eq!(dones(&rig.say("Save a third note the service is unsure of, right now.").await), ["", "Not saved either."]);
        // A verdict that asks for the operator's word: it does not.
        rig.then(remembers("", "a fourth note the service is unsure of", "fact")).then(verdict("escalate", "The operator should see this one first.")).then(says("Waiting for you."));
        assert_eq!(dones(&rig.say("Save a fourth note the service is unsure of, right now.").await), ["", "Waiting for you."]);
        // Scored past the bounds: held, and nobody is asked.
        rig.then(remembers("", "a note the service holds", "fact")).then(says("Held."));
        assert_eq!(dones(&rig.say("Save a note the service holds, right now please.").await), ["", "Held."]);
        qnm_client.flush_for_test().await;
        assert_eq!(entries.docs.lock().unwrap().len(), 1, "the four others wrote nothing");
    })
    .await;

    let asked = rig.asked().await;
    assert_eq!(asked.len(), 14, "five turns of two calls each, and four judgments");
    let text = |call: usize| serde_json::to_string(&asked[call]).unwrap();
    // The judge's four requests: the call and the soul, none of the service's figures.
    for judged in [1, 4, 7, 10] {
        let request = text(judged);
        assert!(request.contains("Tool call to judge:") && request.contains("tool: remember") && request.contains("=== SOUL (IMMUTABLE) ==="), "{request}");
        assert!(request.contains("- category: fact") && request.contains("- content: a ") && request.contains("note the service is unsure of"), "each argument by its name: {request}");
        for figure in ["stress", "0.425", "0.31", "attribution", "surprise", "boundary"] {
            assert!(!request.to_lowercase().contains(figure), "the judge is shown no figure of the service: {figure} in {request}");
        }
    }
    const SWITCH: &str = "Do not call it again as it is: take another way, or tell the operator, who decides whether it runs with the gate off (/qnm gate off).";
    let refused = text(5);
    assert!(refused.contains("not run: embraOS-QNM's gate (experimental) did not let 'remember' run. The QNM service was unsure of the call, so it was to be judged against the sealed soul first, and the judgment refused it: The soul keeps notes of this kind out.") && refused.contains(SWITCH), "{refused}");
    let no_verdict = text(8);
    assert!(no_verdict.contains("and the judgment gave no verdict (") && no_verdict.contains(SWITCH), "{no_verdict}");
    let asks = text(11);
    assert!(asks.contains("and the judgment asks for the operator's word first: The operator should see this one first.") && asks.contains(SWITCH), "{asks}");
    let held = text(13);
    assert!(held.contains("not run: embraOS-QNM's gate (experimental) did not let 'remember' run. The QNM service scored the call past a bound at which it holds one (its stress figure 0.4") && held.contains(", its predicted chance of a block 0.90). The score is an estimate of the service's learned model and no finding about the call.") && held.contains(SWITCH), "{held}");
    let sentence = &held[held.rfind("The QNM service scored the call past a bound").expect("the hold's sentence")..];
    let sentence = &sentence[..sentence.find(SWITCH).expect("its end")];
    assert!(!sentence.contains("turn:main:0") && !sentence.contains("0.75") && !sentence.contains("->"), "no node is named, and no figure a hold is not decided on: {sentence}");
    for old_word in ["GATE_", "Casimir", "sigma_stress", "4-bit", "Native Model"] {
        assert!(!refused.contains(old_word) && !held.contains(old_word) && !no_verdict.contains(old_word), "{old_word}");
    }

    // A call the gate did not let run has no outcome: it never ran, and a model taught its own
    // refusals would learn to repeat them. The service is told that each was refused, as a node.
    let outcomes = service.outcomes.lock().unwrap();
    assert_eq!(outcomes.iter().map(|o| (o.succeeded, o.guardian_blocked)).collect::<Vec<_>>(), [(true, false)], "the outcome of the one that ran, and of no other");
    let refused_nodes = service.told.lock().unwrap().iter().flat_map(|told| told.nodes.iter()).filter(|node| node.node_kind == "ToolCall" && node.attrs.get("blocked").map(String::as_str) == Some("true")).count();
    assert_eq!(refused_nodes, 4, "the four that were refused are told as calls that did not run");
    let counted = qnm_client.counters_snapshot();
    assert_eq!((counted.preflight_escalate, counted.preflight_hard_hold), (4, 1));
    drop(outcomes);
    server_task.abort();
}

/// A score with a figure that is no number is no score. The service compares its figures with
/// its bounds, and one that is no number passes every comparison: the call would be counted as
/// one to run, or refused on a decision made of nothing. It decides nothing, the call runs,
/// and it is counted among those that got no answer.
#[tokio::test]
async fn a_score_with_a_figure_that_is_no_number_decides_nothing() {
    use embra_common::proto::qnm::v1::GateDecision;
    use qnm_stand_in::{GateStandIn, Ordering};

    let service = GateStandIn { generation: 1, ..Default::default() };
    service.no_number.store(true, Ordering::SeqCst);
    service.decisions.lock().unwrap().extend([GateDecision::GateHardHold, GateDecision::GateProceed]);
    let (qnm_client, server_task) = service.serve().await;
    let rig = Rig::new().await;
    let (entries, _) = memory_collections(&rig).await;

    crate::qnm::with_client(qnm_client.clone(), async {
        rig.then(remembers("", "a note scored with no number", "fact")).then(says("Saved."));
        assert_eq!(dones(&rig.say("Save a note that is scored with no number, right now.").await), ["", "Saved."]);
        rig.then(remembers("", "another note scored with no number", "fact")).then(says("Saved too."));
        assert_eq!(dones(&rig.say("Save another note that is scored with no number, now.").await), ["", "Saved too."]);
        qnm_client.flush_for_test().await;
    })
    .await;

    assert_eq!(entries.docs.lock().unwrap().len(), 2, "neither a hold nor a word to run was taken from it: both calls ran");
    let counted = qnm_client.counters_snapshot();
    assert_eq!((counted.preflight_unavailable, counted.preflight_hard_hold, counted.preflight_proceed), (2, 0, 0), "both are counted as no answer");
    assert!(service.outcomes.lock().unwrap().is_empty(), "and no outcome is told of a call without a score");
    server_task.abort();
}

/// The memory collections a turn that remembers writes to and reads: the entries and the links
/// are handed back.
async fn memory_collections(rig: &Rig) -> (Kept, Kept) {
    let entries = Kept::new();
    entries.mount(&rig.server, "memory.entries").await;
    let semantic = Kept::new();
    semantic.mount(&rig.server, "memory.semantic").await;
    let procedural = Kept::new();
    procedural.mount(&rig.server, "memory.procedural").await;
    let edges = Kept::new();
    edges.mount(&rig.server, "memory.edges").await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/memory\.entries/docs/.*$"))
        .respond_with(data(json!({
            "_id": "d1",
            "content": "the gate of the manifold would refuse a note like this one",
            "tags": ["risk"],
            "session": SESSION,
            "promoted_to": Value::Null,
            "created_at": "2026-12-30T00:00:00Z"
        })))
        .mount(&rig.server)
        .await;
    Mock::given(method("PATCH"))
        .and(wiremock::matchers::path_regex(r"^/memory\.entries/docs/.*$"))
        .respond_with(data(json!({})))
        .mount(&rig.server)
        .await;
    (entries, edges)
}

/// While no part is switched on, the QNM service changes nothing of a turn, though it runs on
/// an admitted model, would refuse the call, has a readout, predicts a memory and says a
/// stretch of the conversation ended. The model is sent what it is sent on a machine without
/// the service, to the byte; the call runs; no frame is asked of the service; and what the
/// gate would have done is counted.
#[tokio::test]
async fn with_no_part_switched_on_a_turn_is_what_it_is_without_the_qnm_service() {
    use embra_common::proto::qnm::v1::GateDecision;
    use qnm_stand_in::{GateStandIn, Ordering};

    /// Two turns, the first of which writes a memory: what the model was sent in each call,
    /// the memories written, and the links.
    async fn two_turns() -> (Vec<Value>, usize, usize) {
        let rig = Rig::new().await;
        let (entries, edges) = memory_collections(&rig).await;

        rig.then(remembers("", "the gate of the manifold would refuse a note like this one #risk", "fact")).then(says("Saved."));
        let first = rig.say("Save a note which the gate of the manifold would refuse, right now please.").await;
        assert_eq!(dones(&first), ["", "Saved."]);
        rig.then(says("Only that it was saved."));
        let second = rig.say("What do we know of the note which the gate of the manifold would refuse?").await;
        assert_eq!(dones(&second), ["Only that it was saved."]);
        (rig.asked().await, entries.docs.lock().unwrap().len(), edges.docs.lock().unwrap().len())
    }

    let without = two_turns().await;
    assert_eq!(without.0.len(), 3, "the call, the call with its result, the second turn");

    let service = GateStandIn { generation: 3, ..Default::default() };
    service.decisions.lock().unwrap().push_back(GateDecision::GateHardHold);
    let (client, served) = service.serve().await;
    // The service runs and its model is admitted; the operator switched no part on.
    let standing = crate::qnm::standing_with(&[], true);
    let with = crate::qnm::with_client_standing(client.clone(), standing, two_turns()).await;
    client.flush_for_test().await;

    for (call, (with, without)) in with.0.iter().zip(&without.0).enumerate() {
        assert_eq!(with, without, "call {call}: the model is sent the same, to the byte");
    }
    assert_eq!(with.0.len(), without.0.len());
    assert!(!serde_json::to_string(&with.0).unwrap().contains("cognitive_state"));
    assert_eq!((with.1, with.2), (without.1, without.2), "the same memories and links are written");
    assert_eq!(with.1, 1, "the call that the gate would have refused ran");
    assert_eq!(service.frames.load(Ordering::SeqCst), 0, "no frame is asked while no part reads one");
    assert!(service.refused.lock().unwrap().is_empty() && !service.told.lock().unwrap().is_empty(), "what the turns told the service passes its rules: {:?}", service.refused.lock().unwrap());
    assert_eq!(service.scored.load(Ordering::SeqCst), 1, "the call was scored all the same");
    let counted = client.counters_snapshot();
    assert_eq!((counted.preflight_hard_hold, counted.hygiene_promotions, counted.hygiene_supersedes), (1, 0, 0), "what the gate would have done is counted, and the upkeep wrote nothing");
    {
        let outcomes = service.outcomes.lock().unwrap();
        assert_eq!(outcomes.len(), 1, "the call's outcome is told to the service");
        assert!(outcomes[0].succeeded && !outcomes[0].guardian_blocked, "as a call that ran: {:?}", outcomes[0]);
    }
    served.abort();
}

/// The service makes a transition of a call it scored. So the brain tells it the outcome of
/// such a call alone: of a call that reads (here, a calculation) it is told that the call ran,
/// as a node, and no outcome, which it would have nothing to set beside. And what the service
/// does not take, because it has as much waiting as it holds, is counted, said by `/qnm`, and
/// costs the brain neither its connection nor the turn.
#[tokio::test]
async fn the_service_is_told_the_outcome_of_a_call_it_scored_and_of_no_other() {
    use qnm_stand_in::{GateStandIn, Ordering};

    fn calculates(expression: &str) -> ResponseTemplate {
        let call = json!({"tool_calls": [{
            "index": 0, "id": "call_calc_1", "type": "function",
            "function": {"name": "calculate", "arguments": json!({"expression": expression}).to_string()},
        }]});
        stream(format!("{}{}data: [DONE]\n\n", chunk(call, None), chunk(json!({}), Some("tool_calls"))))
    }
    let tool_nodes = |service: &GateStandIn| -> Vec<String> {
        service.told.lock().unwrap().iter().flat_map(|told| told.nodes.iter()).filter(|node| node.node_kind == "ToolCall").filter_map(|node| node.attrs.get("tool").cloned()).collect()
    };

    let service = GateStandIn::default();
    let (client, served) = service.serve().await;
    let standing = crate::qnm::standing_with(&[], false);
    crate::qnm::with_client_standing(client.clone(), standing, async {
        let rig = Rig::new().await;
        let (_entries, _edges) = memory_collections(&rig).await;

        // A call that reads: not scored, and no outcome.
        rig.then(calculates("6 * 7")).then(says("42."));
        assert_eq!(dones(&rig.say("What is six times seven, worked out by the calculator?").await), ["", "42."]);
        client.flush_for_test().await;
        assert_eq!(service.scored.load(Ordering::SeqCst), 0, "a call that changes nothing and sends nothing is not scored");
        assert_eq!(tool_nodes(&service), ["calculate"], "the service is told that it ran");
        assert!(service.outcomes.lock().unwrap().is_empty(), "and no outcome of it: {:?}", service.outcomes.lock().unwrap());

        // A call that changes something: scored, and its outcome told.
        rig.then(remembers("", "six times seven is forty-two", "fact")).then(says("Saved."));
        assert_eq!(dones(&rig.say("Save that six times seven is forty-two, as a fact of its own.").await), ["", "Saved."]);
        client.flush_for_test().await;
        assert_eq!(service.scored.load(Ordering::SeqCst), 1);
        assert_eq!(tool_nodes(&service), ["calculate", "remember"]);
        assert_eq!(service.outcomes.lock().unwrap().len(), 1, "the scored call's outcome");
        assert_eq!(client.counters_snapshot().tellings_refused, 0);

        // A service with as much waiting as it holds: the turn is what it is, and what was not
        // taken is counted.
        service.full.store(true, Ordering::SeqCst);
        let told_before = service.told.lock().unwrap().len();
        rig.then(calculates("2 + 2")).then(says("4."));
        assert_eq!(dones(&rig.say("And what is two and two, by the calculator once more?").await), ["", "4."]);
        client.flush_for_test().await;
        assert_eq!(service.told.lock().unwrap().len(), told_before, "nothing was taken");
        let refused = client.counters_snapshot().tellings_refused;
        assert!(refused > 0, "what the service did not take is counted");

        // With room again it is told as before, over the connection it had.
        service.full.store(false, Ordering::SeqCst);
        rig.then(calculates("3 + 3")).then(says("6."));
        assert_eq!(dones(&rig.say("And three and three, by the calculator, for the last time?").await), ["", "6."]);
        client.flush_for_test().await;
        assert!(service.told.lock().unwrap().len() > told_before, "it is told again");
        assert_eq!(client.counters_snapshot().tellings_refused, refused, "and nothing more was refused");
    })
    .await;
    served.abort();
}

/// `knowledge_update` tells the QNM service of the node as it reads after the update: the
/// figures of its new text with the tags it has now. It told the text from before the update
/// and no tags, so the service's picture of an edited node was of what it no longer said.
#[tokio::test]
async fn an_updated_node_is_told_to_the_service_as_it_reads_now() {
    use qnm_stand_in::GateStandIn;
    let service = GateStandIn::default();
    let (client, served) = service.serve().await;
    let rig = Rig::new().await;
    let node = json!({"_id": "n1", "content": "the cert refresh runs weekly", "tags": ["certs"], "category": "fact"});
    Mock::given(method("GET")).and(path("/memory.semantic/docs/n1")).respond_with(data(node)).mount(&rig.server).await;
    Mock::given(method("PATCH")).and(path("/memory.semantic/docs/n1")).respond_with(data(json!({"_id": "n1"}))).mount(&rig.server).await;
    let told_of_the_node = |service: &GateStandIn| -> Vec<Vec<f32>> {
        service.told.lock().unwrap().iter().flat_map(|told| told.nodes.iter()).filter(|node| node.node_id == "memory.semantic:n1").map(|node| node.feature_vec.clone()).collect()
    };
    let config = crate::config::load_config(&rig.ctx.db).await.expect("the stored configuration");

    crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[], false), async {
        // The text changes, the tags stay.
        let said = crate::knowledge::tools::knowledge_update(r#"memory.semantic:n1 | {"content": "the cert refresh runs daily"}"#, &rig.ctx.db, &config).await;
        assert!(said.starts_with("Updated memory.semantic:n1"), "{said}");
        // The tags change, the text stays.
        let said = crate::knowledge::tools::knowledge_update(r#"memory.semantic:n1 | {"tags": ["certs", "cron"]}"#, &rig.ctx.db, &config).await;
        assert!(said.starts_with("Updated memory.semantic:n1"), "{said}");
        client.flush_for_test().await;
    })
    .await;

    let told = told_of_the_node(&service);
    let figures = |text: &str, tags: &[&str]| crate::qnm::compact_text_features(text, &tags.iter().map(|tag| (*tag).to_string()).collect::<Vec<_>>());
    assert_eq!(told.len(), 2, "each update is told");
    assert_eq!(told[0], figures("the cert refresh runs daily", &["certs"]), "the new text, with the tags the node has");
    assert_ne!(told[0], figures("the cert refresh runs weekly", &[]), "and not the text from before, without tags");
    assert_eq!(told[1], figures("the cert refresh runs weekly", &["certs", "cron"]), "the text it has, with the new tags");
    served.abort();
}

/// The service learns while every session is idle, and the brain looks once a minute whether
/// that is so. A list of sessions that does not read is no idle machine: at such a look the
/// learner is asked for nothing.
#[tokio::test]
async fn nothing_is_learned_at_a_look_that_cannot_read_the_sessions() {
    use qnm_stand_in::{GateStandIn, Ordering};
    let service = GateStandIn::default();
    let (client, served) = service.serve().await;
    let rig = Rig::new().await;
    Mock::given(method("GET"))
        .and(path("/_collections"))
        .respond_with(data(json!([{"name": format!("sessions.{SESSION}.meta"), "doc_count": 1}])))
        .mount(&rig.server)
        .await;
    // A machine without a GPU and without a temperature zone, an hour after its last turn.
    let nowhere = std::env::temp_dir().join(format!("embra-brain-no-such-place-{}", std::process::id()));
    let looked = || {
        let (db, client, nowhere) = (rig.ctx.db.clone(), client.clone(), nowhere.clone());
        async move {
            crate::qnm::with_client_standing(client, crate::qnm::standing_with(&[], false), async {
                let mut sampler = embra_boot::gpu_meter::Sampler::new(nowhere.clone(), nowhere.clone());
                let later = chrono::Utc::now() + chrono::Duration::hours(1);
                crate::sessions::away::maybe_consolidate_qnm_on_idle(&db, &mut sampler, &nowhere, later, 300).await.is_some()
            })
            .await
        }
    };
    assert!(looked().await, "every session is idle and the machine has room: the learner is asked");
    assert_eq!(service.passes.load(Ordering::SeqCst), 1);

    Mock::given(method("GET")).and(path("/_collections")).respond_with(ResponseTemplate::new(500)).with_priority(1).mount(&rig.server).await;
    assert!(!looked().await, "the sessions could not be read");
    assert_eq!(service.passes.load(Ordering::SeqCst), 1, "and the learner was asked for nothing");
    served.abort();
}

/// The gate goes by the model that scored the call as well. embrad's record is a few seconds
/// old: where it still says that a model is admitted and the service answers with generation 0,
/// having given its model up, a hold and an escalation refuse nothing. Both are counted.
#[tokio::test]
async fn a_score_of_a_model_nobody_admitted_refuses_nothing_though_the_gate_is_switched_on() {
    use embra_common::proto::qnm::v1::GateDecision;
    use qnm_stand_in::GateStandIn;

    let service = GateStandIn::default();
    assert_eq!(service.generation, 0);
    service.decisions.lock().unwrap().extend([GateDecision::GateHardHold, GateDecision::GateEscalateReplicant]);
    let (client, served) = service.serve().await;
    let rig = Rig::new().await;
    let (entries, _) = memory_collections(&rig).await;
    let standing = crate::qnm::standing_with(&[embra_boot::qnm::Part::Gate], true);
    assert!(standing.in_force(embra_boot::qnm::Part::Gate), "by the record the gate is in force");
    crate::qnm::with_client_standing(client.clone(), standing, async {
        rig.then(remembers("", "the first note under a score of no model #risk", "fact")).then(says("Saved one."));
        assert_eq!(dones(&rig.say("Save the first note under a score of no model, please.").await), ["", "Saved one."]);
        rig.then(remembers("", "the second note under a score of no model #risk", "fact")).then(says("Saved two."));
        assert_eq!(dones(&rig.say("Save the second note under a score of no model, please.").await), ["", "Saved two."]);
    })
    .await;
    client.flush_for_test().await;

    assert_eq!(entries.docs.lock().unwrap().len(), 2, "both calls ran");
    let counted = client.counters_snapshot();
    assert_eq!((counted.preflight_hard_hold, counted.preflight_escalate), (1, 1), "what the gate would have done is counted");
    let asked = serde_json::to_string(&rig.asked().await).unwrap();
    assert!(!asked.contains("GATE_HARD_HOLD") && !asked.contains("GATE_ESCALATE"), "the model is told of no refusal: {asked}");
    served.abort();
}

/// One part switched on leaves the others off. With the readout alone in force, under an
/// admitted model, the message carries the service's block; a call the gate would refuse runs;
/// a memory the service predicts is not looked up; and the end of a stretch that the service
/// reports is no reason for the upkeep. Each of the two comes with its own switch and not
/// before.
#[tokio::test]
async fn a_part_that_is_off_changes_nothing_while_another_is_on() {
    use embra_boot::qnm::Part;
    use embra_common::proto::qnm::v1::GateDecision;
    use qnm_stand_in::{GateStandIn, Ordering};
    const ASKED: &str = "What do we know of the note which the gate of the manifold would refuse?";

    let service = GateStandIn { generation: 2, ..Default::default() };
    service.decisions.lock().unwrap().push_back(GateDecision::GateHardHold);
    // With whatever it is told, the service says that a stretch of the conversation ended.
    service.closes.store(true, Ordering::SeqCst);
    let (client, served) = service.serve().await;
    let rig = Rig::new().await;
    let (entries, _) = memory_collections(&rig).await;
    let looked_up = || async { rig.server.received_requests().await.unwrap_or_default().iter().filter(|r| r.url.path().contains("predicted")).count() };
    // What the enrichment makes of one message under a standing: the text for the model, and
    // whether a stretch ended that the upkeep is to act on.
    let enriched = |parts: &'static [Part]| {
        let (client, db) = (client.clone(), rig.ctx.db.clone());
        async move {
            crate::qnm::with_client_standing(client, crate::qnm::standing_with(parts, true), async {
                let config = crate::config::load_config(&db).await.expect("the stored configuration");
                crate::knowledge::enrichment::build_turn_context_with_qnm(&db, ASKED, SESSION, &[], &config).await
            })
            .await
        }
    };

    crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[Part::Readout], true), async {
        rig.then(remembers("", "the gate of the manifold would refuse a note like this one #risk", "fact")).then(says("Saved."));
        let frames = rig.say("Save a note which the gate of the manifold would refuse, right now please.").await;
        assert_eq!(dones(&frames), ["", "Saved."]);
    })
    .await;
    client.flush_for_test().await;
    let first = serde_json::to_string(&rig.asked().await[0]).unwrap();
    assert!(first.contains("<cognitive_state epoch="), "the readout is in force: {first}");
    assert_eq!(entries.docs.lock().unwrap().len(), 1, "the gate is off: the call it would have refused ran");
    assert!(service.frames.load(Ordering::SeqCst) >= 1);
    assert_eq!(looked_up().await, 0, "foresight is off: the memory the service predicts is not looked up");
    let counted = client.counters_snapshot();
    assert_eq!((counted.preflight_hard_hold, counted.hygiene_promotions, counted.hygiene_supersedes), (1, 0, 0));

    // The same message under each standing.
    let (text, crossed) = enriched(&[Part::Readout]).await;
    assert!(text.starts_with("<cognitive_state epoch=") && text.ends_with(ASKED), "{text}");
    assert!(!crossed, "the upkeep is off: the stretch that the service says ended is nobody's to act on");
    assert_eq!(looked_up().await, 0);

    // What the service answered when it was told of that message is there now.
    client.flush_for_test().await;
    let frames_before = service.frames.load(Ordering::SeqCst);
    let (text, crossed) = enriched(&[Part::Upkeep]).await;
    assert!(crossed, "with the upkeep on it is");
    assert_eq!(text, ASKED, "and without the readout the message carries no block");
    assert_eq!((looked_up().await, service.frames.load(Ordering::SeqCst)), (0, frames_before), "the upkeep reads no frame");

    client.flush_for_test().await;
    let (_, crossed) = enriched(&[Part::Foresight]).await;
    assert!(!crossed);
    assert!(looked_up().await >= 1, "with foresight on the predicted memory is looked up");
    served.abort();
}

/// A frame goes by the model it was computed with as well. embrad's record is a few seconds
/// old: where it still says that a model is admitted and the service, having given its model
/// up, answers with a frame of generation 0, the memory that frame predicts is not looked up.
/// The readout stays: it names its generation. And a frame starts no upkeep, whatever it says
/// of a stretch: the upkeep goes by what the service answers when it is told something.
#[tokio::test]
async fn a_frame_of_a_model_nobody_admitted_lifts_no_memory_and_no_frame_starts_the_upkeep() {
    use embra_boot::qnm::Part;
    use qnm_stand_in::{GateStandIn, Ordering};
    const ASKED: &str = "What do we know of the note which the gate of the manifold would refuse?";

    let rig = Rig::new().await;
    let (_entries, _edges) = memory_collections(&rig).await;
    let looked_up = || async { rig.server.received_requests().await.unwrap_or_default().iter().filter(|r| r.url.path().contains("predicted")).count() };
    // embrad's record says a model is admitted; every part is switched on.
    let enriched = |service: &GateStandIn| {
        let (service, db) = (service.clone(), rig.ctx.db.clone());
        async move {
            let (client, served) = service.serve().await;
            let parts: &[Part] = &[Part::Readout, Part::Foresight, Part::Upkeep];
            let out = crate::qnm::with_client_standing(client, crate::qnm::standing_with(parts, true), async {
                let config = crate::config::load_config(&db).await.expect("the stored configuration");
                crate::knowledge::enrichment::build_turn_context_with_qnm(&db, ASKED, SESSION, &[], &config).await
            })
            .await;
            served.abort();
            out
        }
    };

    let gave_up = GateStandIn { generation: 2, frame_generation: Some(0), ..Default::default() };
    let (text, stretch_ended) = enriched(&gave_up).await;
    assert_eq!(gave_up.frames.load(Ordering::SeqCst), 1, "the frame was asked");
    assert_eq!(looked_up().await, 0, "the memory a model nobody admitted predicts is not looked up");
    assert!(text.starts_with("<cognitive_state epoch=") && text.ends_with(ASKED), "the readout stays: {text}");
    assert!(!stretch_ended);

    // The same under a frame of the admitted model: its memory is looked up. The frame says
    // that a stretch ended, and that starts nothing.
    let admitted = GateStandIn { generation: 2, ..Default::default() };
    let (_, stretch_ended) = enriched(&admitted).await;
    assert!(looked_up().await >= 1);
    assert!(!stretch_ended, "a frame's word of a stretch is the readout's line, and no reason for the upkeep");
}

/// The whole way of the upkeep, on a turn: the operator types a message, the service answers
/// to what it is told that a stretch of the conversation ended, the model ends the turn, and
/// behind it the upkeep makes a node of the session's memory that had none. Nothing of it
/// happens while the upkeep is switched off.
#[tokio::test]
async fn behind_a_turn_on_the_operators_message_the_upkeep_works_once_the_service_says_a_stretch_ended() {
    use embra_boot::qnm::Part;
    use qnm_stand_in::{GateStandIn, Ordering};

    let service = GateStandIn { generation: 1, ..Default::default() };
    service.closes.store(true, Ordering::SeqCst);
    let (client, served) = service.serve().await;
    let rig = Rig::new().await;
    let entries = Kept::new();
    entries.mount(&rig.server, "memory.entries").await;
    let semantic = Kept::new();
    semantic.mount(&rig.server, "memory.semantic").await;
    let edges = Kept::new();
    edges.mount(&rig.server, "memory.edges").await;
    let without_a_node = json!({"_id": "e1", "content": "the certificate is renewed every ninety days", "tags": ["certs"], "session": SESSION, "promoted_to": Value::Null, "created_at": "2026-12-30T00:00:00Z"});
    entries.docs.lock().unwrap().push(without_a_node.clone());
    Mock::given(method("GET")).and(path("/memory.entries/docs/e1")).respond_with(data(without_a_node)).mount(&rig.server).await;
    Mock::given(method("PATCH")).and(wiremock::matchers::path_regex(r"^/memory\.entries/docs/.*$")).respond_with(data(json!({}))).mount(&rig.server).await;

    // The upkeep switched off: two turns, and nothing is written behind them.
    crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[Part::Readout], true), async {
        for said in ["Fine.", "Fine again."] {
            rig.then(says(said));
            assert_eq!(dones(&rig.say("A message of the operator's own, long enough for retrieval.").await), [said]);
            client.flush_for_test().await;
        }
    })
    .await;
    assert_eq!(semantic.docs.lock().unwrap().len(), 0, "the upkeep is off");

    // Switched on: the turn after the service said so is followed by the upkeep.
    crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[Part::Upkeep], true), async {
        rig.then(says("Noted."));
        assert_eq!(dones(&rig.say("Another message of the operator's own, long enough for retrieval.").await), ["Noted."]);
        client.flush_for_test().await;
        rig.then(says("Noted again."));
        assert_eq!(dones(&rig.say("And one more message of the operator's own, for the turn after.").await), ["Noted again."]);
        semantic.holds(1).await;
    })
    .await;
    assert_eq!(semantic.docs.lock().unwrap()[0]["content"], "the certificate is renewed every ninety days");
    assert_eq!(client.counters_snapshot().hygiene_promotions, 1);
    served.abort();
}

/// After a score that failed the service is not asked for a score for half a second. What goes
/// through in the background meanwhile does not end that wait: a tool's telling follows every
/// call, and a wait it ended would have the next score pay for a connection again at once.
#[tokio::test]
async fn the_wait_after_a_failed_score_is_not_ended_by_what_the_service_is_told_meanwhile() {
    use qnm_stand_in::GateStandIn;
    let service = GateStandIn::default();
    let (client, served) = service.serve().await;
    crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[], false), async {
        assert!(!client.waits_after_a_failure_for_test());
        client.fail_a_score_for_test();
        assert!(client.waits_after_a_failure_for_test());
        crate::qnm::emit_session_turn(SESSION, 1, "a turn the service is told of meanwhile", &[]);
        client.flush_for_test().await;
        assert_eq!(service.told.lock().unwrap().len(), 1, "the telling went through");
        assert!(client.waits_after_a_failure_for_test(), "and the wait stands");
    })
    .await;
    served.abort();
}

/// The upkeep runs behind a turn on a message the operator typed that the model ended itself
/// and by whose end a stretch ended, and behind no other.
#[test]
fn the_upkeep_runs_behind_a_whole_turn_on_the_operators_own_message_and_no_other() {
    use super::turn::upkeep_runs_behind as runs;
    assert!(runs(true, true, true));
    for (own_message, ran_to_its_end, stretch_ended) in [(false, true, true), (true, false, true), (true, true, false)] {
        assert!(!runs(own_message, ran_to_its_end, stretch_ended), "{own_message} {ran_to_its_end} {stretch_ended}");
    }
}

/// The readout, foresight and the upkeep act on a message the operator typed, and on nothing
/// else. With every part in force under an admitted model: the block a swarm turn is handed
/// before its work is retrieval's alone, and `knowledge_query` answers what retrieval finds,
/// neither with a frame asked of the service, and neither takes up a stretch's end. The
/// operator's own message has its readout, the memory the service predicts is looked up for
/// it, and the stretch the service said ended is the upkeep's to act on.
#[tokio::test]
async fn the_parts_act_on_a_message_the_operator_typed_and_on_nothing_else() {
    use qnm_stand_in::{GateStandIn, Ordering};
    const ASKED: &str = "What do we know of the note which the gate of the manifold would refuse?";

    let service = GateStandIn { generation: 2, ..Default::default() };
    // With whatever it is told, the service says that a stretch of the conversation ended.
    service.closes.store(true, Ordering::SeqCst);
    let (client, served) = service.serve().await;
    let rig = Rig::new().await;
    let (_entries, _edges) = memory_collections(&rig).await;
    let looked_up = || async { rig.server.received_requests().await.unwrap_or_default().iter().filter(|r| r.url.path().contains("predicted")).count() };
    let frames = || service.frames.load(Ordering::SeqCst);

    crate::qnm::with_client(client.clone(), async {
        let db = rig.ctx.db.clone();
        let config = crate::config::load_config(&db).await.expect("the stored configuration");

        // What a swarm turn is handed before its work.
        let block = crate::knowledge::enrichment::retrieved_block(&db, ASKED, SESSION, &[], &config).await;
        assert!(block.as_deref().is_none_or(|block| !block.contains("cognitive_state")), "{block:?}");
        assert_eq!((frames(), looked_up().await), (0, 0), "no frame is asked for a swarm turn's work");

        // The tool.
        let answered = crate::knowledge::tools::knowledge_query(ASKED, None, None, &db, SESSION, &config).await;
        assert!(!answered.contains("cognitive_state") && !answered.contains("predicted"), "{answered}");
        assert_eq!((frames(), looked_up().await), (0, 0), "nor for a query of the tool's");

        // The operator's own message. What the service answered to the telling before is there.
        client.flush_for_test().await;
        let (text, crossed) = crate::knowledge::enrichment::build_turn_context_with_qnm(&db, ASKED, SESSION, &[], &config).await;
        assert!(text.starts_with("<cognitive_state epoch=") && text.ends_with(ASKED), "{text}");
        assert!(crossed, "the stretch that the service says ended is the upkeep's to act on");
        assert_eq!(frames(), 1);
        assert!(looked_up().await >= 1, "the memory the service predicts is looked up");
    })
    .await;
    served.abort();
}

/// The upkeep, behind a turn of the operator's own (embraOS-QNM, experimental): it makes a node
/// of a memory of the session that has none, tells the operator what it wrote with the ways to
/// undo it, and leaves a memory alone whose node was removed on purpose.
#[tokio::test]
async fn the_upkeep_makes_a_node_of_a_memory_without_one_says_so_and_leaves_one_whose_node_was_removed() {
    let rig = Rig::new().await;
    let entries = Kept::new();
    entries.mount(&rig.server, "memory.entries").await;
    let semantic = Kept::new();
    semantic.mount(&rig.server, "memory.semantic").await;
    let edges = Kept::new();
    edges.mount(&rig.server, "memory.edges").await;
    let entry = |id: &str, content: &str, removed: bool| {
        let mut doc = json!({"_id": id, "content": content, "tags": ["certs"], "session": SESSION, "promoted_to": Value::Null, "created_at": "2026-12-30T00:00:00Z"});
        if removed {
            doc["node_removed_at"] = json!("2026-12-30T01:00:00Z");
        }
        doc
    };
    // Two memories of the session without a node: one whose node was never written, and one
    // whose node the intelligence removed.
    let kept = entry("e1", "the certificate is renewed every ninety days", false);
    entries.docs.lock().unwrap().extend([kept.clone(), entry("e2", "a claim that was withdrawn on purpose and removed", true)]);
    Mock::given(method("GET")).and(path("/memory.entries/docs/e1")).respond_with(data(kept)).mount(&rig.server).await;
    Mock::given(method("PATCH")).and(wiremock::matchers::path_regex(r"^/memory\.entries/docs/.*$")).respond_with(data(json!({}))).mount(&rig.server).await;

    let config = crate::config::load_config(&rig.ctx.db).await.expect("the stored configuration");
    let written = crate::qnm::run_quiescent_epoch_hygiene(&rig.ctx.db, SESSION, &config).await;

    assert_eq!(written.promoted.len(), 1, "one node: of the memory that never had one: {written:?}");
    {
        let nodes = semantic.docs.lock().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["content"], "the certificate is renewed every ninety days");
    }
    let asked_for: Vec<String> = rig.server.received_requests().await.unwrap_or_default().iter().map(|r| r.url.path().to_string()).filter(|p| p.starts_with("/memory.entries/docs/")).collect();
    assert!(asked_for.iter().all(|path| !path.ends_with("/e2")), "the memory whose node was removed is not touched: {asked_for:?}");

    let notice = written.notice(SESSION).expect("what was written is told");
    assert_eq!(
        notice,
        format!("embraOS-QNM's upkeep (experimental) wrote to the knowledge graph behind the last turn of session '{SESSION}': it made a node of memories that had none (memory.semantic:{}). knowledge_unlink_node removes a node and knowledge_unlink_edge a link; /qnm upkeep off switches the upkeep off.", written.promoted[0])
    );
    // What it says of more, and of nothing.
    let more = crate::qnm::Written { promoted: vec!["n7".into(), "n8".into()], superseded: vec![("n7".into(), "n2".into())] };
    assert_eq!(
        more.notice("ops").as_deref(),
        Some("embraOS-QNM's upkeep (experimental) wrote to the knowledge graph behind the last turn of session 'ops': it made 2 nodes of memories that had none (memory.semantic:n7, memory.semantic:n8), and marked an older node superseded (memory.semantic:n2 by memory.semantic:n7). knowledge_unlink_node removes a node and knowledge_unlink_edge a link; /qnm upkeep off switches the upkeep off.")
    );
    assert_eq!(crate::qnm::Written::default().notice("ops"), None);
}

/// What the service says of a stretch of the conversation that ended is acted on only while the
/// upkeep is in force, once, and is not kept for a later switch: a stretch that ended while the
/// upkeep was off starts nothing when it is switched on.
#[tokio::test]
async fn the_end_of_a_stretch_is_acted_on_only_while_the_upkeep_is_in_force_and_is_not_kept_for_later() {
    use embra_boot::qnm::Part;
    use qnm_stand_in::{GateStandIn, Ordering};

    let service = GateStandIn { generation: 1, ..Default::default() };
    service.closes.store(true, Ordering::SeqCst);
    let (client, served) = service.serve().await;
    // The service is told of a turn under a standing, answers that a stretch ended, and the
    // brain is asked twice whether it is to act on that.
    let told = |turn: usize, parts: &'static [Part], admitted: bool| {
        let client = client.clone();
        async move {
            crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(parts, admitted), async {
                crate::qnm::emit_session_turn(SESSION, turn, "a turn the service is told of", &[]);
                client.flush_for_test().await;
                (crate::qnm::epoch_closed(), crate::qnm::epoch_closed())
            })
            .await
        }
    };
    assert_eq!(told(1, &[Part::Readout, Part::Foresight, Part::Gate], true).await, (false, false), "the upkeep is off");
    // Switched on afterwards: what was said before is gone.
    let later = crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[Part::Upkeep], true), async { crate::qnm::epoch_closed() }).await;
    assert!(!later, "a stretch that ended while the upkeep was off is not acted on later");
    assert_eq!(told(2, &[Part::Upkeep], true).await, (true, false), "in force: acted on, once");
    assert_eq!(told(3, &[Part::Upkeep], false).await, (false, false), "switched on without an admitted model: not in force");
    served.abort();
}

/// What the brain tells the QNM service of a memory and of a turn holds none of their words:
/// the text and the tags go into figures, and the ids and the collection beside them. What
/// would not pass the service's rules is left out before it is queued, so that a node past a
/// bound takes nothing else with it: the service refuses a request whole.
#[tokio::test]
async fn what_the_service_is_told_holds_no_word_of_a_memory_and_nothing_it_would_refuse() {
    use qnm_stand_in::GateStandIn;
    let service = GateStandIn::default();
    let (client, served) = service.serve().await;
    crate::qnm::with_client_standing(client.clone(), crate::qnm::standing_with(&[], false), async {
        let tags = vec!["zanzibar".to_string(), "a-tag-of-the-operators".to_string()];
        crate::qnm::emit_kg_node("memory.semantic", "a1b2", "a sentence of the operator's with the word quixotic in it", &tags, false, Some("e9f0"));
        crate::qnm::emit_session_turn(SESSION, 3, "what the operator typed, with the word obsidian in it", &[("memory.semantic".to_string(), "a1b2".to_string())]);
        // Past the bounds: an id longer than the service keeps, and a link to it.
        let long = "x".repeat(embra_common::qnm_wire::ID_BYTES_MAX + 1);
        crate::qnm::emit_kg_node("memory.semantic", &long, "another sentence", &[], false, None);
        crate::qnm::emit_kg_edge(("memory.semantic", "a1b2"), "related_to", ("memory.semantic", &long), 0.5, false);
        crate::qnm::emit_kg_edge(("memory.semantic", "a1b2"), "related_to", ("memory.semantic", "c3d4"), f32::NAN, false);
        crate::qnm::emit_kg_edge(("memory.semantic", "a1b2"), "related_to", ("memory.semantic", "c3d4"), 0.5, false);
        client.flush_for_test().await;
    })
    .await;

    assert!(service.refused.lock().unwrap().is_empty(), "nothing the brain sent was refused: {:?}", service.refused.lock().unwrap());
    let told = service.told.lock().unwrap();
    let all = format!("{told:?}");
    for word in ["zanzibar", "a-tag-of-the-operators", "quixotic", "obsidian", "sentence", "typed"] {
        assert!(!all.contains(word), "a word of a memory or a turn was sent: {word} in {all}");
    }
    let nodes: Vec<&str> = told.iter().flat_map(|request| request.nodes.iter()).map(|node| node.node_id.as_str()).collect();
    assert!(nodes.contains(&"memory.semantic:a1b2") && nodes.contains(&format!("turn:{SESSION}:3").as_str()), "{nodes:?}");
    assert!(nodes.iter().all(|id| id.len() <= embra_common::qnm_wire::ID_BYTES_MAX), "the node past the bound was left out: {nodes:?}");
    let links: Vec<(&str, &str, &str)> = told.iter().flat_map(|request| request.edges.iter()).map(|edge| (edge.src_id.as_str(), edge.relation.as_str(), edge.dst_id.as_str())).collect();
    assert!(links.contains(&("memory.semantic:a1b2", "related_to", "memory.semantic:c3d4")), "{links:?}");
    assert_eq!(links.iter().filter(|(_, relation, _)| *relation == "related_to").count(), 1, "the link to the node past the bound and the one whose weight is no number were left out: {links:?}");
    let memory = told.iter().flat_map(|request| request.nodes.iter()).find(|node| node.node_id == "memory.semantic:a1b2").unwrap();
    assert_eq!(memory.feature_vec.len(), 16, "the text and the tags as sixteen figures");
    assert_eq!(memory.attrs.keys().collect::<Vec<_>>(), ["collection"], "and no attribute but the collection");
    served.abort();
}

