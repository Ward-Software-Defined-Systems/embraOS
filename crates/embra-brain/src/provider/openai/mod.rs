//! OpenAI provider: `gpt-6.3-astra` through the Responses API
//! (`POST /v1/responses`).
//!
//! Astra takes tool calls through this API alone. OpenAI's function-calling
//! guide: "GPT-6 Astra and GPT-6.1 Sol require the Responses API for tool
//! calling"; Chat Completions takes a tool call only at the effort `none`,
//! which Astra does not have. So this is a wire of its own, not a preset of
//! the OpenAI-compatible one.
//!
//! Nothing is stored on OpenAI's side (`store: false`): every request
//! carries the conversation. What the model sends within a turn (reasoning
//! items with their `encrypted_content`, messages, function calls) goes back
//! to it verbatim, in its place, through the turn's tool loop; between turns
//! the session holds the turn's text and, where it ran tools, its calls and
//! their results without those items (`sessions::steps`), as for Anthropic
//! and Gemini.
//!
//! Submodules:
//! - [`wire`]: the request body and the token counts.
//! - [`tool_schema`]: registry descriptors → function tools.
//! - [`streaming`]: the event parser (wire → neutral `StreamEvent`s).
//! - `conv`: neutral IR → `input` items.

mod conv;
pub mod streaming;
pub mod tool_schema;
pub mod wire;

use async_trait::async_trait;
use futures::stream::BoxStream;
use reqwest::Client;
use serde_json::Value as JsonValue;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{error, info, warn};

#[cfg(test)]
use crate::provider::ProviderKind;
use crate::provider::{
    ApiMessage, LlmProvider, LlmRequestOptions, ProviderError, StreamEvent, SystemPromptBundle, ToolManifest,
    ValidationResult,
};
use crate::tools::registry::ToolDescriptor;

/// The OpenAI model an instance runs. Its id is the name it is shown under.
pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
/// The provider's own host. Every URL is built on the base the provider was
/// given (this one direct, the provider gateway's `{url}/openai` through
/// `provider::gateway::base_for`, [`OpenAiProvider::with_base_url`]) and
/// [`V1`].
pub(crate) const DIRECT_BASE: &str = "https://api.openai.com";
pub(crate) const V1: &str = "/v1";
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(10);

/// 128,000 output tokens: the model's maximum, the same as Anthropic's.
/// The reasoning counts against it ("including visible output tokens and
/// reasoning tokens").
const MAX_OUTPUT_TOKENS: u32 = 128_000;

/// The effort sent while the operator set none: the top of Astra's levels,
/// as Anthropic's `max` and Gemini's `high` are the tops of theirs.
pub(crate) const DEFAULT_EFFORT: &str = "max";

/// Backoff ladder (seconds) for the initial request's 429 / 5xx. An
/// established stream is never sent again: a partial reply cannot be
/// recovered.
const RETRY_DELAYS_SECS: &[u64] = &[1, 2, 4, 8, 16, 32, 60];

/// The key a raw output item rides under in a `Block::ProviderOpaque`: a
/// reasoning item, or the message item a text came in. A function call's
/// item is a `ToolCall`'s `provider_opaque` itself.
const ITEM_KEY: &str = "openai_item";

/// An output item as opaque state for the turn's next request.
pub(crate) fn opaque_item(item: JsonValue) -> JsonValue {
    let mut wrapped = serde_json::Map::new();
    wrapped.insert(ITEM_KEY.to_string(), item);
    JsonValue::Object(wrapped)
}

/// The output item in opaque state, if it is one of this provider's.
pub(crate) fn item_of(opaque: &JsonValue) -> Option<&JsonValue> {
    opaque.get(ITEM_KEY)
}

/// The `type` of an item, a part or an event.
fn kind_of(value: &JsonValue) -> Option<&str> {
    value.get("type").and_then(JsonValue::as_str)
}

/// Whether a key has the shape of an OpenAI key: `sk-`, and not `sk-ant-`,
/// which is Anthropic's. Checked before anything is sent with it.
pub(crate) fn key_shape_ok(key: &str) -> bool {
    key.starts_with("sk-") && !key.starts_with("sk-ant-")
}

pub struct OpenAiProvider {
    api_key: String,
    // No client is kept: each request takes `crate::net::shared()`, the
    // client of the roots in force.
    model_id: String,
    /// The base every URL is built on: [`DIRECT_BASE`], or the provider
    /// gateway's prefixed base ([`Self::with_base_url`]).
    base_url: String,
    /// `reasoning.effort`, sent as it is stored.
    effort: String,
}

impl OpenAiProvider {
    pub fn new(api_key: String) -> Self {
        Self::with_model(api_key, DEFAULT_MODEL.to_string())
    }

    pub fn with_model(api_key: String, model_id: String) -> Self {
        Self { api_key, model_id, base_url: DIRECT_BASE.to_string(), effort: DEFAULT_EFFORT.to_string() }
    }

    /// Build every URL on `base` instead of [`DIRECT_BASE`]: the provider
    /// gateway's `{url}/openai`, from `provider::gateway::base_for`. A
    /// trailing `/` is dropped so the paths join cleanly.
    pub fn with_base_url(mut self, base: String) -> Self {
        self.base_url = base.trim_end_matches('/').to_string();
        self
    }

