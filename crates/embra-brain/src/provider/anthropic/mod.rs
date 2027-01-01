//! Anthropic provider: `claude-opus-5` (default), `claude-opus-5-6`,
//! `claude-opus-5-5`, `claude-opus-4-8`, `claude-fable-5-2`,
//! `claude-fable-5-1`, or `claude-fable-5` via
//! `/v1/messages` (legacy persisted `claude-opus-4-7` instances keep
//! resolving — see the grpc_service resolver). The model id is per-instance
//! (`with_model`); the request shape — adaptive thinking, `effort` (default
//! `max`), prompt-caching beta — is identical across supported models, so
//! switching models changes only the `model` field.
//!
//! What each model rejects, and why this body never trips it (verified
//! against the API reference):
//! - Every model: `budget_tokens` and the sampling parameters — never
//!   sent.
//! - Opus 5: `thinking:disabled` above effort `high`. Opus 5.6, Opus 5.5,
//!   Fable 5.2, Fable 5.1, Fable 5: `thinking:disabled` at any effort.
//!   Thinking is always `adaptive` here.
//! - Opus 5.6, Opus 5.5, Fable 5.2, Fable 5.1: forced `tool_choice` (`any` /
//!   named tool) — the body only ever sends `auto`.
//! - Opus 5.6, Opus 5.5: their API default effort is `medium`, one level
//!   below the other models' `high`. `output_config.effort` is always sent
//!   explicitly, so that default never applies.
//! - Opus 5.6, Opus 5.5, Fable 5.2, Fable 5.1: a replayed thinking block is
//!   bound to an unedited conversation prefix, the thinking blocks before
//!   it included; on Opus 5.6 and Fable 5.2 a broken prefix is a 400 by
//!   default. The tool loop only appends and sends every block back in its
//!   place, an empty and a redacted one too; `/continue` sends a cut turn's
//!   call again as it was, under the system prompt it had
//!   (`sessions::CutTurn`); and thinking blocks never cross user turns. So
//!   it is not met. `cache_control` marks and the effort are no part of
//!   that check.
//!
//! Opus 5.6 sends each block's summary once the reasoning in it has ended.
//! Until then its stream carries thinking events without text, about one a
//! second, which keep the connection's read timeout from running out.
//!
//! Implements `LlmProvider` over the `/v1/messages` streaming endpoint.
//! Internal structure:
//! - [`wire`] — Anthropic-shaped block / message / response types.
//! - [`streaming`] — hand-rolled SSE parser that emits internal
//!   [`wire::AnthropicStreamEvent`]s.
//! - [`conv`] — neutral IR ↔ wire translators.
//! - [`tool_schema`] — Anthropic-specific tool manifest builder.

mod conv;
mod streaming;
mod tool_schema;
mod wire;

use anyhow::Result;
use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use reqwest::Client;
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{error, warn};

#[cfg(test)]
use crate::provider::ProviderKind;
use crate::provider::{
    ApiMessage, AssistantTurn, LlmProvider, LlmRequestOptions, ProviderError, StreamEvent,
    SystemPromptBundle, ToolManifest, ValidationResult,
};
use crate::tools::registry::ToolDescriptor;

/// Default Anthropic model when none is configured. `with_model` overrides
/// it (e.g. `claude-opus-5-5`, `claude-fable-5-1`); the resolver
/// in `grpc_service.rs` picks the active id from env/config.
pub const DEFAULT_MODEL: &str = "claude-opus-5";
const MAX_TOKENS: u32 = 128_000;
/// Default `output_config.effort`. Runtime-tunable via `/effort`
/// (`with_effort`); the full `low..max` range is valid on every
/// supported model (Opus 5.6, Opus 5.5, Opus 5, Opus 4.8, Fable 5.2, Fable 5.1,
/// Fable 5 — and the legacy 4.7).
const DEFAULT_EFFORT: &str = "max";
/// The provider's own host. Every URL is built on the base the provider was
/// given: this one direct, the provider gateway's `{url}/anthropic` through
/// `provider::gateway::base_for` ([`AnthropicProvider::with_base_url`]).
pub(crate) const DIRECT_BASE: &str = "https://api.anthropic.com";
const MESSAGES_PATH: &str = "/v1/messages";
pub(crate) const MODELS_PATH: &str = "/v1/models";
pub(crate) const API_VERSION: &str = "2023-06-01";
const BETA: &str = "prompt-caching-2024-07-31";
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(10);
/// The streaming client, one for each reading of the roots (#36,
/// `crate::net::SharedClient`): bounded connect + per-read idle timeouts
/// only (see the const docs — a total timeout is deliberately absent), and
/// a redirect followed to the same origin only (`crate::net`). The key is a
/// per-request header, so one client serves every instance, and its warm
/// connections outlive the turn. The builder cannot fail on these options.
pub(crate) fn shared_client() -> reqwest::Client {
    static SHARED: crate::net::SharedClient = crate::net::SharedClient::new();
    crate::net::shared_through(&SHARED, |builder| {
        builder
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_IDLE_TIMEOUT)
            .build()
            .expect("a reqwest client with two timeouts and a redirect policy builds")
    })
}

/// TCP + TLS establishment bound for the streaming client.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-read idle timeout for the streaming client. Resets on every byte
/// received; the API emits periodic SSE `ping` events well under this,
/// so a live stream can never trip it — it only unsticks a genuinely
/// dead connection. Do NOT replace with (or add) a total request
/// `.timeout()`: turns legitimately run many minutes at high effort
/// (especially Fable 5), and a total timeout would cut them mid-stream.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Exponential backoff ladder (seconds) for transient-error retries on
/// the initial POST (SDK-parity retryable set: 408/409/429/5xx — incl.
/// 529 overloaded — plus network send errors). Mid-stream errors are
/// never retried: a partial response cannot be recovered. Honors
/// `Retry-After` when present, capped at 60s. Ladder shared with the
/// Gemini provider precedent.
const RETRY_DELAYS_SECS: &[u64] = &[1, 2, 4, 8, 16, 32, 60];
/// Display name paired with [`DEFAULT_MODEL`] for the status bar.
pub const DEFAULT_DISPLAY_NAME: &str = "opus-5";

