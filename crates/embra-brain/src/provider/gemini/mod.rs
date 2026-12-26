//! Gemini provider: `gemini-3.1-pro-preview` (the default) and
//! `gemini-4-carbon`, via the public Generative Language API.
//!
//! Submodules:
//! - [`wire`] — Gemini-shaped request / response types.
//! - [`tool_schema`] — translator from registry descriptors to
//!   Gemini's OpenAPI-3.0 subset.
//! - [`streaming`] — SSE parser (wire → neutral StreamEvent stream).
//! - [`conv`] — neutral IR → Gemini wire converter.
//! - `cache` (Stage 6) — explicit Context Cache lifecycle manager, for
//!   the models that take it ([`explicit_cache_supported`]).

pub mod cache;
mod conv;
pub mod streaming;
pub mod tool_schema;
pub mod wire;

use async_trait::async_trait;
use futures::stream::BoxStream;
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{error, info, warn};

use crate::db::WardsonDbClient;
#[cfg(test)]
use crate::provider::ProviderKind;
use crate::provider::{
    ApiMessage, LlmProvider, LlmRequestOptions, ProviderError, StreamEvent, SystemPromptBundle,
    ToolManifest, ValidationResult,
};
use crate::tools::registry::ToolDescriptor;

use cache::GeminiCacheManager;

use wire::{
    GeminiContent, GeminiFunctionCallingConfig, GeminiGenerateRequest, GeminiGenerationConfig,
    GeminiSystemInstruction, GeminiSystemPart, GeminiThinkingConfig, GeminiToolConfig,
};

/// The Gemini chat model an instance runs unless the operator picks
/// another, and the name it is shown under.
pub const DEFAULT_MODEL: &str = "gemini-3.1-pro-preview";
pub const DEFAULT_DISPLAY_NAME: &str = "gemini-3.1-pro";
/// Gemini 4 Carbon: selectable, not the default. Its id is its alias.
/// Google retired Gemini 4 Argon to it: requests that name Argon are
/// answered by Carbon, and a choice that names Argon takes Carbon here
/// (`parse_gemini_model_choice`).
pub const CARBON_MODEL: &str = "gemini-4-carbon";
/// The provider's own host. Every URL is built on the base the provider was
/// given (this one direct, the provider gateway's `{url}/gemini` through
/// `provider::gateway::base_for`, [`GeminiProvider::with_base_url`]) and
/// [`V1BETA`].
pub(crate) const DIRECT_BASE: &str = "https://generativelanguage.googleapis.com";
pub(crate) const V1BETA: &str = "/v1beta";
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(10);

/// 64,000 output tokens: under the 65,536 that a synchronous request of
/// Gemini 3.1 Pro or Gemini 4 Carbon may produce (Carbon's longer output
/// needs its long-decode mode, which embraOS does not use).
/// `thinking_level` is `high` unless the operator lowers it via
/// `/effort` (mapped by [`thinking_level_for`]). Thinking cannot be
/// disabled.
const MAX_OUTPUT_TOKENS: u32 = 64_000;
pub(crate) const THINKING_LEVEL: &str = "high";

/// Map the canonical embraOS effort ladder (`low|medium|high|xhigh|max`)
/// onto Gemini's `thinkingLevel` (`low|medium|high` on 3.1 Pro and on
/// 4 Carbon, which also requires the field; thinking cannot be
/// disabled). `xhigh`/`max` have no Gemini equivalent above `high`, so
/// they clamp to it; anything unrecognized is the default.
pub(crate) fn thinking_level_for(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "low" => "low",
        "medium" => "medium",
        _ => THINKING_LEVEL,
    }
}

/// The name a Gemini model id is shown under: the default's short form,
/// and any other id as itself (`gemini-4-carbon`, the customtools id).
pub fn display_name_for(model_id: &str) -> String {
    if model_id == DEFAULT_MODEL {
        DEFAULT_DISPLAY_NAME.to_string()
    } else {
        model_id.to_string()
    }
}