    /// The operator's `/effort`, sent unchanged: Astra takes every level of
    /// the ladder. `None` is [`DEFAULT_EFFORT`].
    pub fn with_effort(mut self, level: Option<String>) -> Self {
        self.effort = level.unwrap_or_else(|| DEFAULT_EFFORT.to_string());
        self
    }

    fn responses_url(&self) -> String {
        format!("{}{V1}/responses", self.base_url)
    }

    fn models_url(&self) -> String {
        format!("{}{V1}/models", self.base_url)
    }
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    fn display_name(&self) -> &str {
        &self.model_id
    }

    #[cfg(test)]
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAi
    }

    #[cfg(test)]
    fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn validate_key(&self, key: &str) -> ValidationResult {
        if !key_shape_ok(key) {
            return ValidationResult::InvalidKey;
        }
        let client = match crate::net::builder().timeout(VALIDATE_TIMEOUT).build() {
            Ok(c) => c,
            Err(_) => return ValidationResult::Unknown,
        };
        match client.get(self.models_url()).bearer_auth(key).send().await {
            Ok(r) if r.status().is_success() => ValidationResult::Valid,
            Ok(r) => match r.status().as_u16() {
                401 => ValidationResult::InvalidKey,
                403 => ValidationResult::Forbidden,
                _ => ValidationResult::Unknown,
            },
            Err(_) => ValidationResult::NetworkError,
        }
    }

    async fn stream_turn(
        &self,
        messages: &[ApiMessage],
        system: &SystemPromptBundle,
        tools: &ToolManifest,
        options: LlmRequestOptions,
    ) -> Result<BoxStream<'static, StreamEvent>, ProviderError> {
        let input = conv::input_of(&system.text, messages);
        let body = request_body(&self.model_id, &input, tools, options, &self.effort);
        let http = crate::net::shared();
        let response = send_with_retry(&http, &self.responses_url(), &self.api_key, &body, RETRY_DELAYS_SECS).await?;

        let (tx, rx) = mpsc::channel::<StreamEvent>(128);
        let include_reasoning = options.include_reasoning;
        let model = self.model_id.clone();
        let session = system.session_name.clone();
        tokio::spawn(async move {
            match streaming::process_sse_stream(response, tx.clone(), include_reasoning).await {
                // One line per model call: what the input cost, how much of
                // it the cache served or took, the reasoning and the output.
                // `system_logs` reads it. The input's count is the session's
                // reading (`provider::context`): `input_tokens` is the whole
                // input, the cached part included.
                Ok(Some(usage)) => {
                    info!(
                        target: "openai::usage",
                        model = %model,
                        session = %session,
                        input_tokens = usage.input,
                        cached_tokens = usage.cached,
                        cache_write_tokens = usage.cache_write,
                        output_tokens = usage.output,
                        reasoning_tokens = usage.reasoning,
                        total_tokens = usage.total,
                        "openai call usage"
                    );
                    if let Some(input_tokens) = usage.input {
                        crate::provider::context::note(&session, &model, input_tokens);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    let said = crate::provider::sse::stream_failure_text(&e);
                    error!("OpenAI stream error: {said}");
                    let _ = tx.send(StreamEvent::Error(said)).await;
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    fn build_tool_manifest(&self, descriptors: &[&'static ToolDescriptor]) -> ToolManifest {
        let wire_json = match tool_schema::translate(descriptors) {
            Ok(v) => v,
            Err(e) => {
                error!("OpenAI tool schema translation failed: {e}");
                JsonValue::Array(vec![])
            }
        };
        ToolManifest { wire_json }
    }
}

/// The one request body every call sends; `input` begins with the system
/// prompt (`conv::input_of`).
fn request_body<'a>(
    model: &'a str,
    input: &'a [JsonValue],
    tools: &'a ToolManifest,
    options: LlmRequestOptions,
    effort: &'a str,
) -> wire::ResponsesRequest<'a> {
    let has_tools = tools.wire_json.as_array().is_some_and(|list| !list.is_empty());
    wire::ResponsesRequest {
        model,
        input,
        tools: has_tools.then_some(&tools.wire_json),
        tool_choice: has_tools.then_some("auto"),
        reasoning: wire::Reasoning { effort, summary: options.include_reasoning.then_some("auto") },
        max_output_tokens: MAX_OUTPUT_TOKENS,
        store: false,
        include: &["reasoning.encrypted_content"],
        stream: true,
    }
}

/// The codes OpenAI's error-code guide gives a 429 that is the account's
/// billing, spend or usage limit, and not a rate: "Retrying billing, spend,
/// or quota errors won't restore API access."
const BILLING_CODES: [&str; 6] = [
    "insufficient_quota",
    "credit_balance_exhausted",
    "project_spend_limit_exceeded",
    "organization_spend_limit_exceeded",
    "api_key_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

/// The sentence a 429 of the account's limit is said in, when its body
/// names one of [`BILLING_CODES`] as its `code` or its `type`.
fn billing_refusal(body: &str) -> Option<String> {
    let parsed: JsonValue = serde_json::from_str(body).ok()?;
    let error = parsed.get("error")?;
    let field = |key: &str| error.get(key).and_then(JsonValue::as_str);
    let code = [field("code"), field("type")].into_iter().flatten().find(|named| BILLING_CODES.contains(named))?;
    let message = field("message").unwrap_or("");
    let said = format!(
        "OpenAI refused the request at the account's billing, spend or usage limit ({code}), and it was not sent again: {message}"
    );
    Some(crate::tools::sessions::truncate_str(said.trim_end_matches([' ', ':']), crate::provider::sse::ERROR_MESSAGE_MAX).to_string())
}

/// The failure of the last attempt, one value (Gemini's `SendOutcome`).
enum SendOutcome {
    Http { status: u16, body: String },
    Network(String),
}

/// POST the body; on a 429 that is a rate (not the account's limit) or a
/// 5xx, or a network failure, go again by the ladder `delays`, after any
/// `Retry-After` of up to a minute. The first 2xx is the stream. A 429 of
/// the account's limit is said at once and never sent again; any other 4xx
/// is returned as it came.
async fn send_with_retry(
    http: &Client,
    url: &str,
    api_key: &str,
    body: &impl serde::Serialize,
    delays: &[u64],
) -> Result<reqwest::Response, ProviderError> {
    let mut last: Option<SendOutcome> = None;

    for (attempt, delay_secs) in std::iter::once(0).chain(delays.iter().copied()).enumerate() {
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        }
        let sent = http
            .post(url)
            .bearer_auth(api_key)
            .header("content-type", "application/json")
            .json(body)
            .send()
            .await;
        match sent {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                let code = status.as_u16();
                // Read before the body consumes the response.
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok());
                let text = resp.text().await.unwrap_or_default();
                if code == 429
                    && let Some(said) = billing_refusal(&text)
                {
                    return Err(ProviderError::Http { status: code, body: said });
                }
                if !(code == 429 || (500..=599).contains(&code)) {
                    return Err(ProviderError::Http { status: code, body: text });
                }
                warn!(
                    target: "openai::http",
                    attempt = attempt + 1,
                    status = code,
                    retry_after_secs = retry_after,
                    "retryable OpenAI error; backing off"
                );
                last = Some(SendOutcome::Http { status: code, body: text });
                if let Some(secs) = retry_after {
                    tokio::time::sleep(Duration::from_secs(secs.min(60))).await;
                }
            }
            Err(e) => {
                let said = crate::net::error_chain(&e.without_url());
                warn!(target: "openai::http", attempt = attempt + 1, "network error: {said}");
                last = Some(SendOutcome::Network(said));
            }
        }
    }

    Err(match last {
        Some(SendOutcome::Http { status, body }) => ProviderError::Http { status, body },
        Some(SendOutcome::Network(message)) => ProviderError::Network(message),
        None => ProviderError::Network("no attempt was made".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const KEY: &str = "sk-test-0";

    fn system() -> SystemPromptBundle {
        SystemPromptBundle { text: "You are Embra.".into(), session_name: "main".into() }
    }

    fn body_of(tools: &ToolManifest, include_reasoning: bool) -> JsonValue {
        let input = conv::input_of(&system().text, &[ApiMessage::user_text("hi")]);
        let options = LlmRequestOptions { include_reasoning };
        serde_json::to_value(request_body(DEFAULT_MODEL, &input, tools, options, DEFAULT_EFFORT)).unwrap()
    }

    /// The one body every call sends: what is in it, and what is left out
    /// on purpose.
    #[test]
    fn the_request_carries_what_it_should_and_nothing_else() {
        let p = OpenAiProvider::new(KEY.into());
        let descriptors: Vec<&'static ToolDescriptor> = crate::tools::registry::all_descriptors().collect();
        let tools = p.build_tool_manifest(&descriptors);
        let body = body_of(&tools, true);
        let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "include",
                "input",
                "max_output_tokens",
                "model",
                "reasoning",
                "store",
                "stream",
                "tool_choice",
                "tools"
            ]
        );
        assert_eq!(body["model"], "gpt-6.3-astra");
        // The system prompt opens the input, where the cache holds it.
        assert_eq!(body["input"][0], json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Embra."}]}));
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["tools"], tools.wire_json);
        assert_eq!(body["reasoning"], json!({"effort": "max", "summary": "auto"}));
        assert_eq!(body["max_output_tokens"], 128_000);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["stream"], true);
        for absent in [
            "instructions",
            "previous_response_id",
            "conversation",
            "background",
            "service_tier",
            "prompt_cache_key",
            "prompt_cache_options",
            "prompt_cache_retention",
            "safety_identifier",
            "user",
            "metadata",
            "temperature",
            "top_p",
            "truncation",
            "text",
            "parallel_tool_calls",
            "fallbacks",
        ] {
            assert!(body.get(absent).is_none(), "{absent} is sent");
        }
    }

    /// No tools: neither `tools` nor `tool_choice` (Learning Mode). The
    /// reasoning hidden: no summary asked for. An empty system text: no
    /// developer message.
    #[test]
    fn what_is_not_there_is_not_sent() {
        let p = OpenAiProvider::new(KEY.into());
        let body = body_of(&p.build_tool_manifest(&[]), false);
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none(), "{body}");
        assert_eq!(body["reasoning"], json!({"effort": "max"}));
        let input = conv::input_of("", &[ApiMessage::user_text("hi")]);
        let manifest = p.build_tool_manifest(&[]);
        let body =
            serde_json::to_value(request_body(DEFAULT_MODEL, &input, &manifest, LlmRequestOptions::default(), "low")).unwrap();
        assert!(body.get("instructions").is_none(), "{body}");
        assert_eq!(body["input"].as_array().map(Vec::len), Some(1), "no developer message: {body}");
        assert_eq!(body["reasoning"]["effort"], "low");
    }

    #[test]
    fn the_operators_level_is_sent_unchanged_and_none_is_the_top() {
        let p = OpenAiProvider::new(KEY.into());
        assert_eq!(p.effort, "max");
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert_eq!(OpenAiProvider::new(KEY.into()).with_effort(Some(level.into())).effort, level);
        }
        assert_eq!(p.with_effort(None).effort, DEFAULT_EFFORT);
    }

    #[test]
    fn the_responses_and_models_urls_follow_the_base() {
        let direct = OpenAiProvider::new(KEY.into());
        assert_eq!(direct.responses_url(), "https://api.openai.com/v1/responses");
        assert_eq!(direct.models_url(), "https://api.openai.com/v1/models");
        let routed = OpenAiProvider::new(KEY.into()).with_base_url("http://gw:4000/openai/".into());
        assert_eq!(routed.responses_url(), "http://gw:4000/openai/v1/responses");
        assert_eq!(routed.models_url(), "http://gw:4000/openai/v1/models");
        assert_eq!(routed.base_url(), "http://gw:4000/openai");
        assert_eq!(routed.display_name(), "gpt-6.3-astra");
        assert_eq!(routed.kind(), ProviderKind::OpenAi);
    }

    #[test]
    fn a_key_has_openais_shape_or_is_not_sent() {
        for good in ["sk-proj-abc", "sk-svcacct-abc", "sk-abc"] {
            assert!(key_shape_ok(good), "{good}");
        }
        for bad in ["", "sk-ant-api03-abc", "AIzaabc", "abc:def", " sk-abc"] {
            assert!(!key_shape_ok(bad), "{bad}");
        }
    }

    /// The key check: a key of the wrong shape is refused before anything is
    /// sent; one sent is judged by the models endpoint's status.
    #[tokio::test]
    async fn the_key_check_reads_the_models_endpoints_answer() {
        let server = MockServer::start().await;
        for (key, status) in [("sk-good", 200u16), ("sk-wrong", 401), ("sk-unpaid", 403), ("sk-busy", 503)] {
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .and(header("authorization", format!("Bearer {key}").as_str()))
                .respond_with(ResponseTemplate::new(status).set_body_string("{\"data\": []}"))
                .mount(&server)
                .await;
        }
        let p = OpenAiProvider::new(String::new()).with_base_url(server.uri());
        assert_eq!(p.validate_key("sk-good").await, ValidationResult::Valid);
        assert_eq!(p.validate_key("sk-wrong").await, ValidationResult::InvalidKey);
        assert_eq!(p.validate_key("sk-unpaid").await, ValidationResult::Forbidden);
        assert_eq!(p.validate_key("sk-busy").await, ValidationResult::Unknown);
        let asked = server.received_requests().await.unwrap().len();
        assert_eq!(p.validate_key("sk-ant-api03-x").await, ValidationResult::InvalidKey);
        assert_eq!(p.validate_key("").await, ValidationResult::InvalidKey);
        assert_eq!(server.received_requests().await.unwrap().len(), asked, "a key of the wrong shape was sent");
        let gone = OpenAiProvider::new(String::new()).with_base_url("http://127.0.0.1:9".into());
        assert_eq!(gone.validate_key("sk-good").await, ValidationResult::NetworkError);
    }

    fn sse(events: &[JsonValue]) -> String {
        events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
    }

    /// A turn end to end against a stand-in: the request goes to
    /// `/v1/responses` with the key as a bearer and the body as built, and
    /// the stream's text and turn come back.
    #[tokio::test]
    async fn a_turn_is_posted_and_its_stream_read() {
        let server = MockServer::start().await;
        let item = json!({"type": "message", "id": "msg_t1", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "Hi.", "annotations": []}]});
        let body = sse(&[
            json!({"type": "response.created", "response": {"id": "resp_t1", "status": "in_progress"}}),
            json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Hi."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            json!({"type": "response.completed", "response": {"id": "resp_t1", "status": "completed", "output": [item],
                "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12}}}),
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(header("authorization", "Bearer sk-test-0"))
            .respond_with(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let p = OpenAiProvider::new(KEY.into()).with_base_url(server.uri()).with_effort(Some("high".into()));
        let tools = p.build_tool_manifest(&[]);
        let stream = p
            .stream_turn(&[ApiMessage::user_text("hello")], &system(), &tools, LlmRequestOptions { include_reasoning: true })
            .await
            .expect("the stream opens");
        let events: Vec<StreamEvent> = stream.collect().await;
        assert!(matches!(&events[0], StreamEvent::TextDelta(t) if t == "Hi."));
        assert!(matches!(events.last(), Some(StreamEvent::Complete(turn)) if turn.has_text()));
        let sent: Vec<Request> = server.received_requests().await.unwrap();
        let sent: JsonValue = serde_json::from_slice(&sent[0].body).unwrap();
        assert_eq!(
            sent["input"],
            json!([
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Embra."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}
            ])
        );
        assert_eq!(sent["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert!(sent.get("tools").is_none());
    }

    /// A listener that answers each accepted connection with the next
    /// canned response and closes it; after the last one it goes away.
    fn serve_then_vanish(responses: Vec<Vec<u8>>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for body in responses {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 65536];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(&body);
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            drop(listener);
        });
        format!("http://{addr}/v1/responses")
    }

    /// One HTTP/1.1 answer with its length counted.
    fn answer(status: &str, headers: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }

    fn busy() -> Vec<u8> {
        answer("503 Service Unavailable", "", "busy")
    }

    fn rate() -> Vec<u8> {
        answer(
            "429 Too Many Requests",
            "Retry-After: 0\r\n",
            r#"{"error":{"message":"Rate limit reached.","code":"rate_limit_exceeded"}}"#,
        )
    }

    fn quota() -> Vec<u8> {
        answer(
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"You exceeded your current quota.","type":"insufficient_quota","code":"insufficient_quota"}}"#,
        )
    }

    fn ok() -> Vec<u8> {
        answer("200 OK", "Content-Type: text/event-stream\r\n", "")
    }

    async fn send(url: &str, delays: &[u64]) -> Result<reqwest::Response, ProviderError> {
        send_with_retry(&crate::net::client(), url, KEY, &json!({"m": 1}), delays).await
    }

    /// A rate limit and a busy server are sent again; the account's limit is
    /// said at once, in a sentence that names it, and never sent again.
    #[tokio::test]
    async fn a_rate_is_waited_out_and_the_accounts_limit_is_not() {
        let url = serve_then_vanish(vec![rate(), busy(), ok()]);
        assert!(send(&url, &[0, 0]).await.is_ok(), "a rate and a 503 are sent again");

        let url = serve_then_vanish(vec![quota()]);
        match send(&url, &[0, 0]).await {
            Err(ProviderError::Http { status, body }) => {
                assert_eq!(status, 429);
                assert_eq!(
                    body,
                    "OpenAI refused the request at the account's billing, spend or usage limit (insufficient_quota), \
                     and it was not sent again: You exceeded your current quota."
                );
            }
            other => panic!("expected the account's limit, got {other:?}"),
        }
    }

    /// Any other 4xx is returned as it came, at once.
    #[tokio::test]
    async fn a_request_the_api_refuses_is_not_sent_again() {
        let url = serve_then_vanish(vec![answer("400 Bad Request", "", r#"{"error":"no"}"#)]);
        match send(&url, &[0, 0]).await {
            Err(ProviderError::Http { status, body }) => assert_eq!((status, body.as_str()), (400, "{\"error\":\"no\"}")),
            other => panic!("expected the 400, got {other:?}"),
        }
    }

    /// An exhausted ladder ends as what its last attempt was: a status with
    /// its own body, or a network error.
    #[tokio::test]
    async fn an_exhausted_ladder_reports_its_last_attempt() {
        let url = serve_then_vanish(vec![busy(), busy()]);
        match send(&url, &[0]).await {
            Err(ProviderError::Http { status, body }) => assert_eq!((status, body.as_str()), (503, "busy")),
            other => panic!("expected the 503, got {other:?}"),
        }
        let url = serve_then_vanish(vec![busy()]);
        assert!(matches!(send(&url, &[0, 0]).await, Err(ProviderError::Network(_))));
    }

    /// Against OpenAI itself, run by hand with the operator's key in a file:
    ///
    /// `EMBRA_OPENAI_KEY_FILE=<file> cargo test -p embra-brain openai_live -- --ignored --nocapture --test-threads=1`
    ///
    /// The key is read from the file and never printed; what is printed is
    /// what came back. Each call is small (a few cents in all).
    mod live {
        use super::*;
        use std::time::{Duration, Instant};

        fn key() -> String {
            let path = std::env::var("EMBRA_OPENAI_KEY_FILE").expect("EMBRA_OPENAI_KEY_FILE names the key's file");
            let key = std::fs::read_to_string(&path).expect("the key's file reads").trim().to_string();
            assert!(key_shape_ok(&key), "the file holds no key of OpenAI's shape");
            key
        }

        /// A made-up tool, for a call the model is asked to make.
        fn a_tool() -> ToolManifest {
            ToolManifest {
                wire_json: json!([{
                    "type": "function",
                    "name": "local_time",
                    "description": "The local time in a city of this world, as HH:MM.",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string", "description": "The city"}}, "required": ["city"]},
                    "strict": false
                }]),
            }
        }

        /// The request, its chunks with when each came, then the parse.
        async fn timed_call(
            provider: &OpenAiProvider,
            messages: &[ApiMessage],
            system: &SystemPromptBundle,
            tools: &ToolManifest,
        ) -> (Vec<StreamEvent>, Option<wire::OpenAiUsage>, Duration, Duration) {
            timed_input(provider, &conv::input_of(&system.text, messages), tools).await
        }

        /// The same for an input already built.
        async fn timed_input(
            provider: &OpenAiProvider,
            input: &[JsonValue],
            tools: &ToolManifest,
        ) -> (Vec<StreamEvent>, Option<wire::OpenAiUsage>, Duration, Duration) {
            let body = request_body(&provider.model_id, input, tools, LlmRequestOptions { include_reasoning: true }, &provider.effort);
            let started = Instant::now();
            let response = send_with_retry(&crate::net::shared(), &provider.responses_url(), &provider.api_key, &body, &[])
                .await
                .unwrap_or_else(|e| panic!("OpenAI refused the request: {e}"));
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            let (mut last, mut first_byte, mut longest) = (Instant::now(), None, Duration::ZERO);
            let mut body = response.bytes_stream();
            while let Some(chunk) = body.next().await {
                let now = Instant::now();
                first_byte.get_or_insert(now - started);
                longest = longest.max(now - last);
                last = now;
                chunks.push(chunk.expect("the body reads").to_vec());
            }
            let (tx, mut rx) = mpsc::channel(4096);
            let stream = futures::stream::iter(chunks.into_iter().map(Ok::<_, std::convert::Infallible>));
            let usage = streaming::pump(stream, tx, true).await.expect("the stream parses");
            let mut events = Vec::new();
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            (events, usage, first_byte.unwrap_or_default(), longest)
        }

        fn turn_of(events: &[StreamEvent]) -> crate::provider::AssistantTurn {
            events
                .iter()
                .find_map(|e| if let StreamEvent::Complete(t) = e { Some(t.clone()) } else { None })
                .unwrap_or_else(|| panic!("no Complete: {events:?}"))
        }

        fn said(events: &[StreamEvent], reasoning: bool) -> String {
            events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::TextDelta(t) if !reasoning => Some(t.as_str()),
                    StreamEvent::ReasoningDelta(t) if reasoning => Some(t.as_str()),
                    _ => None,
                })
                .collect()
        }

        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_the_key_and_the_model() {
            let key = key();
            let provider = OpenAiProvider::new(String::new());
            assert_eq!(provider.validate_key(&key).await, ValidationResult::Valid);
            let probe = crate::provider::health::ProbeTarget {
                kind: ProviderKind::OpenAi,
                model: DEFAULT_MODEL.to_string(),
                key,
                endpoint: DIRECT_BASE.to_string(),
            };
            let seen = crate::provider::health::probe(Some(&probe)).await;
            eprintln!("probe: {seen:?}");
            assert!(seen.reachable && seen.error.is_none(), "{seen:?}");
        }

        /// A call the model makes, its result with an image going back with
        /// the turn's reasoning items, and the answer after it.
        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_a_tool_call_and_its_reasoning_go_back() {
            let provider = OpenAiProvider::new(key()).with_effort(Some("high".into()));
            let system = SystemPromptBundle { text: "You are a careful assistant. Use the tools you are given.".into(), session_name: "live".into() };
            let tools = a_tool();
            let mut messages = vec![ApiMessage::user_text(
                "Is it past noon in Lisbon right now? Ask the tool for the local time, then work it out.",
            )];
            let (events, usage, first, longest) = timed_call(&provider, &messages, &system, &tools).await;
            let first_turn = turn_of(&events);
            eprintln!("call 1: {:?}, first byte {first:?}, longest silence {longest:?}, usage {usage:?}", first_turn.outcome);
            eprintln!("call 1 reasoning summary: {:?}", said(&events, true));
            assert_eq!(first_turn.outcome, crate::provider::TurnOutcome::ToolUse, "{:?}", first_turn.content);
            let call_id = first_turn
                .content
                .iter()
                .find_map(|b| if let crate::provider::Block::ToolCall { id, .. } = b { Some(id.clone()) } else { None })
                .expect("a tool call");
            let opaque = first_turn.content.iter().filter(|b| matches!(b, crate::provider::Block::ProviderOpaque(_))).count();
            eprintln!("call 1 items kept for the turn: {opaque} opaque, and the call");
            // A one-pixel PNG, as a tool's picture.
            let pixel = crate::provider::ImageData {
                media_type: "image/png".into(),
                data_b64: std::sync::Arc::from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg=="),
                width: 1,
                height: 1,
                name: "clock.png".into(),
            };
            messages.push(ApiMessage::assistant_blocks(first_turn.content.clone()));
            messages.push(ApiMessage::user_tool_results(vec![crate::provider::Block::ToolResult {
                call_id,
                content: "14:05".into(),
                is_error: false,
                images: vec![pixel],
            }]));
            let (events, usage, first, longest) = timed_call(&provider, &messages, &system, &tools).await;
            let second_turn = turn_of(&events);
            eprintln!("call 2: {:?}, first byte {first:?}, longest silence {longest:?}, usage {usage:?}", second_turn.outcome);
            eprintln!("call 2 text: {:?}", said(&events, false));
            assert_eq!(second_turn.outcome, crate::provider::TurnOutcome::EndTurn);
            assert!(said(&events, false).contains("14:05"), "the answer uses the tool's result");
        }

        /// Every level `/effort` takes, each in one short call; and the longest
        /// silence on the wire at each.
        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_each_effort_level_is_taken() {
            let key = key();
            let system = SystemPromptBundle { text: "Answer in one short sentence.".into(), session_name: "live".into() };
            let none = ToolManifest { wire_json: json!([]) };
            for level in ["low", "medium", "high", "xhigh", "max"] {
                let provider = OpenAiProvider::new(key.clone()).with_effort(Some(level.into()));
                let messages = [ApiMessage::user_text("Is 2,147,483,647 a prime number? Think it through, then answer yes or no.")];
                let (events, usage, first, longest) = timed_call(&provider, &messages, &system, &none).await;
                let turn = turn_of(&events);
                eprintln!(
                    "{level}: {:?}, first byte {first:?}, longest silence {longest:?}, reasoning {} chars, usage {usage:?}",
                    turn.outcome,
                    said(&events, true).len()
                );
                assert_eq!(turn.outcome, crate::provider::TurnOutcome::EndTurn, "{level}");
            }
        }

        /// A question that takes thought, at `max`: the summary of the
        /// reasoning, and the longest silence on the wire while it is done.
        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_a_hard_question_shows_its_reasoning_and_its_silences() {
            let provider = OpenAiProvider::new(key());
            let system = SystemPromptBundle { text: "Answer briefly, with the number last.".into(), session_name: "live".into() };
            let none = ToolManifest { wire_json: json!([]) };
            let messages = [ApiMessage::user_text(
                "How many ways can the letters of the word BANANA be arranged so that no two A's are next to each other? Work it out.",
            )];
            let (events, usage, first, longest) = timed_call(&provider, &messages, &system, &none).await;
            let turn = turn_of(&events);
            eprintln!("max: {:?}, first byte {first:?}, longest silence {longest:?}, usage {usage:?}", turn.outcome);
            eprintln!("summary ({} chars): {:?}", said(&events, true).len(), crate::tools::sessions::truncate_str(&said(&events, true), 600));
            eprintln!("answer: {:?}", said(&events, false));
            assert_eq!(turn.outcome, crate::provider::TurnOutcome::EndTurn);
        }

        /// The items a reasoning turn sent (its reasoning item with the
        /// encrypted content, its message) go back whole in the next request,
        /// as the tool loop sends them, with `store: false`; the event types
        /// that came, and the reasoning item's summary, are printed.
        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_a_turns_own_items_go_back_whole() {
            let provider = OpenAiProvider::new(key()).with_effort(Some("high".into()));
            let system = SystemPromptBundle { text: "Answer briefly, with the number last.".into(), session_name: "live".into() };
            let none = ToolManifest { wire_json: json!([]) };
            let mut messages = vec![ApiMessage::user_text(
                "How many integers from 1 to 10,000 have digits that add up to 23? Work it out step by step.",
            )];
            let input = conv::input_of(&system.text, &messages);
            let body = request_body(&provider.model_id, &input, &none, LlmRequestOptions { include_reasoning: true }, &provider.effort);
            let response = send_with_retry(&crate::net::shared(), &provider.responses_url(), &provider.api_key, &body, &[])
                .await
                .unwrap_or_else(|e| panic!("OpenAI refused the request: {e}"));
            let raw = response.bytes().await.expect("the body reads").to_vec();
            let text = String::from_utf8_lossy(&raw);
            let kinds: std::collections::BTreeSet<&str> = text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
            eprintln!("event types: {kinds:?}");
            let (tx, mut rx) = mpsc::channel(4096);
            let usage = streaming::pump(futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(raw)]), tx, true).await.expect("parses");
            let mut events = Vec::new();
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            let turn = turn_of(&events);
            eprintln!("call 1: {:?}, usage {usage:?}, summary {} chars", turn.outcome, said(&events, true).len());
            for block in &turn.content {
                if let crate::provider::Block::ProviderOpaque(opaque) = block
                    && let Some(item) = item_of(opaque)
                {
                    let encrypted = item.get("encrypted_content").and_then(JsonValue::as_str).map(str::len);
                    eprintln!("item {}: id {}, summary {}, encrypted {:?} chars", item["type"], item["id"], item.get("summary").map(|s| s.to_string()).unwrap_or_default(), encrypted);
                }
            }
            assert!(turn.content.iter().any(|b| matches!(b, crate::provider::Block::ProviderOpaque(o) if item_of(o).is_some_and(|i| i["type"] == "reasoning"))), "no reasoning item came: {:?}", turn.content);
            messages.push(ApiMessage::assistant_blocks(turn.content.clone()));
            messages.push(ApiMessage::user_text("And from 1 to 1,000? One line."));
            let (events, usage, _, _) = timed_call(&provider, &messages, &system, &none).await;
            let second = turn_of(&events);
            eprintln!("call 2 with the items back: {:?}, usage {usage:?}, text {:?}", second.outcome, said(&events, false));
            assert_eq!(second.outcome, crate::provider::TurnOutcome::EndTurn);
        }

        /// The same long start twice: the second call reads it from the cache.
        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_a_repeated_start_is_read_from_the_cache() {
            let provider = OpenAiProvider::new(key()).with_effort(Some("low".into()));
            let rules: String = (1..=120).map(|n| format!("Rule {n}: a made-up house rule of the Brindlemoor reading room, number {n}, kept for this test.\n")).collect();
            let system = SystemPromptBundle { text: format!("You keep the reading room's rules.\n{rules}"), session_name: "live".into() };
            let none = ToolManifest { wire_json: json!([]) };
            let messages = [ApiMessage::user_text("What does rule 7 say? One sentence.")];
            let (_, first_usage, _, _) = timed_call(&provider, &messages, &system, &none).await;
            let (_, second_usage, _, _) = timed_call(&provider, &messages, &system, &none).await;
            eprintln!("first: {first_usage:?}\nsecond: {second_usage:?}");
            let second = second_usage.expect("the second call's usage");
            assert!(second.cached.unwrap_or(0) > 0, "nothing of the second call was read from the cache");
        }

        /// The turn after one of many tool steps, read back as its steps
        /// (calls without the reasoning that came with them), reads the
        /// conversation from the cache up to that turn's first message. The
        /// steps are made up: the turn's first request and the next turn's
        /// are the two that are sent. The same without the breakpoint is
        /// printed beside it, after 30 steps and after 90 (on 2026-12-26
        /// each read the tools and the system prompt alone). OpenAI's guide
        /// says that it looks back by itself over 20 message ends; its API
        /// reference speaks of the latest 80 breakpoints. Each conversation
        /// starts with words of its own, so none reads another's entries.
        #[tokio::test]
        #[ignore = "calls OpenAI with a real key; run by hand"]
        async fn openai_live_after_a_long_turn_the_conversation_is_read_from_the_cache() {
            use crate::provider::Block;
            let provider = OpenAiProvider::new(key()).with_effort(Some("low".into()));
            let tools = a_tool();
            let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            let mut marked = None;
            for (breakpoint, steps) in [(true, 90), (false, 30), (false, 90)] {
                let own = format!("{started}-{breakpoint}-{steps}");
                let rules: String = (1..=50).map(|n| format!("Rule {n} of reading room {own}: a made-up house rule, number {n}, kept for this test.\n")).collect();
                let system = format!("You keep the reading room's clock table.\n{rules}");
                let table: String = (1..=60).map(|n| format!("Shelf {n} of the reading room holds {} made-up books about clocks.\n", n * 3)).collect();
                let mut messages = vec![ApiMessage::user_text(format!("The shelves:\n{table}Now ask the tool for the local time in each of the cities, one after the other."))];
                let (_, first, _, _) = timed_input(&provider, &conv::input_of(&system, &messages), &tools).await;
                for n in 0..steps {
                    let id = format!("call_made_up_{n}");
                    messages.push(ApiMessage::assistant_blocks(vec![Block::ToolCall { id: id.clone(), name: "local_time".into(), args: json!({"city": format!("City {n}")}), provider_opaque: None }]));
                    messages.push(ApiMessage::user_tool_results(vec![Block::ToolResult { call_id: id, content: format!("{:02}:{:02}", n % 24, n % 60), is_error: false, images: Vec::new() }]));
                }
                messages.push(ApiMessage::assistant_blocks(vec![Block::Text("That was every city.".into())]));
                messages.push(ApiMessage::user_text("Thank you. Say only: done."));
                let mut input = conv::input_of(&system, &messages);
                if !breakpoint {
                    for part in input.iter_mut().filter_map(|item| item.get_mut("content")?.as_array_mut()).flatten() {
                        part.as_object_mut().unwrap().remove("prompt_cache_breakpoint");
                    }
                }
                assert_eq!(serde_json::to_string(&input).unwrap().contains("prompt_cache_breakpoint"), breakpoint);
                let (events, second, _, _) = timed_input(&provider, &input, &tools).await;
                assert_eq!(turn_of(&events).outcome, crate::provider::TurnOutcome::EndTurn);
                let (first, second) = (first.expect("the first call's usage"), second.expect("the second call's usage"));
                eprintln!("breakpoint {breakpoint}, {steps} steps\n  the turn's first request: {first:?}\n  the next turn's:          {second:?}");
                if breakpoint {
                    marked = Some((first, second));
                }
            }
            let (first, second) = marked.expect("the run with the breakpoint");
            // All of the turn's first request but the few tokens that end it.
            let (sent, read) = (first.input.unwrap(), second.cached.unwrap_or(0));
            assert!(read + 200 >= sent, "the next turn read {read} tokens from the cache of the {sent} its predecessor's first request wrote");
        }
    }

    #[test]
    fn a_429_is_the_accounts_limit_only_when_its_code_or_type_says_so() {
        for body in [
            r#"{"error":{"message":"m","code":"credit_balance_exhausted"}}"#,
            r#"{"error":{"message":"m","type":"insufficient_quota","code":null}}"#,
            r#"{"error":{"message":"m","code":"project_spend_limit_exceeded"}}"#,
        ] {
            assert!(billing_refusal(body).is_some(), "{body}");
        }
        for body in [r#"{"error":{"message":"m","code":"rate_limit_exceeded"}}"#, r#"{"error":"slow down"}"#, "busy", ""] {
            assert!(billing_refusal(body).is_none(), "{body}");
        }
        // No message: the sentence ends at the code.
        assert_eq!(
            billing_refusal(r#"{"error":{"code":"insufficient_quota"}}"#).unwrap(),
            "OpenAI refused the request at the account's billing, spend or usage limit (insufficient_quota), and it was not sent again"
        );
    }
}