pub struct AnthropicProvider {
    api_key: String,
    /// API model id sent in the request body (e.g. `claude-opus-5`).
    model: String,
    /// Short display name (e.g. `opus-5`); backs the
    /// `LlmProvider::display_name` accessor, exercised in tests like the
    /// sibling Gemini / OpenAI-compat providers' equivalent field.
    display_name: String,
    /// `output_config.effort` sent in the request body. Defaults to
    /// [`DEFAULT_EFFORT`]; overridden per-instance via [`Self::with_effort`]
    /// from the `/effort`-persisted config value.
    effort: String,
    /// The base every URL is built on: [`DIRECT_BASE`], or the provider
    /// gateway's prefixed base ([`Self::with_base_url`]).
    base_url: String,
    // No client is kept: each request takes `shared_client()`, the client
    // of the roots in force, so an instance that lives across an import of
    // a certificate authority (Learning Mode builds one for its whole loop)
    // trusts it at its next request.
}

impl AnthropicProvider {
    /// Construct with the default model ([`DEFAULT_MODEL`]). Used by
    /// key-validation and tests where the model id is irrelevant.
    pub fn new(api_key: String) -> Self {
        Self::with_model(
            api_key,
            DEFAULT_MODEL.to_string(),
            DEFAULT_DISPLAY_NAME.to_string(),
        )
    }

    /// Construct with an explicit API model id + display name. The request
    /// shape is identical regardless of model — only the `model` field and
    /// the reported `display_name` differ.
    pub fn with_model(api_key: String, model: String, display_name: String) -> Self {
        Self {
            api_key,
            model,
            display_name,
            effort: DEFAULT_EFFORT.to_string(),
            base_url: DIRECT_BASE.to_string(),
        }
    }

    /// Override `output_config.effort` (builder-style, chained after
    /// [`Self::with_model`]). The caller validates the value against the
    /// API allowlist (`low|medium|high|xhigh|max`) — see
    /// `parse_effort_choice` in `grpc_service`.
    pub fn with_effort(mut self, effort: String) -> Self {
        self.effort = effort;
        self
    }

    /// Build every URL on `base` instead of [`DIRECT_BASE`]: the provider
    /// gateway's `{url}/anthropic`, from `provider::gateway::base_for`. A
    /// trailing `/` is dropped so the paths join cleanly.
    pub fn with_base_url(mut self, base: String) -> Self {
        self.base_url = base.trim_end_matches('/').to_string();
        self
    }

    fn messages_url(&self) -> String {
        format!("{}{MESSAGES_PATH}", self.base_url)
    }

    fn models_url(&self) -> String {
        format!("{}{MODELS_PATH}", self.base_url)
    }