/// Whether a model takes the explicit context cache (`cachedContents`).
/// Google: it "can be manually enabled on Gemini 3 and 2.5 models", and
/// that "all Gemini 4 models support implicit caching only".
/// Every other id, `*-latest` aliases included, relies on the implicit
/// caching all models have.
pub(crate) fn explicit_cache_supported(model_id: &str) -> bool {
    ["gemini-3.", "gemini-3-", "gemini-2.5-"]
        .iter()
        .any(|family| model_id.starts_with(family))
}

/// A manifest with nothing to declare: `[]`, or the wrapper with an
/// empty `functionDeclarations` list that `build_tool_manifest(&[])`
/// gives Learning Mode. A request built from one carries no `tools` and
/// no `toolConfig`.
fn declares_no_tools(wire_json: &serde_json::Value) -> bool {
    match wire_json {
        serde_json::Value::Array(entries) => entries.iter().all(|entry| {
            entry
                .get("functionDeclarations")
                .and_then(|d| d.as_array())
                .is_some_and(|d| d.is_empty())
        }),
        _ => false,
    }
}

/// Exponential backoff ladder (seconds) for 429 / 5xx retries on the
/// initial request. Mid-stream errors are not retried — a partial
/// response cannot be recovered. Honors `Retry-After` if the server
/// sent one.
const RETRY_DELAYS_SECS: &[u64] = &[1, 2, 4, 8, 16, 32, 60];

pub struct GeminiProvider {
    api_key: String,
    // No client is kept: each request takes `crate::net::shared()`, the
    // client of the roots in force (see `AnthropicProvider`).
    model_id: String,
    display_name: String,
    /// The base every URL is built on: [`DIRECT_BASE`], or the provider
    /// gateway's prefixed base ([`Self::with_base_url`]).
    base_url: String,
    /// `thinkingLevel` sent on every request (see [`thinking_level_for`]).
    thinking_level: String,
    /// Optional context-cache lifecycle manager. `None` when the
    /// builder passed no WardSONDB handle, or when the model takes no
    /// explicit cache ([`explicit_cache_supported`]); every request
    /// then carries the system prompt and the tools, which Google's
    /// implicit caching may still serve.
    cache: Option<Arc<GeminiCacheManager>>,
}

impl GeminiProvider {
    pub fn new(api_key: String) -> Self {
        Self::with_model(api_key, DEFAULT_MODEL.to_string())
    }

    /// Construct with a model id: the default, `gemini-4-carbon`, or an
    /// id set by hand, such as `gemini-3.1-pro-preview-customtools`
    /// (spec D8: the default ignoring custom tools).
    pub fn with_model(api_key: String, model_id: String) -> Self {
        let display_name = display_name_for(&model_id);
        Self {
            api_key,
            model_id,
            display_name,
            base_url: DIRECT_BASE.to_string(),
            thinking_level: THINKING_LEVEL.to_string(),
            cache: None,
        }
    }

    /// Build every URL on `base` instead of [`DIRECT_BASE`]: the provider
    /// gateway's `{url}/gemini`, from `provider::gateway::base_for`. Call it
    /// before [`Self::with_cache`], which builds the cache manager on the
    /// base in hand. A trailing `/` is dropped so the paths join cleanly.
    pub fn with_base_url(mut self, base: String) -> Self {
        self.base_url = base.trim_end_matches('/').to_string();
        self
    }

    /// Operator effort posture from `/effort` (canonical embraOS ladder);
    /// `None` keeps Gemini's default `high`. The context cache is
    /// unaffected — `thinkingLevel` rides `generationConfig` per request,
    /// never the cached content.
    pub fn with_effort(mut self, level: Option<String>) -> Self {
        self.thinking_level = level
            .as_deref()
            .map(thinking_level_for)
            .unwrap_or(THINKING_LEVEL)
            .to_string();
        self
    }