    /// Build the `/v1/messages` request body. Pure (no I/O) so the exact
    /// shape is unit-testable per model — the shape is identical across
    /// supported models (see the module doc; legacy 4.7 unchanged); only
    /// `model` and the configured `effort` vary per instance.
    ///
    /// Request body matches the pre-refactor send_message_streaming_with_tools
    /// exactly — same model id, max_tokens, thinking config,
    /// output_config, system-as-content-block-with-cache,
    /// tool_choice: auto, prompt-caching beta header (set by the caller).
    ///
    /// `display: "summarized"` opts the API into emitting human-
    /// readable `thinking_delta` SSE events (translated to
    /// `StreamEvent::ReasoningDelta` for the live panel).
    /// `"omitted"` suppresses those deltas entirely. The API
    /// rejects any other value with 400 invalid_request_error
    /// ("Input should be 'summarized', 'omitted'") — do NOT change
    /// these strings without re-checking against the live API. (A third
    /// value, `"updates"`, exists only behind a beta header this provider
    /// does not send.) On Opus 5.6, Opus 5.5 and the Fable models the notes the
    /// model writes between tool calls arrive as thinking blocks too, so
    /// under `"summarized"` they reach the reasoning panel and under
    /// `"omitted"` they are empty; either way they are never persisted.
    /// Signature round-trip (signed `thinking` block carrying
    /// `signature_delta`) is unaffected by either setting and
    /// still rides via `Block::ProviderOpaque`.
    ///
    /// Every supported model rejects `budget_tokens` and
    /// `temperature`/`top_p`/`top_k` with 400; the Fable models and
    /// Opus 5.6 and 5.5 also reject `thinking:{type:"disabled"}`. This body sends
    /// none of them, and `{type:"adaptive", display:…}` +
    /// `output_config.effort` are valid on each unchanged
    /// (`every_selectable_model_gets_the_same_request_shape`).
    ///
    /// `fallbacks` is never sent, nor the beta header that goes with it: a
    /// turn the model refuses is reported to the operator and is never
    /// served by another model.
    fn request_body(
        &self,
        system_text: &str,
        wire_messages_json: Vec<serde_json::Value>,
        tools: &ToolManifest,
        options: &LlmRequestOptions,
    ) -> serde_json::Value {
        // Empty tool manifest → omit `tools` and `tool_choice` from
        // the request body. Anthropic accepts the request without them
        // (legacy text-only path used this shape for the learning
        // flow).
        let tools_empty = matches!(&tools.wire_json, serde_json::Value::Array(a) if a.is_empty());
        let thinking_display = if options.include_reasoning {
            "summarized"
        } else {
            "omitted"
        };
        let mut body = json!({
            "model": self.model,
            "max_tokens": MAX_TOKENS,
            "thinking": {"type": "adaptive", "display": thinking_display},
            "output_config": {"effort": self.effort},
            "system": [{
                "type": "text",
                "text": system_text,
                "cache_control": cache_mark()
            }],
            "messages": wire_messages_json,
            "stream": true,
        });
        if !tools_empty && let Some(obj) = body.as_object_mut() {
            obj.insert("tools".into(), tools.wire_json.clone());
            obj.insert("tool_choice".into(), json!({"type": "auto"}));
        }
        body
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn display_name(&self) -> &str {
        &self.display_name
    }

    #[cfg(test)]
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    #[cfg(test)]
    fn base_url(&self) -> &str {
        &self.base_url
    }

    // One attempt, no retry: an overloaded API reads as `Unknown`, a
    // network failure as `NetworkError`, and neither as an invalid key.
    async fn validate_key(&self, key: &str) -> ValidationResult {
        if key.is_empty() {
            return ValidationResult::InvalidKey;
        }
        if !key.starts_with("sk-") {
            return ValidationResult::InvalidKey;
        }
        let client = match crate::net::builder().timeout(VALIDATE_TIMEOUT).build() {
            Ok(c) => c,
            Err(_) => return ValidationResult::Unknown,
        };
        let resp = client
            .get(self.models_url())
            .header("x-api-key", key)
            .header("anthropic-version", API_VERSION)
            .send()
            .await;
        match resp {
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
        // Translate neutral IR → Anthropic wire shape.
        let wire_messages = conv::ir_messages_to_wire(messages);
        let wire_messages_json = build_cached_messages(&wire_messages);

        // Body construction lives in `request_body` (pure, unit-tested);
        // see its doc comment for the load-bearing shape notes.
        let body = self.request_body(&system.text, wire_messages_json, tools, &options);

        // Spawn the request + SSE consumer; events flow through an
        // mpsc channel to keep the parser code unchanged. The
        // ReceiverStream + map adapter translates wire events to
        // neutral StreamEvents. The POST goes through `send_with_retry`
        // INSIDE the spawn: terminal failures keep arriving in-stream
        // (`AnthropicStreamEvent::Error`) — the error path every caller
        // is built around — and the caller gets the stream back
        // immediately while any backoff runs.
        let http = shared_client();
        let api_key = self.api_key.clone();
        let url = self.messages_url();

        let (tx, rx) = mpsc::channel::<wire::AnthropicStreamEvent>(128);
        let tx_clone = tx.clone();
        // One line per model call, and the session's reading. The line says
        // how large the request was (`input_tokens`, the whole input) and
        // of what: the part the cache served, the part written to it and
        // the rest, a part Anthropic did not name left out. `system_logs`
        // reads the line; the strip's meter and `/swarm roll auto` the
        // reading, which is the whole input.
        let (session, model) = (system.session_name.clone(), self.model.clone());
        let noted: streaming::InputNoted = Box::new(move |input| {
            let input_tokens = input.total();
            tracing::info!(
                target: "anthropic::usage",
                model = %model,
                session = %session,
                input_tokens,
                uncached_tokens = input.uncached,
                cached_tokens = input.cached,
                cache_write_tokens = input.cache_write,
                "anthropic call input"
            );
            crate::provider::context::note(&session, &model, input_tokens);
        });
        tokio::spawn(async move {
            let exchange = async {
                match send_with_retry(&http, &url, &api_key, &body, RETRY_DELAYS_SECS).await {
                    Ok(response) => {
                        if let Err(e) =
                            streaming::process_sse_stream(response, tx_clone.clone(), noted).await
                        {
                            let said = crate::provider::sse::stream_failure_text(&e);
                            error!("SSE stream error: {}", said);
                            let _ = tx_clone.send(wire::AnthropicStreamEvent::Error(said)).await;
                        }
                    }
                    Err(err) => {
                        let _ = tx_clone
                            .send(wire::AnthropicStreamEvent::Error(err.into_wire_message()))
                            .await;
                    }
                }
            };
            // The turn dropped the stream (the operator's stop): nobody
            // will read what this task sends. Without the watch the request
            // waited out its read bound and the ladder went on posting, and
            // a request that got through was answered, and billed, until
            // the parser's first send found no receiver. Ending the task
            // drops the request, which closes the connection.
            tokio::select! {
                biased;
                () = tx_clone.closed() => {}
                () = exchange => {}
            }
        });

        // Translate wire events → neutral StreamEvents. Capture
        // `include_reasoning` so the closure can suppress thinking-delta
        // emission belt-and-suspenders even if the API returns it
        // (paranoid against operator opt-out being respected only at
        // the request body).
        let include_reasoning = options.include_reasoning;
        let stream = ReceiverStream::new(rx).filter_map(move |ev| {
            let include_reasoning = include_reasoning;
            async move {
                match ev {
                    wire::AnthropicStreamEvent::Token(s) => Some(StreamEvent::TextDelta(s)),
                    wire::AnthropicStreamEvent::ThinkingDelta(s) => {
                        if include_reasoning {
                            Some(StreamEvent::ReasoningDelta(s))
                        } else {
                            None
                        }
                    }
                    wire::AnthropicStreamEvent::Error(s) => Some(StreamEvent::Error(s)),
                    wire::AnthropicStreamEvent::BlockComplete => {
                        Some(StreamEvent::BlockComplete)
                    }
                    wire::AnthropicStreamEvent::Complete { response } => {
                        let outcome = conv::stop_reason_to_outcome(response.stop_reason);
                        let stop_details =
                            response.stop_details.map(conv::wire_stop_details_to_ir);
                        let content = conv::wire_blocks_to_ir(response.content);
                        Some(StreamEvent::Complete(AssistantTurn {
                            content,
                            outcome,
                            stop_details,
                        }))
                    }
                }
            }
        });

        Ok(Box::pin(stream))
    }

    fn build_tool_manifest(&self, descriptors: &[&'static ToolDescriptor]) -> ToolManifest {
        let wire_json = tool_schema::build_tools_snapshot(descriptors);
        ToolManifest { wire_json }
    }
}

/// Stamp `cache_control: ephemeral` on the newest message's last text
/// block (its last block where it has no text, never an empty text), and
/// on the last text block of the operator's message before it.
/// Anthropic writes a cache entry at a breakpoint and at no earlier
/// position, and a request's lookback finds the entry the request before
/// wrote at its own breakpoint, up to 20 positions back. A turn is kept as
/// it was sent (`brain::Message::sent`), so a request's newest message is
/// history the next request repeats word for word: that one reads the
/// conversation from the cache up to it, a tool step's request as much as
/// a turn's first.
///
/// The second breakpoint is for the turn after one that ran tools. Such a
/// turn reads back as its steps (`sessions::steps`): text, tool calls and
/// answers, three positions a round, without the thinking blocks its own
/// requests carried, which are that turn's alone. So no entry those
/// requests wrote matches, and the entry at the turn's first message, the
/// operator's, is more than 20 positions back once the turn ran seven
/// rounds: the lookback would miss it and the whole conversation would be
/// read at full price. Named as a breakpoint, that entry is found wherever
/// it stands, and the turn's steps are written once more. Within a turn it
/// names the turn's own first message, which the lookback finds anyway.
/// With the last tool and the system prompt that is four breakpoints, the
/// most a request takes. Thinking and tool blocks serialize as-is: the API
/// requires verbatim thinking-sequence preservation.
fn build_cached_messages(messages: &[wire::AnthropicWireMessage]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = messages.iter().map(|msg| serde_json::to_value(msg).unwrap_or(json!({}))).collect();
    let Some(newest) = out.len().checked_sub(1) else { return out };
    // The operator's message before the newest: the last earlier one of the
    // user's that holds words (a tool step's answers hold none).
    let before = (0..newest).rev().find(|&i| out[i]["role"] == "user" && last_text_block(&out[i]).is_some());
    if let Some(i) = before
        && let Some(at) = last_text_block(&out[i])
    {
        stamp(&mut out[i], at);
    }
    // Prefer the last text block; fall back to any block. Avoids placing
    // cache_control on a tool_result whenever a text block exists.
    let last = out[newest].get("content").and_then(|c| c.as_array()).map(|content| content.len().saturating_sub(1));
    if let Some(at) = last_text_block_or_empty(&out[newest]).or(last) {
        stamp(&mut out[newest], at);
    }
    out
}

/// Where a message's last text block with words stands.
fn last_text_block(message: &serde_json::Value) -> Option<usize> {
    last_text_block_or_empty(message).filter(|&at| message["content"][at]["text"].as_str().is_some_and(|text| !text.is_empty()))
}

/// Where a message's last text block stands, words or none.
fn last_text_block_or_empty(message: &serde_json::Value) -> Option<usize> {
    message.get("content")?.as_array()?.iter().rposition(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
}

/// Put the breakpoint on a message's block; never on an empty text block,
/// which Anthropic rejects it on (an empty assistant turn can happen when
/// the model ends silently).
fn stamp(message: &mut serde_json::Value, at: usize) {
    let Some(obj) = message.get_mut("content").and_then(|c| c.as_array_mut()).and_then(|content| content.get_mut(at)).and_then(|block| block.as_object_mut()) else {
        return;
    };
    let is_empty_text = obj.get("type").and_then(|t| t.as_str()) == Some("text") && obj.get("text").and_then(|t| t.as_str()).is_some_and(str::is_empty);
    if !is_empty_text {
        obj.insert("cache_control".into(), cache_mark());
    }
}

/// How long an entry the cache breakpoints write lives. Anthropic's own
/// default is five minutes; one hour is `"ttl": "1h"` on the mark, with no
/// beta header of its own. The lifetime is counted from the start of the
/// last request that wrote or read the entry, the time its reply took
/// included, so the default lapses in a pause of five minutes and under a
/// reply that thinks for longer; the next request then writes the
/// conversation whole again. An entry that lives an hour is written at
/// twice the input price where the default is written at 1.25 times, and
/// both are read at a fraction of it (William's decision, 2026-12-26;
/// Anthropic's "Prompt caching" page as read that day).
pub(crate) const CACHE_LIFETIME: &str = "1h";

/// The mark of a cache breakpoint. Every mark of a request carries the
/// same lifetime: Anthropic takes a longer-lived entry only before the
/// shorter-lived ones, in the order tools, system, messages.
pub(crate) fn cache_mark() -> serde_json::Value {
    json!({"type": "ephemeral", "ttl": CACHE_LIFETIME})
}

/// Terminal failure from [`send_with_retry`]. Private — it exists only
/// to be formatted into the in-stream [`wire::AnthropicStreamEvent::Error`]
/// string via [`Self::into_wire_message`]; it never crosses the
/// provider trait boundary.
#[derive(Debug)]
enum SendError {
    /// Non-2xx response: either non-retryable (`attempts == 1`) or
    /// retryable after exhausting the ladder. Status and body come from
    /// the SAME (last) response — tracked as one value so a mixed
    /// failure sequence can never pair a stale status with a later
    /// network-error message.
    Http {
        status: u16,
        body: String,
        attempts: usize,
    },
    /// reqwest send error (connect/write failure) on the last attempt.
    Network { msg: String, attempts: usize },
}

impl SendError {
    /// Render for the in-stream error event. Keeps the historical
    /// `"API error {status}: {body}"` family recognizable — and
    /// byte-identical to the pre-retry format when only one attempt was
    /// made (non-retryable status / lone network failure).
    fn into_wire_message(self) -> String {
        match self {
            Self::Http {
                status,
                body,
                attempts: 1,
            } => format!("API error {}: {}", status, body),
            Self::Http {
                status,
                body,
                attempts,
            } => format!("API error {} after {} attempts: {}", status, attempts, body),
            Self::Network { msg, attempts: 1 } => msg,
            Self::Network { msg, attempts } => {
                format!("network error after {} attempts: {}", attempts, msg)
            }
        }
    }
}

/// SDK-parity retryable set: 408 Request Timeout, 409 Conflict, 429
/// rate limit, and all 5xx (incl. 529 overloaded) — what Anthropic's
/// official clients retry.
fn is_retryable_status(code: u16) -> bool {
    matches!(code, 408 | 409 | 429) || (500..=599).contains(&code)
}

/// Parse an integer-seconds `Retry-After` value, capped at 60s. The
/// HTTP-date form parses as `None` — the ladder alone paces the retry.
fn parse_retry_after_secs(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().map(|s| s.min(60))
}

/// POST `body` to `url`, retrying transient failures with the `delays`
/// backoff ladder ([`RETRY_DELAYS_SECS`] in production; tests pass
/// zeros). Mirrors the Gemini provider's helper: the sleep precedes
/// each retry attempt, a `Retry-After` (capped 60s) sleeps additively
/// on top of the next ladder step, and a retryable response's headers
/// are read before `text()` consumes it. Returns the first 2xx response
/// untouched — the SSE stream is consumed by the caller and is never
/// retried here (see [`RETRY_DELAYS_SECS`]).
async fn send_with_retry(
    http: &Client,
    url: &str,
    api_key: &str,
    body: &serde_json::Value,
    delays: &[u64],
) -> Result<reqwest::Response, SendError> {
    // Placeholder is unreachable: the iterator below always yields the
    // first (delay-0) attempt, and every arm either returns or
    // overwrites `last_err`.
    let mut last_err = SendError::Network {
        msg: "no attempts made".to_string(),
        attempts: 0,
    };

    for (attempt, delay_secs) in std::iter::once(0).chain(delays.iter().copied()).enumerate() {
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        }

        // RequestBuilder is consumed by `.send()` — rebuild the full
        // request each attempt (the in-crate pattern; the body bytes
        // are identical across attempts, so no prompt-cache impact).
        let send_result = http
            .post(url)
            .header("x-api-key", api_key)
            .header("anthropic-version", API_VERSION)
            .header("anthropic-beta", BETA)
            .header("content-type", "application/json")
            .json(body)
            .send()
            .await;

        match send_result {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                let code = status.as_u16();
                // Read Retry-After BEFORE text() consumes the response.
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after_secs);
                let body_text = crate::net::error_body(resp).await;
                if !is_retryable_status(code) {
                    return Err(SendError::Http {
                        status: code,
                        body: body_text,
                        attempts: attempt + 1,
                    });
                }
                last_err = SendError::Http {
                    status: code,
                    body: body_text,
                    attempts: attempt + 1,
                };
                warn!(
                    target: "anthropic::http",
                    attempt = attempt + 1,
                    status = code,
                    retry_after_secs = retry_after,
                    "retryable Anthropic error; backing off"
                );
                if let Some(secs) = retry_after {
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
            }
            Err(e) => {
                let said = crate::provider::gateway::no_answer(url, e);
                warn!(target: "anthropic::http", attempt = attempt + 1, "network error: {said}");
                last_err = SendError::Network {
                    msg: said,
                    attempts: attempt + 1,
                };
            }
        }
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ir::Block;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn new_defaults_to_opus_5() {
        let p = AnthropicProvider::new(String::new());
        assert_eq!(p.model, "claude-opus-5");
        assert_eq!(p.display_name(), "opus-5");
        assert_eq!(p.effort, "max");
    }

    #[test]
    fn with_model_sets_legacy_opus_4_7() {
        // Legacy persisted instances still construct providers with the
        // retired ids — with_model must pass any id through untouched.
        let p = AnthropicProvider::with_model(
            String::new(),
            "claude-opus-4-7".to_string(),
            "opus-4.7".to_string(),
        );
        assert_eq!(p.model, "claude-opus-4-7");
        assert_eq!(p.display_name(), "opus-4.7");
    }

    #[test]
    fn the_messages_and_models_urls_follow_the_base() {
        let direct = AnthropicProvider::new(String::new());
        assert_eq!(direct.messages_url(), "https://api.anthropic.com/v1/messages");
        assert_eq!(direct.models_url(), "https://api.anthropic.com/v1/models");
        let routed =
            AnthropicProvider::new(String::new()).with_base_url("http://gw:4000/anthropic/".into());
        assert_eq!(routed.messages_url(), "http://gw:4000/anthropic/v1/messages");
        assert_eq!(routed.models_url(), "http://gw:4000/anthropic/v1/models");
        assert_eq!(routed.base_url(), "http://gw:4000/anthropic");
    }

    #[tokio::test]
    async fn validate_key_asks_the_models_path_on_the_base_it_was_built_with() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/models"))
            .and(header("x-api-key", "sk-test"))
            .and(header("anthropic-version", API_VERSION))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let p = AnthropicProvider::new(String::new())
            .with_base_url(format!("{}/anthropic", server.uri()));
        assert_eq!(p.validate_key("sk-test").await, ValidationResult::Valid);
    }

    /// The operator's stop drops the stream while the request waits for
    /// its answer, and the request ends with it: the server reads the end
    /// of the connection. Before, the task held the request for the read
    /// bound and then went through its retries with nobody listening. The
    /// deadline is one no loaded machine reaches when the request ends.
    #[tokio::test]
    async fn a_dropped_stream_ends_the_request_that_was_waiting() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let base = format!("http://{}", listener.local_addr().expect("its address"));
        let (asked_tx, asked_rx) = tokio::sync::oneshot::channel::<()>();
        // A server that reads the request, answers nothing and waits for
        // the client to go.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("the request's connection");
            let mut buf = vec![0u8; 64 * 1024];
            let mut asked = Some(asked_tx);
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if let Some(tx) = asked.take() {
                            let _ = tx.send(());
                        }
                    }
                }
            }
        });

        let provider = AnthropicProvider::new("k".into()).with_base_url(base);
        let system = SystemPromptBundle { text: "s".into(), session_name: "main".into() };
        let tools = ToolManifest { wire_json: json!([]) };
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("hi")], &system, &tools, LlmRequestOptions::default())
            .await
            .expect("the stream is handed back while the request is on its way");
        asked_rx.await.expect("the request reached the server");
        drop(stream);
        tokio::time::timeout(std::time::Duration::from_secs(120), server)
            .await
            .expect("the request ends when its stream is dropped")
            .expect("the server task");
    }

    #[test]
    fn with_model_sets_fable_5() {
        let p = AnthropicProvider::with_model(
            String::new(),
            "claude-fable-5".to_string(),
            "fable-5".to_string(),
        );
        assert_eq!(p.model, "claude-fable-5");
        assert_eq!(p.display_name(), "fable-5");
    }

    /// The guard for the whole line-up, driven by the list `/model`
    /// accepts, so a model added there is covered here without an edit.
    /// Every body must carry what Opus 5.6, Opus 5.5, Fable 5.2 and Fable 5.1
    /// enforce — adaptive thinking, an EXPLICIT effort (the API default of
    /// the two Opus models is `medium`; omitting the field would run them a
    /// level lower than every other model), `auto` tool choice — and nothing
    /// any model rejects.
    #[test]
    fn every_selectable_model_gets_the_same_request_shape() {
        use crate::grpc_service::{parse_anthropic_model_choice, ANTHROPIC_MODEL_CHOICES};

        let tools = ToolManifest {
            wire_json: json!([{"name": "time", "description": "d", "input_schema": {}}]),
        };
        let mut reference: Option<serde_json::Value> = None;
        for choice in ANTHROPIC_MODEL_CHOICES {
            let (id, display) = parse_anthropic_model_choice(choice).expect("listed choice parses");
            let p = AnthropicProvider::with_model(
                String::new(),
                id.to_string(),
                display.to_string(),
            );
            assert_eq!(p.display_name(), display);

            let mut body = p.request_body(
                "sys",
                vec![json!({"role": "user"})],
                &tools,
                &LlmRequestOptions { include_reasoning: true },
            );
            assert_eq!(body["model"], id);
            assert_eq!(body["thinking"]["type"], "adaptive", "{id}");
            assert_eq!(body["thinking"]["display"], "summarized", "{id}");
            assert!(body["thinking"].get("budget_tokens").is_none(), "{id}");
            assert_eq!(body["output_config"]["effort"], DEFAULT_EFFORT, "{id}");
            assert_eq!(body["tool_choice"], json!({"type": "auto"}), "{id}");
            assert_eq!(body["max_tokens"], MAX_TOKENS, "{id}");
            for forbidden in ["temperature", "top_p", "top_k", "fallbacks"] {
                assert!(body.get(forbidden).is_none(), "{id}: {forbidden} must be absent");
            }
            // No prefill: the last message is never an assistant turn.
            let last = body["messages"].as_array().and_then(|m| m.last()).cloned();
            assert_eq!(last.unwrap()["role"], "user", "{id}");

            // Identical to every other model once the id is normalized.
            body["model"] = json!("<model>");
            match &reference {
                Some(r) => assert_eq!(&body, r, "{id}: request shape diverged"),
                None => reference = Some(body),
            }

            // Reasoning off → "omitted"; no tools → no tool_choice at all.
            let bare = p.request_body(
                "sys",
                vec![],
                &empty_manifest(),
                &LlmRequestOptions { include_reasoning: false },
            );
            assert_eq!(bare["thinking"]["type"], "adaptive", "{id}");
            assert_eq!(bare["thinking"]["display"], "omitted", "{id}");
            assert!(bare.get("tools").is_none(), "{id}");
            assert!(bare.get("tool_choice").is_none(), "{id}");
        }
    }

    // ===========================================================
    // send_with_retry — transient-error backoff (wiremock; zero-delay
    // ladders so the suite never sleeps)

    #[test]
    fn is_retryable_status_matches_sdk_set() {
        for code in [408u16, 409, 429, 500, 502, 503, 529, 599] {
            assert!(is_retryable_status(code), "{code} should be retryable");
        }
        for code in [400u16, 401, 403, 404, 413, 422] {
            assert!(!is_retryable_status(code), "{code} should not be retryable");
        }
    }

    #[test]
    fn parse_retry_after_secs_parses_and_caps() {
        assert_eq!(parse_retry_after_secs("5"), Some(5));
        assert_eq!(parse_retry_after_secs("0"), Some(0));
        assert_eq!(parse_retry_after_secs(" 7 "), Some(7));
        assert_eq!(parse_retry_after_secs("120"), Some(60)); // capped
        assert_eq!(parse_retry_after_secs(""), None);
        assert_eq!(parse_retry_after_secs("-1"), None);
        // HTTP-date form falls back to the ladder alone.
        assert_eq!(
            parse_retry_after_secs("Wed, 21 Oct 2026 07:28:00 GMT"),
            None
        );
    }

    #[test]
    fn send_error_wire_message_formats() {
        // attempts == 1 stays byte-identical to the pre-retry formats.
        let single_http = SendError::Http {
            status: 400,
            body: "bad".into(),
            attempts: 1,
        };
        assert_eq!(single_http.into_wire_message(), "API error 400: bad");
        let single_net = SendError::Network {
            msg: "connection refused".into(),
            attempts: 1,
        };
        assert_eq!(single_net.into_wire_message(), "connection refused");
        // Exhausted ladders carry the attempt count.
        let multi_http = SendError::Http {
            status: 529,
            body: "overloaded".into(),
            attempts: 8,
        };
        assert_eq!(
            multi_http.into_wire_message(),
            "API error 529 after 8 attempts: overloaded"
        );
        let multi_net = SendError::Network {
            msg: "timed out".into(),
            attempts: 3,
        };
        assert_eq!(
            multi_net.into_wire_message(),
            "network error after 3 attempts: timed out"
        );
    }

    #[tokio::test]
    async fn send_with_retry_recovers_after_529s() {
        // Two 529s, then a 200 that requires the auth/version/beta
        // headers — proving the per-attempt rebuild carries the full
        // header set. The expired first mock falls through to the
        // second (wiremock mount-order sequencing).
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(529).set_body_string("overloaded"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "k"))
            .and(header("anthropic-version", API_VERSION))
            .and(header("anthropic-beta", BETA))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/v1/messages", server.uri());
        let resp = send_with_retry(&Client::new(), &url, "k", &json!({"m": 1}), &[0, 0, 0])
            .await
            .expect("expected recovery on the third attempt");
        assert_eq!(resp.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn send_with_retry_exhaustion_returns_last_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(529).set_body_string("overloaded"))
            .expect(3)
            .mount(&server)
            .await;
        let url = format!("{}/v1/messages", server.uri());
        let err = send_with_retry(&Client::new(), &url, "k", &json!({}), &[0, 0])
            .await
            .expect_err("expected exhaustion");
        match &err {
            SendError::Http {
                status,
                body,
                attempts,
            } => {
                assert_eq!(*status, 529);
                assert_eq!(*attempts, 3);
                assert!(body.contains("overloaded"));
            }
            other => panic!("expected Http, got {other:?}"),
        }
        assert_eq!(
            err.into_wire_message(),
            "API error 529 after 3 attempts: overloaded"
        );
    }

    #[tokio::test]
    async fn send_with_retry_400_fails_after_single_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .expect(1)
            .mount(&server)
            .await;
        let url = format!("{}/v1/messages", server.uri());
        let err = send_with_retry(&Client::new(), &url, "k", &json!({}), &[0, 0])
            .await
            .expect_err("expected immediate failure");
        // Byte-identical to the pre-retry error format.
        assert_eq!(err.into_wire_message(), "API error 400: bad request");
    }

    #[tokio::test]
    async fn send_with_retry_network_error_exhausts() {
        // Port 1 is never listening — connection refused on every
        // attempt, no server involved.
        let err = send_with_retry(
            &Client::new(),
            "http://127.0.0.1:1/v1/messages",
            "k",
            &json!({}),
            &[0],
        )
        .await
        .expect_err("expected network failure");
        match &err {
            SendError::Network { attempts, .. } => assert_eq!(*attempts, 2),
            other => panic!("expected Network, got {other:?}"),
        }
        // Whom it was sent to and the cause, without reqwest's own line and
        // the rest of the URL: with a gateway on, that says which is down.
        let said = err.into_wire_message();
        assert!(said.starts_with("network error after 2 attempts: could not connect to 127.0.0.1:1: ") && said.contains("Connection refused"), "{said}");
        assert!(!said.contains("error sending request") && !said.contains("http"), "{said}");
    }

    fn empty_manifest() -> ToolManifest {
        ToolManifest {
            wire_json: json!([]),
        }
    }

    /// The request shape must be byte-identical across supported models
    /// (only `model` differs) and must never contain the fields Fable 5
    /// rejects with 400 (`temperature`/`top_p`/`top_k`, `budget_tokens`,
    /// `thinking.type: disabled`).
    #[test]
    fn fable_5_request_body_shape_matches_opus() {
        let opts = LlmRequestOptions {
            include_reasoning: true,
        };
        let tools = ToolManifest {
            wire_json: json!([{"name": "time", "description": "d", "input_schema": {}}]),
        };
        let fable = AnthropicProvider::with_model(
            String::new(),
            "claude-fable-5".to_string(),
            "fable-5".to_string(),
        );
        let body = fable.request_body("sys", vec![json!({"role": "user"})], &tools, &opts);

        assert_eq!(body["model"], "claude-fable-5");
        assert_eq!(body["max_tokens"], MAX_TOKENS);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["output_config"]["effort"], "max");
        assert_eq!(body["stream"], true);
        assert_eq!(body["tool_choice"]["type"], "auto");
        for forbidden in ["temperature", "top_p", "top_k", "fallbacks"] {
            assert!(body.get(forbidden).is_none(), "{forbidden} must be absent");
        }
        assert!(body["thinking"].get("budget_tokens").is_none());

        // Same shape as an Opus instance modulo the model id.
        let opus = AnthropicProvider::with_model(
            String::new(),
            "claude-opus-5".to_string(),
            "opus-5".to_string(),
        );
        let mut opus_body =
            opus.request_body("sys", vec![json!({"role": "user"})], &tools, &opts);
        opus_body["model"] = json!("claude-fable-5");
        assert_eq!(body, opus_body);

        // display gating: include_reasoning=false → "omitted"; empty
        // manifest → tools/tool_choice omitted entirely.
        let body = fable.request_body(
            "sys",
            vec![],
            &empty_manifest(),
            &LlmRequestOptions {
                include_reasoning: false,
            },
        );
        assert_eq!(body["thinking"]["display"], "omitted");
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn request_body_carries_configured_effort() {
        let p = AnthropicProvider::new(String::new()).with_effort("high".to_string());
        let body = p.request_body(
            "sys",
            vec![],
            &empty_manifest(),
            &LlmRequestOptions {
                include_reasoning: true,
            },
        );
        assert_eq!(body["output_config"]["effort"], "high");
    }

    /// Every cache breakpoint of a request carries the same mark, an entry
    /// that lives one hour: the last tool's, the system prompt's and the
    /// two among the messages. Anthropic takes a longer-lived entry only
    /// before the shorter-lived ones: a mark without the lifetime earlier
    /// in the request than one that has it breaks that order, and one
    /// later is written at the five-minute price and lost in a pause.
    #[test]
    fn every_cache_breakpoint_of_a_request_lives_one_hour() {
        fn marks(value: &serde_json::Value, found: &mut Vec<serde_json::Value>) {
            match value {
                serde_json::Value::Object(fields) => {
                    for (key, inner) in fields {
                        if key == "cache_control" {
                            found.push(inner.clone());
                        } else {
                            marks(inner, found);
                        }
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|item| marks(item, found)),
                _ => {}
            }
        }
        let descriptors: Vec<&'static crate::tools::registry::ToolDescriptor> = crate::tools::registry::all_descriptors().collect();
        let p = AnthropicProvider::new(String::new());
        let tools = p.build_tool_manifest(&descriptors);
        let said = vec![ApiMessage::user_text("an earlier question"), ApiMessage::assistant_blocks(vec![Block::Text("an earlier answer".into())]), ApiMessage::user_text("the newest question")];
        let messages = build_cached_messages(&conv::ir_messages_to_wire(&said));
        let body = p.request_body("the system prompt", messages, &tools, &LlmRequestOptions { include_reasoning: true });

        let mut found = Vec::new();
        marks(&body, &mut found);
        assert_eq!(found.len(), 4, "the last tool, the system prompt, the operator's message before the newest, the newest: {found:?}");
        for mark in &found {
            assert_eq!(mark, &json!({"type": "ephemeral", "ttl": "1h"}), "{found:?}");
        }
        assert_eq!((cache_mark(), CACHE_LIFETIME), (json!({"type": "ephemeral", "ttl": "1h"}), "1h"));
        // Where each stands.
        assert_eq!(body["tools"].as_array().unwrap().last().unwrap()["cache_control"]["ttl"], "1h");
        assert_eq!(body["system"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(body["messages"][0]["content"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(body["messages"][2]["content"][0]["cache_control"]["ttl"], "1h");
    }

    /// The request's newest message carries a breakpoint on its last text
    /// block: the turns are kept as they were sent, so the next request
    /// repeats it word for word and its lookback finds the entry written
    /// there. A tool step's newest message, its results alone, carries it
    /// on its last block. The operator's message before the newest carries
    /// the messages' other breakpoint
    /// (`the_operators_message_before_the_newest_carries_a_breakpoint`);
    /// the thinking and every other message carry none.
    #[test]
    fn the_newest_messages_last_text_block_carries_the_breakpoint() {
        let msgs = vec![
            ApiMessage::user_text("first"),
            ApiMessage::assistant_blocks(vec![
                Block::ProviderOpaque(json!({
                    "type": "thinking",
                    "thinking": "",
                    "signature": "sig"
                })),
                Block::Text("hello".into()),
            ]),
            ApiMessage::user_text("second"),
        ];
        let wire = conv::ir_messages_to_wire(&msgs);
        let out = build_cached_messages(&wire);
        let assistant_content = out[1]["content"].as_array().unwrap();
        assert_eq!(assistant_content.len(), 2);
        assert_eq!(assistant_content[0]["type"], "thinking");
        assert!(assistant_content.iter().all(|block| block.get("cache_control").is_none()), "the assistant's message carries none");
        assert_eq!(out[2]["content"][0]["type"], "text");
        assert_eq!(out[2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(out[0]["content"][0]["cache_control"]["type"], "ephemeral", "the operator's message before the newest");
        let marked = out.iter().flat_map(|message| message["content"].as_array().cloned().unwrap_or_default()).filter(|block| block.get("cache_control").is_some()).count();
        assert_eq!(marked, 2, "two breakpoints among the messages");

        // A tool step: the newest message holds the results alone.
        let step = vec![
            ApiMessage::user_text("first"),
            ApiMessage::assistant_blocks(vec![Block::ToolCall { id: "toolu_1".into(), name: "calculate".into(), args: json!({"expression": "1+1"}), provider_opaque: None }]),
            ApiMessage::User { content: vec![Block::ToolResult { call_id: "toolu_1".into(), content: "2".into(), is_error: false, images: Vec::new() }] },
        ];
        let out = build_cached_messages(&conv::ir_messages_to_wire(&step));
        let results = out[2]["content"].as_array().unwrap();
        assert_eq!(results.last().unwrap()["cache_control"]["type"], "ephemeral", "{results:?}");
        assert!(out[1]["content"][0].get("cache_control").is_none());
        assert_eq!(out[0]["content"][0]["cache_control"]["type"], "ephemeral", "the turn's own first message, within the turn");
    }

    /// The operator's message before the newest one carries a breakpoint
    /// of its own. After a turn of many tool rounds, read back as its
    /// steps, that message is more than 20 positions before the newest
    /// (three a round: the text, the calls, the answers), where the
    /// lookback from the newest no longer reaches the entry the turn's
    /// first request wrote: without the breakpoint the whole conversation
    /// was read at full price. The steps' own messages carry none, a
    /// conversation of one message has one breakpoint, and a request never
    /// carries more than two among its messages (four in all, with the
    /// last tool and the system prompt: the most Anthropic takes).
    #[test]
    fn the_operators_message_before_the_newest_carries_a_breakpoint() {
        let mut msgs = vec![ApiMessage::user_text("zero"), ApiMessage::assistant_blocks(vec![Block::Text("Noted.".into())]), ApiMessage::user_text("first")];
        for round in 0..9 {
            let id = format!("toolu_{round}");
            msgs.push(ApiMessage::assistant_blocks(vec![
                Block::Text(format!("Round {round}.")),
                Block::ToolCall { id: id.clone(), name: "calculate".into(), args: json!({"expression": "1+1"}), provider_opaque: None },
            ]));
            msgs.push(ApiMessage::User { content: vec![Block::ToolResult { call_id: id, content: "2".into(), is_error: false, images: Vec::new() }] });
        }
        msgs.push(ApiMessage::assistant_blocks(vec![Block::Text("Nine rounds, all 2.".into())]));
        msgs.push(ApiMessage::user_text("second"));
        let out = build_cached_messages(&conv::ir_messages_to_wire(&msgs));
        let marked: Vec<(usize, usize)> = out
            .iter()
            .enumerate()
            .flat_map(|(m, message)| message["content"].as_array().unwrap().iter().enumerate().filter(|(_, block)| block.get("cache_control").is_some()).map(move |(b, _)| (m, b)).collect::<Vec<_>>())
            .collect();
        assert_eq!(marked, [(2, 0), (out.len() - 1, 0)], "the operator's message before the newest, and the newest");
        assert_eq!(out[2]["content"][0]["text"], json!("first"));
        let between: usize = out[3..out.len() - 1].iter().map(|message| message["content"].as_array().unwrap().len()).sum();
        assert!(between > 20, "the turn between them is past the lookback: {between} blocks");

        let alone = build_cached_messages(&conv::ir_messages_to_wire(&[ApiMessage::user_text("only")]));
        assert_eq!(alone[0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(alone.len(), 1);
        assert!(build_cached_messages(&[]).is_empty());
    }

    #[test]
    fn validate_key_rejects_empty_and_non_sk_prefix() {
        let p = AnthropicProvider::new(String::new());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            assert_eq!(p.validate_key("").await, ValidationResult::InvalidKey);
            assert_eq!(p.validate_key("not-sk-shape").await, ValidationResult::InvalidKey);
        });
    }
}