    /// Attach a Context Cache lifecycle manager when the model takes the
    /// explicit cache ([`explicit_cache_supported`]); any other model
    /// gets none. The turn and learning builders call this when the
    /// WardSONDB handle is available. Idempotent — replaces any
    /// existing cache.
    pub fn with_cache(mut self, db: Arc<WardsonDbClient>) -> Self {
        self.cache = explicit_cache_supported(&self.model_id).then(|| {
            Arc::new(GeminiCacheManager::new(
                self.api_key.clone(),
                db,
                self.model_id.clone(),
                self.base_url.clone(),
            ))
        });
        self
    }

    fn stream_url(&self) -> String {
        format!(
            "{}{V1BETA}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model_id
        )
    }

    fn models_url(&self) -> String {
        format!("{}{V1BETA}/models", self.base_url)
    }
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    fn display_name(&self) -> &str {
        &self.display_name
    }

    #[cfg(test)]
    fn kind(&self) -> ProviderKind {
        ProviderKind::Gemini
    }

    #[cfg(test)]
    fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn validate_key(&self, key: &str) -> ValidationResult {
        if key.is_empty() {
            return ValidationResult::InvalidKey;
        }
        let client = match crate::net::builder().timeout(VALIDATE_TIMEOUT).build() {
            Ok(c) => c,
            Err(_) => return ValidationResult::Unknown,
        };
        let resp = client
            .get(self.models_url())
            .header("x-goog-api-key", key)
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
        // Translate neutral IR → Gemini wire shape.
        let contents = conv::ir_messages_to_wire(messages);

        // Tools manifest is `[{functionDeclarations: [...]}]` from the
        // tool_schema translator. A manifest that declares nothing
        // skips the tools / tool_config fields entirely.
        let tools_empty = declares_no_tools(&tools.wire_json);

        // Try to reuse a cached system+tools handle. On hit, omit
        // systemInstruction and tools from the request body — the
        // server prepends them from the cache. Errors and 4xx
        // ineligibility fall through to per-request system+tools.
        let cache_handle = match &self.cache {
            Some(cache) => match cache.ensure_cache(system, tools).await {
                Ok(maybe) => maybe,
                Err(e) => {
                    warn!(target: "gemini::cache", "ensure_cache failed: {e}; falling back uncached");
                    None
                }
            },
            None => None,
        };

        let url = self.stream_url();
        let api_key = self.api_key.clone();
        let http = crate::net::shared();

        // First attempt: with cache (if active). On a stale-cache
        // error from the server, invalidate the local handle and
        // retry uncached. The server can delete a cachedContents
        // resource ahead of our recorded TTL (its own GC, billing
        // boundary, etc.); when it does, our handle still says the
        // cache is fresh but using it returns
        //   403 PERMISSION_DENIED "CachedContent not found"
        // (or a similar 404). Defensive recovery — never propagate
        // a cache-stale error to the user when we can just resend
        // with systemInstruction + tools inline.
        let body_with_cache = build_request_body(
            &contents,
            system,
            tools,
            tools_empty,
            cache_handle.as_ref(),
            options,
            &self.thinking_level,
        );
        // Whether the request that got the response used the cached
        // content: false after the stale-cache retry below.
        let (response, explicit_cache) = match send_with_retry(&http, &url, &api_key, &body_with_cache, RETRY_DELAYS_SECS).await {
            Ok(r) => (r, cache_handle.is_some()),
            Err(ProviderError::Http { status, body })
                if cache_handle.is_some() && is_cache_stale_error(status, &body) =>
            {
                warn!(
                    target: "gemini::cache",
                    status,
                    "cached_content rejected by server; invalidating local handle and retrying uncached"
                );
                if let Some(cache) = &self.cache {
                    cache.invalidate_local().await;
                }
                let body_no_cache = build_request_body(
                    &contents,
                    system,
                    tools,
                    tools_empty,
                    None,
                    options,
                    &self.thinking_level,
                );
                (send_with_retry(&http, &url, &api_key, &body_no_cache, RETRY_DELAYS_SECS).await?, false)
            }
            Err(e) => return Err(e),
        };

        let (tx, rx) = mpsc::channel::<StreamEvent>(128);
        let include_reasoning = options.include_reasoning;
        let model = self.model_id.clone();
        let session = system.session_name.clone();
        tokio::spawn(async move {
            match streaming::process_sse_stream(response, tx.clone(), include_reasoning).await {
                // One line per model call: what the prompt cost, how much
                // of it a cache served (explicit or implicit), and the
                // thinking and the output. `system_logs` reads it. The
                // prompt's count is the session's reading
                // (`provider::context`): `promptTokenCount` is the whole
                // prompt, the cached part included.
                Ok(Some(usage)) => {
                    info!(
                        target: "gemini::usage",
                        model = %model,
                        session = %session,
                        explicit_cache,
                        prompt_tokens = usage.prompt,
                        cached_tokens = usage.cached,
                        thoughts_tokens = usage.thoughts,
                        output_tokens = usage.candidates,
                        tool_prompt_tokens = usage.tool_use_prompt,
                        total_tokens = usage.total,
                        "gemini call usage"
                    );
                    if let Some(prompt_tokens) = usage.prompt {
                        crate::provider::context::note(&session, &model, prompt_tokens);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    let said = crate::provider::sse::stream_failure_text(&e);
                    error!("Gemini SSE stream error: {}", said);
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
                error!("Gemini tool schema translation failed: {e}");
                serde_json::Value::Array(vec![])
            }
        };
        ToolManifest { wire_json }
    }
}

/// Build the Gemini request body with or without a cache handle.
/// Extracted so `stream_turn` can call it twice when the first
/// attempt fails with a stale-cache error and we need to retry
/// uncached.
fn build_request_body<'a>(
    contents: &'a [GeminiContent],
    system: &SystemPromptBundle,
    tools: &'a ToolManifest,
    tools_empty: bool,
    cache_handle: Option<&cache::CacheHandle>,
    options: LlmRequestOptions,
    thinking_level: &str,
) -> GeminiGenerateRequest<'a> {
    let cache_active = cache_handle.is_some();
    GeminiGenerateRequest {
        contents,
        system_instruction: if cache_active {
            None
        } else {
            Some(GeminiSystemInstruction {
                parts: vec![GeminiSystemPart {
                    text: system.text.clone(),
                }],
            })
        },
        tools: if cache_active || tools_empty {
            None
        } else {
            Some(&tools.wire_json)
        },
        tool_config: if cache_active || tools_empty {
            None
        } else {
            Some(GeminiToolConfig {
                function_calling_config: GeminiFunctionCallingConfig {
                    mode: "AUTO".to_string(),
                },
            })
        },
        generation_config: Some(generation_config(thinking_level, options.include_reasoning)),
        cached_content: cache_handle.map(|h| h.cache_name.clone()),
    }
}

/// The per-request `generationConfig`. Extracted so the wire shape is
/// unit-testable without assembling a full request.
fn generation_config(thinking_level: &str, include_reasoning: bool) -> GeminiGenerationConfig {
    GeminiGenerationConfig {
        max_output_tokens: MAX_OUTPUT_TOKENS,
        thinking_config: GeminiThinkingConfig {
            thinking_level: thinking_level.to_string(),
            include_thoughts: include_reasoning,
        },
    }
}

/// Detect the "you sent a cached_content reference but the server
/// no longer has that cache" error class. Server returns either
/// 403 PERMISSION_DENIED or 404 with a `CachedContent`-mentioning
/// body. We only treat 4xx as cache-stale when the body explicitly
/// names cached content — a plain 403 with no cache reference is
/// a real auth/billing problem and should propagate.
fn is_cache_stale_error(status: u16, body: &str) -> bool {
    if !matches!(status, 403 | 404) {
        return false;
    }
    body.contains("CachedContent")
        || body.contains("cached_content")
        || body.contains("cachedContent")
}

/// The terminal failure of the last attempt, one value: an exhausted
/// ladder never pairs the status of one attempt with the body of another
/// (#58; the Anthropic client's `SendError` is the model).
enum SendOutcome {
    Http { status: u16, body: String },
    Network(String),
}

/// POST the request body and retry on 429 / 5xx with the backoff ladder
/// `delays` (production passes `RETRY_DELAYS_SECS`). Returns the streaming
/// `reqwest::Response` on the first 2xx status; surfaces 4xx (other than
/// 429) and exhausted retries as `ProviderError`. The typed body is
/// serialized once, by reqwest.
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

        let send_result = http
            .post(url)
            .header("x-goog-api-key", api_key)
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
                // 429 and 5xx are retryable. Honor Retry-After when
                // present by deferring this iteration's body read.
                let retryable = code == 429 || (500..=599).contains(&code);
                if !retryable {
                    let body_text = resp.text().await.unwrap_or_default();
                    return Err(ProviderError::Http {
                        status: code,
                        body: body_text,
                    });
                }
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                last = Some(SendOutcome::Http { status: code, body: resp.text().await.unwrap_or_default() });
                warn!(
                    target: "gemini::http",
                    attempt = attempt + 1,
                    status = code,
                    retry_after_secs = retry_after,
                    "retryable Gemini error; backing off"
                );
                if let Some(secs) = retry_after {
                    tokio::time::sleep(Duration::from_secs(secs.min(60))).await;
                }
            }
            Err(e) => {
                last = Some(SendOutcome::Network(e.to_string()));
                warn!(target: "gemini::http", attempt = attempt + 1, "network error: {e}");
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

    #[test]
    fn thinking_level_for_clamps_to_the_gemini_ladder() {
        assert_eq!(thinking_level_for("low"), "low");
        assert_eq!(thinking_level_for(" Medium "), "medium");
        assert_eq!(thinking_level_for("high"), "high");
        assert_eq!(thinking_level_for("xhigh"), "high");
        assert_eq!(thinking_level_for("max"), "high");
        assert_eq!(thinking_level_for("bogus"), "high");
    }

    #[test]
    fn generation_config_default_is_high_and_carries_a_configured_level() {
        let v = serde_json::to_value(generation_config(THINKING_LEVEL, true)).unwrap();
        assert_eq!(v["maxOutputTokens"], 64_000);
        assert_eq!(v["thinkingConfig"]["thinkingLevel"], "high");
        assert_eq!(v["thinkingConfig"]["includeThoughts"], true);
        let v = serde_json::to_value(generation_config(thinking_level_for("low"), false)).unwrap();
        assert_eq!(v["thinkingConfig"]["thinkingLevel"], "low");
        assert_eq!(v["thinkingConfig"]["includeThoughts"], false);
    }

    #[test]
    fn with_effort_maps_the_ladder_and_none_restores_the_default() {
        let p = GeminiProvider::new("k".into());
        assert_eq!(p.thinking_level, "high");
        let p = p.with_effort(Some("max".into()));
        assert_eq!(p.thinking_level, "high");
        let p = p.with_effort(Some("medium".into()));
        assert_eq!(p.thinking_level, "medium");
        let p = p.with_effort(None);
        assert_eq!(p.thinking_level, "high");
    }

    #[test]
    fn validate_key_rejects_empty() {
        let p = GeminiProvider::new(String::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert_eq!(p.validate_key("").await, ValidationResult::InvalidKey);
        });
    }

    #[test]
    fn display_name_uses_short_form_for_default_model() {
        let p = GeminiProvider::new("k".into());
        assert_eq!(p.display_name(), DEFAULT_DISPLAY_NAME);
        assert_eq!(p.kind(), ProviderKind::Gemini);
    }

    #[test]
    fn display_name_uses_full_id_for_custom_model() {
        let p = GeminiProvider::with_model(
            "k".into(),
            "gemini-3.1-pro-preview-customtools".into(),
        );
        assert_eq!(p.display_name(), "gemini-3.1-pro-preview-customtools");
    }

    #[test]
    fn display_name_for_shortens_the_default_only() {
        assert_eq!(display_name_for(DEFAULT_MODEL), DEFAULT_DISPLAY_NAME);
        assert_eq!(display_name_for("gemini-4-carbon"), "gemini-4-carbon");
        assert_eq!(
            display_name_for("gemini-3.1-pro-preview-customtools"),
            "gemini-3.1-pro-preview-customtools"
        );
    }

    #[test]
    fn the_explicit_cache_is_for_gemini_3_and_2_5_only() {
        for id in [
            DEFAULT_MODEL,
            "gemini-3.1-pro-preview-customtools",
            "gemini-3-flash-preview",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
        ] {
            assert!(explicit_cache_supported(id), "{id} takes the explicit cache");
        }
        for id in [
            "gemini-4-carbon",
            "gemini-4-argon",
            "gemini-4-argon-cyber-permissive",
            "gemini-pro-latest",
            "gemini-2.0-flash",
            "gemini-30-x",
            "",
        ] {
            assert!(!explicit_cache_supported(id), "{id} takes no explicit cache");
        }
    }

    #[test]
    fn the_stream_and_models_urls_follow_the_base() {
        let direct = GeminiProvider::new("k".into());
        assert_eq!(
            direct.stream_url(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.1-pro-preview:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            direct.models_url(),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        let routed = GeminiProvider::new("k".into()).with_base_url("http://gw:4000/gemini/".into());
        assert_eq!(
            routed.stream_url(),
            "http://gw:4000/gemini/v1beta/models/gemini-3.1-pro-preview:streamGenerateContent?alt=sse"
        );
        assert_eq!(routed.models_url(), "http://gw:4000/gemini/v1beta/models");
        assert_eq!(routed.base_url(), "http://gw:4000/gemini");
    }

    #[test]
    fn the_cache_manager_takes_the_providers_base() {
        let db = Arc::new(WardsonDbClient::from_url("http://127.0.0.1:1"));
        let p = GeminiProvider::new("k".into())
            .with_base_url("http://gw:4000/gemini".into())
            .with_cache(db);
        assert_eq!(p.cache.as_ref().unwrap().base_url(), "http://gw:4000/gemini");
    }

    #[test]
    fn is_cache_stale_error_rejects_a_gateway_dlp_block() {
        // The provider gateway refuses a request its DLP matched with the
        // provider's own 403 shape and a fixed message that never names a
        // cached content, so the stale-cache retry never fires on it and
        // the turn reports the rule instead.
        let body = r#"{"error":{"code":403,"message":"request blocked by gateway DLP policy (rule aws-access-key)","status":"PERMISSION_DENIED"}}"#;
        assert!(!is_cache_stale_error(403, body));
    }

    #[test]
    fn a_carbon_provider_carries_no_cache_manager() {
        let db = Arc::new(WardsonDbClient::from_url("http://127.0.0.1:1"));
        let carbon = GeminiProvider::with_model("k".into(), "gemini-4-carbon".into()).with_cache(db.clone());
        assert!(carbon.cache.is_none());
        let default = GeminiProvider::new("k".into()).with_cache(db);
        assert!(default.cache.is_some());
    }

    #[test]
    fn a_manifest_without_declarations_sends_no_tools_or_tool_config() {
        for (wire, declares_none) in [
            (serde_json::json!([]), true),
            (serde_json::json!([{"functionDeclarations": []}]), true),
            (serde_json::json!([{"functionDeclarations": [{"name": "a"}]}]), false),
            (serde_json::json!([{"googleSearch": {}}]), false),
            (serde_json::json!({}), false),
        ] {
            assert_eq!(declares_no_tools(&wire), declares_none, "{wire}");
        }

        let system = SystemPromptBundle {
            text: "sys".into(),
            session_name: "main".into(),
        };
        let options = LlmRequestOptions {
            include_reasoning: true,
        };
        let body_of = |tools: &ToolManifest| {
            let empty = declares_no_tools(&tools.wire_json);
            serde_json::to_value(build_request_body(
                &[],
                &system,
                tools,
                empty,
                None,
                options,
                THINKING_LEVEL,
            ))
            .unwrap()
        };
        let p = GeminiProvider::new("k".into());

        // Learning Mode's manifest: the system prompt, nothing to call.
        let v = body_of(&p.build_tool_manifest(&[]));
        assert!(v.get("tools").is_none() && v.get("toolConfig").is_none(), "{v}");
        assert!(v.get("systemInstruction").is_some(), "{v}");

        let descriptors: Vec<&'static ToolDescriptor> =
            crate::tools::registry::all_descriptors().collect();
        let v = body_of(&p.build_tool_manifest(&descriptors));
        assert!(v.get("tools").is_some(), "the full manifest is sent");
        assert!(v.get("toolConfig").is_some() && v.get("systemInstruction").is_some());
    }

    #[test]
    fn build_tool_manifest_returns_function_declarations_array() {
        let p = GeminiProvider::new("k".into());
        let descriptors: Vec<&'static ToolDescriptor> =
            crate::tools::registry::all_descriptors().collect();
        let manifest = p.build_tool_manifest(&descriptors);
        match &manifest.wire_json {
            serde_json::Value::Array(arr) => {
                assert_eq!(arr.len(), 1);
                let decls = arr[0]["functionDeclarations"].as_array().unwrap();
                assert!(decls.len() >= 70);
            }
            other => panic!("expected array, got {other:?}"),
        }
    }

    #[test]
    fn build_tool_manifest_with_empty_descriptors_yields_empty_function_declarations() {
        let p = GeminiProvider::new("k".into());
        let manifest = p.build_tool_manifest(&[]);
        let arr = manifest.wire_json.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0]["functionDeclarations"].as_array().unwrap().is_empty());
    }

    #[test]
    fn is_cache_stale_error_matches_documented_403_message() {
        let body = r#"{"error":{"code":403,"message":"CachedContent not found (or permission denied)","status":"PERMISSION_DENIED"}}"#;
        assert!(is_cache_stale_error(403, body));
    }

    #[test]
    fn is_cache_stale_error_matches_404_with_cache_reference() {
        let body = r#"{"error":{"code":404,"message":"cachedContents/abc123 not found"}}"#;
        assert!(is_cache_stale_error(404, body));
    }

    #[test]
    fn is_cache_stale_error_rejects_403_without_cache_reference() {
        // Plain auth/billing 403 — must propagate, not be silently
        // retried as a cache miss.
        let body = r#"{"error":{"code":403,"message":"API key not authorized","status":"PERMISSION_DENIED"}}"#;
        assert!(!is_cache_stale_error(403, body));
    }

    #[test]
    fn is_cache_stale_error_rejects_other_status_codes() {
        let body = r#"{"error":{"message":"CachedContent not found"}}"#;
        assert!(!is_cache_stale_error(401, body));
        assert!(!is_cache_stale_error(500, body));
        assert!(!is_cache_stale_error(429, body));
    }

    /// A listener that answers each accepted connection with the next
    /// canned response and closes it; after the last one it goes away, so
    /// a further attempt is refused at the socket.
    fn serve_then_vanish(responses: Vec<&'static [u8]>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for body in responses {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(body);
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
            drop(listener);
        });
        format!("http://{addr}/v1beta/models/x:streamGenerateContent")
    }

    const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";

    /// A retryable status followed by network failures ends as `Network`,
    /// never as the stale 503 wearing a network message as its body (#58).
    #[tokio::test]
    async fn an_exhausted_ladder_that_ends_in_a_network_error_is_a_network_error() {
        let url = serve_then_vanish(vec![BUSY]);
        let err = send_with_retry(&crate::net::client(), &url, "k", &serde_json::json!({"m": 1}), &[0, 0])
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Network(_)), "{err:?}");
    }

    /// A ladder that ends on a retryable status reports that status with
    /// its own body.
    #[tokio::test]
    async fn an_exhausted_ladder_that_ends_on_a_status_reports_that_status() {
        let url = serve_then_vanish(vec![BUSY, BUSY]);
        let err = send_with_retry(&crate::net::client(), &url, "k", &serde_json::json!({"m": 1}), &[0])
            .await
            .unwrap_err();
        match err {
            ProviderError::Http { status, body } => assert_eq!((status, body.as_str()), (503, "busy")),
            other => panic!("expected Http, got {other:?}"),
        }
    }
}
