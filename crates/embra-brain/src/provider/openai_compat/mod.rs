//! OpenAI Chat Completions-compatible provider.
//!
//! Single module covering the Ollama, LM Studio and Native presets. The
//! presets share an HTTP client surface and wire format; the discriminator
//! is [`OpenAiCompatPreset`] which selects defaults and labels. Any other
//! OpenAI-compatible server (vLLM, Together, Fireworks, OpenRouter) is
//! reached through Ollama's or LM Studio's, with its endpoint entered in
//! `/provider --setup`; further named presets for a server on another host
//! are not planned. The Native preset is the model server on the machine
//! itself (native models, experimental).
//!
//! Module layout:
//! - [`wire`] — request/response/streaming types (snake_case JSON).
//! - [`conv`] — neutral IR ↔ wire translators with reasoning round-trip.
//! - [`tool_schema`] — tool-schema translator (light passthrough using
//!   the shared `provider::schema_util::inline_refs`).
//! - [`sanitize`] — always-on harmony token sanitization for tool-call
//!   names per Locked Decision #11.
//! - [`streaming`] — SSE parser with `delta.tool_calls[]` argument-shard
//!   assembly and defensive multi-key reasoning accumulator.
//! - `native` — what a native model's request carries beyond the two
//!   servers' (the thinking switch, the model card's sampling, the earlier
//!   steps' reasoning, an image as a line of text), the wait while its model
//!   loads, and a request over its context window said in a sentence.

pub mod conv;
pub(crate) mod native;
pub mod sanitize;
mod spill;
pub mod streaming;
pub mod tool_schema;
pub mod wire;

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::{json, Value as JsonValue};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{error, info};

use crate::provider::{
    ApiMessage, LlmProvider, LlmRequestOptions, ProviderError, ProviderKind, StreamEvent,
    SystemPromptBundle, ToolManifest, ValidationResult,
};
use crate::tools::registry::ToolDescriptor;

use self::wire::{ModelsResponse, OpenAIChatRequest, OpenAIMessage, OpenAITool, ProgressSink, Timings};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The model wait when the operator has set none: how long embraOS waits
/// while a local model server sends nothing. A local model reads a long
/// prompt in silence before its first byte, and a slow one writes a long
/// tool call in silence inside its answer; neither says anything is wrong.
/// The 15 minutes this replaces was sized for a measured five to eight
/// minutes and ended calls a healthy server was still working on.
pub(crate) const DEFAULT_MODEL_WAIT_MINUTES: u64 = 120;

/// The local presets' own long-lived client, one for each reading of the
/// roots like the brain's other two (`net::SharedClient`). It bounds the
/// connect and nothing else: every wait for the server on it runs on the
/// brain's own clock, under the model wait (`post_once`, `streaming::pump`).
/// A read bound of reqwest's would be a ceiling on what the operator may
/// set, and before the response headers it is one timer from the start of
/// the request that nothing resets. A host that is gone is noticed without
/// it: reqwest's TCP keepalive and user timeout are on by default.
fn shared_client() -> reqwest::Client {
    static SHARED: crate::net::SharedClient = crate::net::SharedClient::new();
    crate::net::shared_through(&SHARED, |builder| {
        builder
            .connect_timeout(crate::net::CONNECT_TIMEOUT)
            .build()
            .expect("a reqwest client with a redirect policy and a connect bound builds")
    })
}

/// A wait as the operator reads it: in minutes where it is whole minutes,
/// as `/model-wait` sets it.
pub(crate) fn span_words(waited: Duration) -> String {
    let secs = waited.as_secs();
    match (secs.is_multiple_of(60), secs / 60, secs) {
        (true, 1, _) => "1 minute".to_string(),
        (true, minutes, _) => format!("{minutes} minutes"),
        (false, _, 1) => "1 second".to_string(),
        (false, _, secs) => format!("{secs} seconds"),
    }
}

/// What the operator reads when the model wait ran out: before the answer
/// began, or in the middle of it.
pub(super) fn silent_sentence(waited: Duration, in_the_answer: bool) -> String {
    let length = span_words(waited);
    let what = if in_the_answer {
        "in the middle of its answer; the connection was closed"
    } else {
        "before its answer began; the request was dropped"
    };
    format!("the model server sent nothing for {length} {what}. /model-wait sets how long embraOS waits")
}

/// Preset variant within the OpenAI-compat module. Ollama and LM Studio
/// share wire format; presets carry preset-specific defaults (port, label).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OpenAiCompatPreset {
    Ollama,
    LmStudio,
    /// A model that runs on this machine (experimental): llama.cpp's server,
    /// kept by embrad on a socket of its own. No endpoint to store, no
    /// bearer, and never through the provider gateway.
    Native,
}

impl OpenAiCompatPreset {
    /// Map to the cross-provider [`ProviderKind`] discriminator used by
    /// session attach checks and dispatch.
    pub fn as_kind(self) -> ProviderKind {
        match self {
            Self::Ollama => ProviderKind::Ollama,
            Self::LmStudio => ProviderKind::LmStudio,
            Self::Native => ProviderKind::Native,
        }
    }

    /// Short human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::Native => "Native (experimental)",
        }
    }

    /// Default base URL when the wizard's Endpoint step receives no
    /// scheme + no port (operator typed only "localhost" or similar). A
    /// native model's is its only one: the model server's, on its socket.
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Ollama => "http://localhost:11434",
            Self::LmStudio => "http://localhost:1234",
            Self::Native => embra_boot::native_model::BASE_URL,
        }
    }

    /// Every preset, in the order the lists name them.
    pub const ALL: [Self; 3] = [Self::Ollama, Self::LmStudio, Self::Native];

    /// The environment variable a developer overrides the preset's `/effort`
    /// level with (embrad hands the brain none of them).
    pub fn effort_env_var(self) -> &'static str {
        match self {
            Self::Ollama => "EMBRA_OLLAMA_EFFORT",
            Self::LmStudio => "EMBRA_LM_STUDIO_EFFORT",
            Self::Native => "EMBRA_NATIVE_EFFORT",
        }
    }

    /// The preset a provider is, when it is one.
    pub fn of(kind: ProviderKind) -> Option<Self> {
        match kind.wire() {
            super::Wire::OpenAiCompat(preset) => Some(preset),
            super::Wire::Anthropic | super::Wire::Gemini | super::Wire::OpenAi => None,
        }
    }
}

pub struct OpenAICompatProvider {
    preset: OpenAiCompatPreset,
    base_url: String,
    bearer_token: Option<String>,
    // No client is kept for a server preset: each request takes
    // `shared_client()`, the client of the roots in force (see
    // `AnthropicProvider`).
    model_id: String,
    display_name: String,
    /// `/effort` override for this preset, sent verbatim when set.
    reasoning_effort_override: Option<String>,
    /// The model wait: how long a call waits while the server sends
    /// nothing. The clock starts when the request is sent, and starts
    /// again when the answer begins (its status and headers) and at every
    /// chunk of its body, a keep-alive comment included. When it runs out
    /// the request is dropped, the connection closes and nothing is tried
    /// again.
    model_wait: Duration,
    /// Where a native model's request reads what embrad was asked and what
    /// it says (`native_model::until_followed`). The server presets ask
    /// nothing of it.
    native_env: crate::native_model::Env,
    /// The client of a native model's requests, made at the first
    /// ([`Self::client`]): its connections go to the model server's socket
    /// alone.
    native_client: std::sync::OnceLock<reqwest::Client>,
    /// The most tokens an answer may take. No turn sets one: an answer ends
    /// by itself, or at the context window. `native_ask` passes its own.
    max_tokens: Option<u32>,
    /// Where a call's reading progress is kept for the caller, when it
    /// wants it: `native_ask` reads it when its limit ends the call. A
    /// turn keeps none.
    read_progress: Option<ProgressSink>,
}

impl OpenAICompatProvider {
    #[cfg(test)]
    pub fn ollama(base_url: String, bearer: Option<String>, model: String) -> Self {
        Self::new(OpenAiCompatPreset::Ollama, base_url, bearer, model)
    }

    #[cfg(test)]
    pub fn lm_studio(base_url: String, bearer: Option<String>, model: String) -> Self {
        Self::new(OpenAiCompatPreset::LmStudio, base_url, bearer, model)
    }

    /// The provider of a preset. A native model's base is the model
    /// server's own and it has no bearer: `build_openai_compat_provider`
    /// hands both in.
    pub(crate) fn new(
        preset: OpenAiCompatPreset,
        base_url: String,
        bearer: Option<String>,
        model: String,
    ) -> Self {
        let display_name = model.clone();
        Self {
            preset,
            base_url,
            bearer_token: bearer,
            model_id: model,
            display_name,
            reasoning_effort_override: None,
            model_wait: Duration::from_secs(DEFAULT_MODEL_WAIT_MINUTES * 60),
            native_env: crate::native_model::Env::in_force(),
            native_client: std::sync::OnceLock::new(),
            max_tokens: None,
            read_progress: None,
        }
    }

    /// The place this provider's calls keep how far the model server has
    /// read their prompt (a native model's server says so while it reads).
    pub(crate) fn with_read_progress(mut self, sink: ProgressSink) -> Self {
        self.read_progress = Some(sink);
        self
    }

    /// A limit on the tokens of this provider's answers; `None` is none.
    pub(crate) fn with_max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// A machine of a test's own for the two records a native model's
    /// request reads.
    #[cfg(test)]
    pub(crate) fn with_native_env(mut self, env: crate::native_model::Env) -> Self {
        self.native_env = env;
        self
    }

    /// The model wait in place of the default: the one the operator set
    /// with `/model-wait` (`OpenAiCompatConfig::model_wait`).
    pub fn with_model_wait(mut self, wait: Duration) -> Self {
        self.model_wait = wait;
        self
    }

    /// Operator `reasoning_effort` override (`/effort` while this preset
    /// is active), sent VERBATIM — the accepted set belongs to the model
    /// (Qwen3.8: low|medium|xhigh; gpt-oss: low|medium|high; the four
    /// Ollama Cloud models: low|high|max) and the server validates, so
    /// nothing here clamps. `None` keeps the per-model auto-map
    /// ([`reasoning_effort_for_model`]), byte-identical to before the
    /// knob existed.
    pub fn with_reasoning_effort(mut self, level: Option<String>) -> Self {
        self.reasoning_effort_override = level.filter(|l| !l.trim().is_empty());
        self
    }

    /// Probe the endpoint for available models. Used by the wizard's
    /// Probe-and-Select step (Stage 4) and by `validate_key`. Associated
    /// function — does not require a fully-constructed provider.
    ///
    /// Returns the list of model IDs sorted alphabetically. Empty Vec
    /// is a valid result (no models configured server-side).
    pub async fn probe_models(
        preset: OpenAiCompatPreset,
        base_url: &str,
        bearer: Option<&str>,
    ) -> Result<Vec<String>, ProviderError> {
        Self::probe_models_on(preset, base_url, bearer, &crate::native_model::Env::in_force()).await
    }

    /// The same, on a machine whose records and socket of the native
    /// models' server are `native`'s.
    pub(crate) async fn probe_models_on(
        preset: OpenAiCompatPreset,
        base_url: &str,
        bearer: Option<&str>,
        native: &crate::native_model::Env,
    ) -> Result<Vec<String>, ProviderError> {
        let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
        let shown = crate::provider::gateway::without_credentials(&url);
        let client = reaching(preset, &url, native, crate::net::builder().timeout(PROBE_TIMEOUT))
            .build()
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let mut req = client.get(&url);
        if let Some(token) = bearer.filter(|t| !t.is_empty()) {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                ProviderError::Network(format!("timeout connecting to {shown}"))
            } else if e.is_connect() {
                ProviderError::Network(format!("{}: {shown}", crate::net::connect_fault(&e.without_url())))
            } else {
                ProviderError::Network(crate::net::error_chain(&e.without_url()))
            }
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = crate::net::error_body(resp).await;
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body,
            });
        }
        let list = crate::net::read_capped(resp, crate::net::WHOLE_ANSWER_MAX)
            .await
            .map_err(|e| ProviderError::Decode(format!("/v1/models response: {e}")))?;
        let parsed: ModelsResponse =
            serde_json::from_slice(&list).map_err(|e| ProviderError::Decode(format!("/v1/models response: {e}")))?;
        let mut ids: Vec<String> = parsed.data.into_iter().map(|m| m.id).collect();
        ids.sort();
        Ok(ids)
    }

    /// Whether a request to this native model can carry an image: the model
    /// server embrad keeps for it was started with the model's image file.
    /// Waits, as a request does, until embrad follows what was asked; a
    /// server that will not come is the error a request would get.
    pub(crate) async fn reads_images(&self) -> Result<bool, ProviderError> {
        crate::native_model::until_followed(&self.native_env, &self.model_id, self.model_wait).await?;
        Ok(self.native_env.reads_images(&self.model_id))
    }

    async fn post_with_retry(
        &self,
        url: &str,
        body: &OpenAIChatRequest,
    ) -> Result<reqwest::Response, ProviderError> {
        match self.preset {
            // Every request to a native model goes this way. First the
            // server must be the one embrad keeps for this model: until
            // embrad has followed the record, the one that runs may hold
            // another, and it would answer (`native_model::until_followed`).
            // Then it answers 503 while it reads the model's file, and the
            // request waits for it (`native::until_loaded`); before that it
            // does not listen while its backends start, and the request
            // waits as long as embrad's records say it is coming
            // (`native_model::no_answer`).
            OpenAiCompatPreset::Native => {
                crate::native_model::until_followed(&self.native_env, &self.model_id, self.model_wait).await?;
                let send = || self.post_once(url, body);
                let attempt = send().await;
                let records = || crate::native_model::no_answer(&self.native_env, &self.model_id);
                native::until_loaded(self.model_wait, attempt, send, records)
                    .await
                    .map_err(native::in_the_brains_words)
            }
            OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => {
                let attempt = self.post_once(url, body).await;
                if should_retry(&attempt) {
                    tokio::time::sleep(RETRY_DELAY).await;
                    return self.post_once(url, body).await;
                }
                attempt
            }
        }
    }

    /// The client of a request to `url`: the server presets' shared one, and
    /// for a native model one of this provider's own, whose connections go to
    /// the model server's socket. It bounds the connect alone, as the shared
    /// one does: every wait for the server runs under the model wait.
    fn client(&self, url: &str) -> reqwest::Client {
        match self.preset {
            OpenAiCompatPreset::Native => self
                .native_client
                .get_or_init(|| {
                    reaching(self.preset, url, &self.native_env, crate::net::builder().connect_timeout(crate::net::CONNECT_TIMEOUT))
                        .build()
                        .expect("a reqwest client with a redirect policy and a connect bound builds")
                })
                .clone(),
            OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => shared_client(),
        }
    }

    async fn post_once(
        &self,
        url: &str,
        body: &OpenAIChatRequest,
    ) -> Result<reqwest::Response, ProviderError> {
        let mut req = self
            .client(url)
            .post(url)
            .header("content-type", "application/json")
            .json(body);
        // A native model's server takes the key embrad made at its start,
        // read at every send: a server started again has another.
        let token = match self.preset {
            OpenAiCompatPreset::Native => self.native_env.key(),
            OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => self.bearer_token.clone(),
        };
        if let Some(token) = token.as_deref().filter(|t| !t.is_empty()) {
            req = req.bearer_auth(token);
        }
        // The whole exchange under the model wait: the request and its
        // answer's head, and the body of an answer that is an error, which
        // a server can leave unfinished as well. The client has no read
        // bound of its own.
        let exchange = async {
            match req.send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        return Ok(resp);
                    }
                    let status = resp.status().as_u16();
                    let body_text = crate::net::error_body(resp).await;
                    Err(ProviderError::Http {
                        status,
                        body: body_text,
                    })
                }
                Err(e) => Err(request_error(&self.base_url, e)),
            }
        };
        match tokio::time::timeout(self.model_wait, exchange).await {
            Ok(answer) => answer,
            Err(_) => Err(ProviderError::Silent(silent_sentence(self.model_wait, false))),
        }
    }
}

/// `builder` for a client that asks `url` of a preset's server: a native
/// model's is reached over its socket (`native_model::Env::reach`), the
/// server presets' at the address as it is written.
pub(crate) fn reaching(preset: OpenAiCompatPreset, url: &str, native: &crate::native_model::Env, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match preset {
        OpenAiCompatPreset::Native => native.reach(url, builder),
        OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => builder,
    }
}

/// What a request that got no answer is, to the operator and to the one
/// retry. reqwest's own line is "error sending request for url (…)": it
/// says nothing of what happened, and it carries the whole URL, of which a
/// stored endpoint keeps whatever was typed after the host. So the server
/// is named by its host and the cause by the error's chain, and the kind
/// is read from the error, never from its text.
fn request_error(base_url: &str, e: reqwest::Error) -> ProviderError {
    let server = crate::provider::gateway::host_label(base_url);
    let reached = !e.is_connect();
    let cause = crate::net::error_chain(&e.without_url());
    if reached {
        ProviderError::Network(format!("the model server at {server} gave no answer: {cause}"))
    } else {
        ProviderError::Connect(format!("could not connect to the model server at {server}: {cause}"))
    }
}

/// Returns the `reasoning_effort` value to send for `model_id`, or
/// `None` to omit the field. Per Locked Decision #4, send only to
/// reasoning-effort-aware models; omit for everything else. False
/// negatives degrade to no-effort-control output; false positives
/// produce server-side log warnings without affecting the response.
///
/// Routing (case-insensitive substring match):
/// - `deepseek-v4-pro` → `"max"` — V4-Pro's "Max thinking" mode per
///   `api-docs.deepseek.com/guides/thinking_mode` (`reasoning_effort:
///   "high/max"`). Ollama's OpenAI-compat docs list only
///   `high/medium/low/none`, but the underlying engine accepts `"max"`
///   per openclaw#71584. Matches `deepseek-v4-pro` and
///   `deepseek-v4-pro:cloud`. Checked first so the substring won't
///   fall through to a later branch.
/// - `deepseek-v4.1-flash`, `glm-5.4`, `kimi-k3.1-pro` → `"max"` — the
///   other Ollama Cloud models get V4-Pro's preset, the top of their
///   levels (William, 2026-10-22, and for the two that took GLM 5.3's and
///   Kimi K3's places, 2026-12-18; `OLLAMA_CLOUD_MAX_FAMILIES`). The
///   daemon passes a `:cloud` body to ollama.com as sent.
/// - `ergo` (`ergo:cloud`, under evaluation since 2026-12-18) lists no
///   levels on ollama.com, beside its thinking being on: it is sent none,
///   as a level it does not list would run at its default.
/// - `qwen3.8` → `"xhigh"` — the top of `low|medium|xhigh`, its model
///   card's default and LM Studio's. Ollama serves it at `medium` when
///   nothing is sent (`server/model_thinking.go`). Checked before the
///   `-thinking` arm, whose `"high"` Qwen3.8 does not list.
/// - `qwen4` → `"xhigh"` — the top of `low|high|xhigh`, above the `high`
///   its model card runs at and Ollama's renderer writes when nothing is
///   sent (`model/renderers/qwen4.go`, which takes `medium` as `high` and
///   `max` as `xhigh`).
/// - PrismML's Bonsai 2 and 2.5 ([`is_bonsai_2`]) → `"xhigh"`, as
///   Qwen3.8 (William, 2026-12-21): ternary builds of Qwen3.8 27B on its
///   chat template, whose default is `xhigh`; Ollama renders `bonsai-2:27b`
///   with its `qwen3.8` renderer and runs it at `medium` when nothing is
///   sent (`server/model_thinking.go`).
/// - `gpt-oss*`, OpenAI o-series (`o1-mini`/`o1-preview`/`o3-mini`/
///   `o3-pro`/`o4-mini`), `-thinking`/`_thinking` variants, and
///   `deepseek-r1`/`deepseek-r2` → `"high"`.
/// - Everything else → `None`. Of the models under evaluation that is
///   Qwen3.6, Gemma 4 and Nemotron 3.5 Super, which with nothing sent
///   think at their highest setting, no level above it; and Inkling 2
///   Mini on Ollama, which then thinks at `high`, below its `xhigh` and
///   `max` (`model/renderers/inkling2.go` in Ollama's source).
///
/// A Qwen3.8 or a Qwen4 build is told by its name ([`is_qwen38_or_qwen4`]),
/// the same test that says it reads its earlier reasoning
/// ([`keeps_reasoning`]).
pub(crate) fn reasoning_effort_for_model(model_id: &str) -> Option<&'static str> {
    let lower = model_id.to_lowercase();
    if OLLAMA_CLOUD_MAX_FAMILIES.iter().any(|f| lower.contains(f)) {
        return Some("max");
    }
    if is_qwen38_or_qwen4(&lower) || is_bonsai_2(&lower) {
        return Some("xhigh");
    }
    if lower.starts_with("gpt-oss") || lower.contains("/gpt-oss") {
        return Some("high");
    }
    if lower.contains("o1-mini")
        || lower.contains("o1-preview")
        || lower.contains("o3-mini")
        || lower.contains("o3-pro")
        || lower.contains("o4-mini")
    {
        return Some("high");
    }
    if lower.contains("-thinking") || lower.contains("_thinking") {
        return Some("high");
    }
    if lower.contains("deepseek-r1") || lower.contains("deepseek-r2") {
        return Some("high");
    }
    None
}

/// A Qwen3.8 or a Qwen4 build, by the name a server lists it under, in any
/// server's spelling (`qwen3.8:27b-mxfp8`, `qwen/qwen3.8-27b`,
/// `Qwen4-35B-A3B-Q4_K_M.gguf`); `lower` is the name in lower case.
fn is_qwen38_or_qwen4(lower: &str) -> bool {
    lower.contains("qwen3.8") || lower.contains("qwen4")
}

/// PrismML's Bonsai 2 or Bonsai 2.5, ternary builds of Qwen3.8 27B on
/// Qwen3.8's chat template, by the name a server lists it under
/// (`bonsai-2:27b`, `prism-ml/Ternary-Bonsai-2.5-27B-GGUF`,
/// `ternary-bonsai-2-27b`); `lower` is the name in lower case. A digit after
/// the "2" is another model: PrismML's earlier Bonsai 27B
/// (`prism-ml/Bonsai-27B-gguf`) is a build of Qwen3.6, on its template.
fn is_bonsai_2(lower: &str) -> bool {
    lower
        .match_indices("bonsai-2")
        .any(|(at, found)| !lower[at + found.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// A model whose chat template writes the reasoning of earlier turns into
/// its prompt, by the name a local server lists it under: a Qwen3.8 or
/// Qwen4 build ([`is_qwen38_or_qwen4`]), PrismML's Bonsai 2 and 2.5 on
/// Qwen3.8's template ([`is_bonsai_2`]), and Inkling 2 Mini. Ollama's
/// renderers for them write every assistant message's thinking
/// (`model/renderers/` in Ollama's source: `qwen3.8`, which renders
/// `bonsai-2:27b` too, `qwen4`, `inkling2`), and the models' own templates
/// do the same. Qwen3.5's renderer, which the Qwen3.6 tags use, Gemma 4's
/// and Nemotron's write it only after the operator's last message, and
/// those models are sent none.
fn reads_earlier_reasoning(model_id: &str) -> bool {
    let lower = model_id.to_lowercase();
    is_qwen38_or_qwen4(&lower) || is_bonsai_2(&lower) || lower.contains("inkling-2") || lower.contains("inkling2")
}

/// Whether the reasoning of a session's earlier turns goes back to this
/// preset's model with them, and a turn the model leads is stored with its
/// reasoning (`brain::Message::reasoning`): a native model by its family's
/// dialect (`native::Dialect::keeps_reasoning`), a local server's model by
/// its name ([`reads_earlier_reasoning`]).
pub(crate) fn keeps_reasoning(preset: OpenAiCompatPreset, model_id: &str) -> bool {
    match preset {
        OpenAiCompatPreset::Native => native::keeps_reasoning(model_id),
        OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => reads_earlier_reasoning(model_id),
    }
}

/// STATE file holding a preset's bearer token (mode 0600; written by the
/// setup flows, handed over by embrad at each start of the brain). `None`
/// for a native model: its server's key is embrad's to make, and no token
/// of the operator's.
pub(crate) fn bearer_state_path(preset: OpenAiCompatPreset) -> Option<&'static str> {
    match preset {
        OpenAiCompatPreset::Ollama => Some("/embra/state/bearer_ollama"),
        OpenAiCompatPreset::LmStudio => Some("/embra/state/bearer_lm_studio"),
        OpenAiCompatPreset::Native => None,
    }
}

/// Env var carrying that bearer inside the brain process; read per call
/// so a post-setup swap needs no restart.
pub(crate) fn bearer_env_var(preset: OpenAiCompatPreset) -> Option<&'static str> {
    match preset {
        OpenAiCompatPreset::Ollama => Some("EMBRA_OLLAMA_BEARER"),
        OpenAiCompatPreset::LmStudio => Some("EMBRA_LM_STUDIO_BEARER"),
        OpenAiCompatPreset::Native => None,
    }
}

/// The preset's bearer as the brain's environment has it now; none when the
/// variable is unset or empty, and none for a preset that takes no token.
pub(crate) fn bearer_from_env(preset: OpenAiCompatPreset) -> Option<String> {
    bearer_env_var(preset).and_then(|name| std::env::var(name).ok()).filter(|token| !token.is_empty())
}

/// The bearer a preset's server takes: the environment's for Ollama and LM
/// Studio, and for a native model the key embrad made for its server.
pub(crate) fn bearer_for(preset: OpenAiCompatPreset) -> Option<String> {
    match preset {
        OpenAiCompatPreset::Native => crate::native_model::Env::in_force().key(),
        OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => bearer_from_env(preset),
    }
}

/// The Ollama Cloud models the auto-map sends `max`, the top of each one's
/// levels (ollama.com's `/api/show`, beside off): `low|high|max` for the
/// two DeepSeek models (read 2026-10-22) and GLM 5.4, `low|medium|high|max`
/// for Kimi K3.1 Pro (both read 2026-12-18; [`KIMI_K31_PRO`]).
const OLLAMA_CLOUD_MAX_FAMILIES: [&str; 4] =
    ["deepseek-v4-pro", "deepseek-v4.1-flash", "glm-5.4", KIMI_K31_PRO];

/// Kimi K3.1 Pro on Ollama Cloud: the one of [`OLLAMA_CLOUD_MAX_FAMILIES`]
/// that lists `medium` too.
const KIMI_K31_PRO: &str = "kimi-k3.1-pro";

/// The `reasoning_effort` values a model family DOCUMENTS, for `/effort`'s
/// hint and warning only — nothing clamps to it (the server validates).
/// Verified against primary docs 2026-09-17: Qwen3.8 model card
/// (`xhigh` default | `medium` | `low`; no `high`), LM Studio's gpt-oss
/// responses doc (`low|medium|high`). Read 2026-10-22: ollama.com's
/// `/api/show` for the Ollama Cloud models (`low|high|max`; off is not an
/// `/effort` level; Kimi K3.1 Pro's, read 2026-12-18, add `medium`, and
/// Ergo's list none), and Ollama's Nemotron 3.5 Super renderer
/// (`medium`, beside on and off; its LM Studio build does not load yet).
/// Read 2026-12-04: Qwen4-35B-A3B's model card (`xhigh` | `high`, its
/// default | `low`; no `medium`; off is not an `/effort` level here).
/// Read 2026-12-21: PrismML's Ternary Bonsai 2.5 27B card and its file's
/// chat template, Qwen3.8's (`xhigh` default | `medium` | `low`); and
/// Ollama's renderer of Meta's Muse Glimmer 1.5 (`glimmer15.go`: `low`,
/// `medium`, `high`, `xhigh`, the last where no word is sent, so the brain
/// sends none by itself).
/// Unknown families return `None`.
pub(crate) fn known_effort_ladder(model_id: &str) -> Option<&'static [&'static str]> {
    let lower = model_id.to_lowercase();
    if lower.contains(KIMI_K31_PRO) {
        return Some(&["low", "medium", "high", "max"]);
    }
    if OLLAMA_CLOUD_MAX_FAMILIES.iter().any(|f| lower.contains(f)) {
        return Some(&["low", "high", "max"]);
    }
    if lower.contains("gpt-oss")
        || lower.contains("o1-mini")
        || lower.contains("o1-preview")
        || lower.contains("o3-mini")
        || lower.contains("o3-pro")
        || lower.contains("o4-mini")
    {
        return Some(&["low", "medium", "high"]);
    }
    // PrismML's Bonsai 2 and 2.5 are on Qwen3.8's template, and take its
    // three words; their card says `low` runs close to `xhigh`.
    if lower.contains("qwen3.8") || is_bonsai_2(&lower) {
        return Some(&["low", "medium", "xhigh"]);
    }
    if lower.contains("qwen4") {
        return Some(&["low", "high", "xhigh"]);
    }
    if lower.contains("nemotron-3.5-super") {
        return Some(&["medium"]);
    }
    // The levels are 1.5's renderer's: another version is not known by them.
    if lower.contains("muse-glimmer-1.5") {
        return Some(&["low", "medium", "high", "xhigh"]);
    }
    // Inkling 2 Mini's renderer in Ollama's source (`inkling2.go`), and its
    // model card: `none` aside (no `/effort` level), six.
    if lower.contains("inkling-2") || lower.contains("inkling2") {
        return Some(&["minimal", "low", "medium", "high", "xhigh", "max"]);
    }
    None
}

/// Decide whether a failed attempt warrants one retry. A server that
/// could not be reached and a 5xx answer are tried once more after a
/// second; everything else is said as it is. A request that got through
/// and was lost is not sent again: the server may be working on it.
fn should_retry(attempt: &Result<reqwest::Response, ProviderError>) -> bool {
    matches!(attempt, Err(e) if retriable(e))
}

/// The failures a request is sent once more after: a server that could not
/// be reached, and a 5xx answer.
fn retriable(e: &ProviderError) -> bool {
    match e {
        ProviderError::Http { status, .. } => (500..600).contains(status),
        ProviderError::Connect(_) => true,
        _ => false,
    }
}

impl OpenAICompatProvider {
    /// One call: its stream, and the server's `timings` of it, which arrive
    /// once the stream has ended (`None` from a server that sends none and
    /// after a stream that failed). `stream_turn` is this without the
    /// timings; `native_ask` reports them.
    pub(crate) async fn open_turn(
        &self,
        messages: &[ApiMessage],
        system: &SystemPromptBundle,
        tools: &ToolManifest,
        options: LlmRequestOptions,
    ) -> Result<(BoxStream<'static, StreamEvent>, tokio::sync::oneshot::Receiver<Option<Timings>>), ProviderError> {
        let url = format!(
            "{}/v1/chat/completions",
            self.base_url.trim_end_matches('/')
        );

        let native = match self.preset {
            OpenAiCompatPreset::Native => true,
            OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => false,
        };
        // Translate IR conversation → wire messages, prepending system. A
        // call to a native model may come with no system text (`native_ask`
        // without one): then no system message is sent, where an empty one
        // would be. Every turn has a system prompt, so a turn's request is
        // as it was.
        let mut wire_messages = Vec::new();
        if !(native && system.text.is_empty()) {
            wire_messages.push(OpenAIMessage::System { content: system.text.clone() });
        }
        let body_messages = conv::ir_messages_to_wire(messages)
            .map_err(|e| ProviderError::Decode(e.to_string()))?;
        // A native model reads an image when its server was started with
        // the model's image file. embrad's status says so once embrad
        // follows what was asked, so the wait for that comes before the
        // request is built. Without the file an image is a line of text.
        let images = native && self.reads_images().await?;
        wire_messages.extend(if native { native::messages(body_messages, images) } else { body_messages });

        // Tool manifest → Vec<OpenAITool>. Empty manifest → omit tools.
        let tools_vec: Vec<OpenAITool> = match &tools.wire_json {
            JsonValue::Array(a) if !a.is_empty() => serde_json::from_value(JsonValue::Array(a.clone()))
                .map_err(|e| ProviderError::Decode(format!("tool manifest: {e}")))?,
            _ => Vec::new(),
        };
        let has_tools = !tools_vec.is_empty();

        let mut body = OpenAIChatRequest {
            model: self.model_id.clone(),
            messages: wire_messages,
            // Always a stream: there is no code that reads a whole response.
            stream: true,
            tools: if has_tools { Some(tools_vec) } else { None },
            // OpenAI canonical `tool_choice`: plain string `"auto"`,
            // NOT Anthropic's `{"type":"auto"}` object form. LM Studio
            // emits `Invalid tool_choice type: 'object'. Supported
            // string values: none, auto, required` for the object form.
            // Stage 3 copied Anthropic's syntax by mistake.
            tool_choice: if has_tools {
                Some(json!("auto"))
            } else {
                None
            },
            // Locked Decision #4: by default send `reasoning_effort`
            // only when the active model is reasoning-effort-aware.
            // Sending to a non-reasoning model produces a `No valid
            // custom reasoning fields found` warning on LM Studio and
            // is silently dropped by Ollama. Omit entirely when
            // unsupported. The four Ollama Cloud models route to "max",
            // Qwen3.8 to "xhigh", other recognized reasoning models to
            // "high" — see `reasoning_effort_for_model` doc. An operator
            // override (`/effort`, `with_reasoning_effort`) is sent as-is —
            // operator intent wins; `/effort` warns at set time when
            // the model is not known to take the field.
            reasoning_effort: self
                .reasoning_effort_override
                .clone()
                .or_else(|| reasoning_effort_for_model(&self.model_id).map(String::from)),
            max_tokens: self.max_tokens,
            chat_template_kwargs: None,
            return_progress: None,
            sampling: None,
            // What the call cost, asked of the two servers that say it
            // only when asked. A native model's server says it unasked.
            stream_options: match self.preset {
                OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => Some(json!({"include_usage": true})),
                OpenAiCompatPreset::Native => None,
            },
        };
        if native {
            // Thinking switched on every request, the model card's sampling
            // for it, the reading progress asked for, and a
            // `reasoning_effort` only when the model's family has levels
            // and the operator named one of them (`native.rs`).
            native::shape(&mut body, native::family_of(&self.model_id), self.reasoning_effort_override.as_deref());
        }

        let response = match self.post_with_retry(&url, &body).await {
            Ok(response) => response,
            Err(refused) => {
                // A request the server refused for its size is the
                // session's reading too, at the size the server named
                // (`provider::context`). Any other failure is none.
                crate::provider::context::note_refusal(&system.session_name, &self.model_id, &refused.to_string());
                return Err(refused);
            }
        };

        // Spawn the SSE consumer; events flow through an mpsc channel
        // which is wrapped as a BoxStream<StreamEvent>.
        let (tx, rx) = mpsc::channel::<StreamEvent>(256);
        let model_id = self.model_id.clone();
        let model_wait = self.model_wait;
        let provider = self.preset.as_kind().as_str();
        let tx_clone = tx.clone();
        // The timings to whoever opened the call; a turn drops its end.
        let (timings_tx, timings_rx) = tokio::sync::oneshot::channel();
        let read_progress = self.read_progress.clone();
        let session = system.session_name.clone();
        tokio::spawn(async move {
            let ended = streaming::process_sse_stream(
                response,
                tx_clone.clone(),
                model_id.clone(),
                options.include_reasoning,
                model_wait,
                read_progress,
            )
            .await;
            let _ = timings_tx.send(ended.as_ref().ok().and_then(|cost| cost.timings));
            match ended {
                Ok(cost) => {
                    // One line per model call, when the server says what the
                    // call cost (llama.cpp's does, which runs the native
                    // models): how much of the prompt its cache served, what
                    // it read and what it wrote, and how fast. `system_logs`
                    // reads it.
                    if let Some(timings) = cost.timings {
                        info!(
                            target: "openai_compat::timings",
                            provider,
                            model = %model_id,
                            cached_tokens = timings.cached_tokens,
                            prompt_tokens = timings.prompt_tokens,
                            prompt_ms = timings.prompt_ms,
                            prompt_tokens_per_second = timings.prompt_tokens_per_second,
                            output_tokens = timings.output_tokens,
                            output_ms = timings.output_ms,
                            output_tokens_per_second = timings.output_tokens_per_second,
                            "the model server's timings of the call"
                        );
                    }
                    // How large the request was, the part of it the
                    // server's cache served where the server named one, and
                    // the session's reading (`provider::context`): the
                    // strip's meter and `/swarm roll auto` go by the size.
                    if let Some(request_tokens) = cost.request_tokens() {
                        info!(
                            target: "openai_compat::usage",
                            provider,
                            model = %model_id,
                            session = %session,
                            request_tokens,
                            cached_tokens = cost.cached_tokens(),
                            "the size of the request, as the model server counted it"
                        );
                        crate::provider::context::note(&session, &model_id, request_tokens);
                    }
                    // The model is loaded now: where no probe read its
                    // window yet, or read one this request outgrew, one is
                    // asked for.
                    crate::provider::health::window_wanted(&model_id, cost.request_tokens());
                }
                Err(e) => {
                    let said = crate::provider::sse::stream_failure_text(&e);
                    error!(target: "provider::openai_compat", "SSE stream error: {said}");
                    // LM Studio refuses a request for its size inside the
                    // stream: the session's reading, like a 400's.
                    crate::provider::context::note_refusal(&session, &model_id, &said);
                    let _ = tx_clone.send(StreamEvent::Error(said)).await;
                }
            }
        });

        Ok((Box::pin(ReceiverStream::new(rx)), timings_rx))
    }
}

#[async_trait]
impl LlmProvider for OpenAICompatProvider {
    fn display_name(&self) -> &str {
        &self.display_name
    }

    #[cfg(test)]
    fn kind(&self) -> ProviderKind {
        self.preset.as_kind()
    }

    #[cfg(test)]
    fn base_url(&self) -> &str {
        &self.base_url
    }

    #[cfg(test)]
    fn model_wait(&self) -> Option<Duration> {
        Some(self.model_wait)
    }

    /// Validate a candidate bearer (or no auth) against the endpoint
    /// by probing /v1/models. Mirrors the existing trait contract;
    /// the wizard uses [`Self::probe_models`] directly to also obtain
    /// the model list.
    async fn validate_key(&self, key: &str) -> ValidationResult {
        let bearer = (!key.is_empty()).then_some(key);
        match Self::probe_models_on(self.preset, &self.base_url, bearer, &self.native_env).await {
            Ok(_) => ValidationResult::Valid,
            Err(ProviderError::Http { status: 401, .. }) => ValidationResult::InvalidKey,
            Err(ProviderError::Http { status: 403, .. }) => ValidationResult::Forbidden,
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
        self.open_turn(messages, system, tools, options).await.map(|(stream, _timings)| stream)
    }

    fn build_tool_manifest(&self, descriptors: &[&'static ToolDescriptor]) -> ToolManifest {
        let wire_json = match tool_schema::translate(descriptors) {
            Ok(v) => v,
            Err(e) => {
                error!(
                    target: "provider::openai_compat",
                    error = %e,
                    "tool schema translation failed; sending empty manifest"
                );
                JsonValue::Array(Vec::new())
            }
        };
        ToolManifest { wire_json }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ir::{Block, EarlyStopReason, TurnOutcome};
    use crate::provider::StreamEvent as ProviderStreamEvent;
    use futures::StreamExt;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn dead_url() -> String {
        // Port 1 is reserved (tcpmux) and not listening on test runners.
        // Reqwest reports this as a connection refused.
        "http://127.0.0.1:1".to_string()
    }

    fn system_bundle() -> SystemPromptBundle {
        SystemPromptBundle {
            text: "you are a test".to_string(),
            session_name: "test".to_string(),
        }
    }

    fn empty_manifest() -> ToolManifest {
        ToolManifest {
            wire_json: json!([]),
        }
    }

    // ===========================================================
    // probe_models — 8 cases × 2 presets = 16 tests
    // ===========================================================

    async fn probe_success_n(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    {"id": "qwen3:8b"},
                    {"id": "gpt-oss:20b"},
                    {"id": "gpt-oss:120b"}
                ]
            })))
            .mount(&server)
            .await;
        let result = OpenAICompatProvider::probe_models(preset, &server.uri(), None)
            .await
            .unwrap();
        // Sorted alphabetically.
        assert_eq!(
            result,
            vec![
                "gpt-oss:120b".to_string(),
                "gpt-oss:20b".to_string(),
                "qwen3:8b".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn probe_success_n_ollama() {
        probe_success_n(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_success_n_lm_studio() {
        probe_success_n(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_success_one(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [{"id": "only-model"}]
            })))
            .mount(&server)
            .await;
        let result = OpenAICompatProvider::probe_models(preset, &server.uri(), None)
            .await
            .unwrap();
        assert_eq!(result, vec!["only-model".to_string()]);
    }

    #[tokio::test]
    async fn probe_success_one_ollama() {
        probe_success_one(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_success_one_lm_studio() {
        probe_success_one(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_success_zero(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": []
            })))
            .mount(&server)
            .await;
        let result = OpenAICompatProvider::probe_models(preset, &server.uri(), None)
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn probe_success_zero_ollama() {
        probe_success_zero(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_success_zero_lm_studio() {
        probe_success_zero(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_unauthorized(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&server)
            .await;
        let err = OpenAICompatProvider::probe_models(preset, &server.uri(), None)
            .await
            .unwrap_err();
        match err {
            ProviderError::Http { status, .. } => assert_eq!(status, 401),
            other => panic!("expected Http 401, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_unauthorized_ollama() {
        probe_unauthorized(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_unauthorized_lm_studio() {
        probe_unauthorized(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_not_found(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = OpenAICompatProvider::probe_models(preset, &server.uri(), None)
            .await
            .unwrap_err();
        match err {
            ProviderError::Http { status, .. } => assert_eq!(status, 404),
            other => panic!("expected Http 404, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_not_found_ollama() {
        probe_not_found(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_not_found_lm_studio() {
        probe_not_found(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_connection_refused(preset: OpenAiCompatPreset) {
        let err = OpenAICompatProvider::probe_models(preset, &dead_url(), None)
            .await
            .unwrap_err();
        match err {
            ProviderError::Network(_) => {}
            other => panic!("expected Network error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_connection_refused_ollama() {
        probe_connection_refused(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_connection_refused_lm_studio() {
        probe_connection_refused(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_timeout(preset: OpenAiCompatPreset) {
        // Use a routable but black-hole address. 192.0.2.0/24 is
        // TEST-NET-1 — guaranteed not assigned. Connection times out
        // rather than refusing immediately.
        let url = "http://192.0.2.1:80";
        let err = OpenAICompatProvider::probe_models(preset, url, None)
            .await
            .unwrap_err();
        match err {
            ProviderError::Network(_) => {}
            other => panic!("expected Network error, got {other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "takes 10s due to PROBE_TIMEOUT; opt in with --ignored"]
    async fn probe_timeout_ollama() {
        probe_timeout(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    #[ignore = "takes 10s due to PROBE_TIMEOUT; opt in with --ignored"]
    async fn probe_timeout_lm_studio() {
        probe_timeout(OpenAiCompatPreset::LmStudio).await;
    }

    async fn probe_malformed(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("not json")
                    .insert_header("content-type", "application/json"),
            )
            .mount(&server)
            .await;
        let err = OpenAICompatProvider::probe_models(preset, &server.uri(), None)
            .await
            .unwrap_err();
        match err {
            ProviderError::Decode(_) => {}
            other => panic!("expected Decode error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn probe_malformed_ollama() {
        probe_malformed(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn probe_malformed_lm_studio() {
        probe_malformed(OpenAiCompatPreset::LmStudio).await;
    }

    // probe_models with bearer token — verifies Authorization header.
    #[tokio::test]
    async fn probe_with_bearer_includes_authorization_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header("authorization", "Bearer secret123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list", "data": [{"id": "m1"}]
            })))
            .mount(&server)
            .await;
        let result = OpenAICompatProvider::probe_models(
            OpenAiCompatPreset::Ollama,
            &server.uri(),
            Some("secret123"),
        )
        .await
        .unwrap();
        assert_eq!(result, vec!["m1".to_string()]);
    }

    #[tokio::test]
    async fn probe_with_empty_bearer_succeeds_without_auth_header() {
        // Empty bearer must not produce an Authorization header.
        // We verify the call succeeds against a mock that doesn't
        // require auth; the source-level guard
        // `bearer.filter(|t| !t.is_empty())` skips the bearer_auth
        // call when the token is empty.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list", "data": [{"id": "m1"}]
            })))
            .mount(&server)
            .await;
        let result = OpenAICompatProvider::probe_models(
            OpenAiCompatPreset::Ollama,
            &server.uri(),
            Some(""),
        )
        .await
        .unwrap();
        assert_eq!(result, vec!["m1".to_string()]);
    }

    // ===========================================================
    // validate_key — delegates to probe_models
    // ===========================================================

    async fn validate_key_delegates(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list", "data": [{"id": "m1"}]
            })))
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "m1".to_string());
        let result = provider.validate_key("").await;
        assert_eq!(result, ValidationResult::Valid);
    }

    #[tokio::test]
    async fn validate_key_ollama_delegates_to_probe() {
        validate_key_delegates(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn validate_key_lm_studio_delegates_to_probe() {
        validate_key_delegates(OpenAiCompatPreset::LmStudio).await;
    }

    #[tokio::test]
    async fn validate_key_maps_401_to_invalid_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let provider =
            OpenAICompatProvider::ollama(server.uri(), Some("bad".into()), "m1".to_string());
        assert_eq!(
            provider.validate_key("bad").await,
            ValidationResult::InvalidKey
        );
    }

    // ===========================================================
    // stream_turn — text-only / single tool / multi-tool / harmony /
    // reasoning / 5xx retry / mid-stream error
    // ===========================================================

    fn sse_body(frames: &[&str]) -> String {
        let mut out = String::new();
        for frame in frames {
            out.push_str(&format!("data: {frame}\n\n"));
        }
        out.push_str("data: [DONE]\n\n");
        out
    }

    async fn collect_events(
        mut stream: BoxStream<'static, StreamEvent>,
    ) -> Vec<ProviderStreamEvent> {
        let mut out = Vec::new();
        while let Some(ev) = stream.next().await {
            out.push(ev);
        }
        out
    }

    fn complete_block(events: &[ProviderStreamEvent]) -> &Block {
        let turn = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .expect("expected Complete event");
        turn.content.first().expect("expected at least one block")
    }

    async fn stream_text_only(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}]}"#,
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":" world"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "m".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("hi")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let Block::Text(t) = complete_block(&events) else {
            panic!("expected Text");
        };
        assert_eq!(t, "hello world");
    }

    #[tokio::test]
    async fn stream_text_only_ollama() {
        stream_text_only(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_text_only_lm_studio() {
        stream_text_only(OpenAiCompatPreset::LmStudio).await;
    }

    async fn stream_single_tool_call(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"git_status","arguments":"{\"path\":\".\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "m".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("status")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let turn = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
        let Block::ToolCall { name, args, .. } = &turn.content[0] else {
            panic!("expected ToolCall");
        };
        assert_eq!(name, "git_status");
        assert_eq!(args, &json!({"path": "."}));
    }

    #[tokio::test]
    async fn stream_single_tool_call_ollama() {
        stream_single_tool_call(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_single_tool_call_lm_studio() {
        stream_single_tool_call(OpenAiCompatPreset::LmStudio).await;
    }

    async fn stream_multi_tool_call(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"tool_a","arguments":"{}"}},{"index":1,"id":"b","type":"function","function":{"name":"tool_b","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "m".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("multi")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let turn = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(turn.content.len(), 2);
    }

    #[tokio::test]
    async fn stream_multi_tool_call_ollama() {
        stream_multi_tool_call(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_multi_tool_call_lm_studio() {
        stream_multi_tool_call(OpenAiCompatPreset::LmStudio).await;
    }

    async fn stream_harmony_leak_sanitized(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"git_status<|channel|>analysis","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "gpt-oss:120b".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("x")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let turn = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .unwrap();
        let Block::ToolCall { name, .. } = &turn.content[0] else {
            panic!("expected ToolCall");
        };
        assert_eq!(name, "git_status", "harmony token must be stripped");
    }

    #[tokio::test]
    async fn stream_harmony_leak_sanitized_ollama() {
        stream_harmony_leak_sanitized(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_harmony_leak_sanitized_lm_studio() {
        stream_harmony_leak_sanitized(OpenAiCompatPreset::LmStudio).await;
    }

    async fn stream_reasoning_via_primary(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning":"thinking..."},"finish_reason":null}]}"#,
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "gpt-oss:20b".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("think")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let turn = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .unwrap();
        // Reasoning block first, text block second.
        assert_eq!(turn.content.len(), 2);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque first");
        };
        assert_eq!(opaque["kind"], "reasoning");
        assert_eq!(opaque["content"], "thinking...");
    }

    #[tokio::test]
    async fn stream_reasoning_via_primary_ollama() {
        stream_reasoning_via_primary(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_reasoning_via_primary_lm_studio() {
        stream_reasoning_via_primary(OpenAiCompatPreset::LmStudio).await;
    }

    async fn stream_reasoning_via_alias(preset: OpenAiCompatPreset) {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"alias thinking"},"finish_reason":null}]}"#,
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "qwen3.6:35b".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("think")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let turn = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .unwrap();
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque");
        };
        assert_eq!(opaque["content"], "alias thinking");
    }

    #[tokio::test]
    async fn stream_reasoning_via_alias_ollama() {
        stream_reasoning_via_alias(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_reasoning_via_alias_lm_studio() {
        stream_reasoning_via_alias(OpenAiCompatPreset::LmStudio).await;
    }

    async fn stream_5xx_retry_succeeds(preset: OpenAiCompatPreset) {
        // First call returns 502; second succeeds. Wiremock's
        // up_to_n_times sequencing handles this.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::new(preset, server.uri(), None, "m".to_string());
        let stream = provider
            .stream_turn(&[ApiMessage::user_text("hi")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .unwrap();
        let events = collect_events(stream).await;
        let Block::Text(t) = complete_block(&events) else {
            panic!("expected Text");
        };
        assert_eq!(t, "recovered");
    }

    #[tokio::test]
    async fn stream_5xx_retry_succeeds_ollama() {
        stream_5xx_retry_succeeds(OpenAiCompatPreset::Ollama).await;
    }
    #[tokio::test]
    async fn stream_5xx_retry_succeeds_lm_studio() {
        stream_5xx_retry_succeeds(OpenAiCompatPreset::LmStudio).await;
    }

    #[tokio::test]
    async fn stream_4xx_does_not_retry() {
        // 4xx other than 5xx must not retry. Bad-bearer 401 case.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .expect(1)
            .mount(&server)
            .await;
        let provider =
            OpenAICompatProvider::ollama(server.uri(), Some("bad".into()), "m".to_string());
        let err = provider
            .stream_turn(&[ApiMessage::user_text("hi")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .err()
            .expect("expected error");
        match err {
            ProviderError::Http { status, .. } => assert_eq!(status, 401),
            other => panic!("expected Http 401, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_persistent_5xx_propagates_after_retry() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503))
            .expect(2)
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::ollama(server.uri(), None, "m".to_string());
        let err = provider
            .stream_turn(&[ApiMessage::user_text("hi")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .err()
            .expect("expected error");
        match err {
            ProviderError::Http { status, .. } => assert_eq!(status, 503),
            other => panic!("expected Http 503, got {other:?}"),
        }
    }

    // ===========================================================
    // Provider trait basics + tool manifest
    // ===========================================================

    #[test]
    fn ollama_kind_and_display_name() {
        let p = OpenAICompatProvider::ollama(
            "http://localhost:11434".to_string(),
            None,
            "gpt-oss:20b".to_string(),
        );
        assert_eq!(p.kind(), ProviderKind::Ollama);
        assert_eq!(p.display_name(), "gpt-oss:20b");
    }

    #[test]
    fn lm_studio_kind_and_display_name() {
        let p = OpenAICompatProvider::lm_studio(
            "http://localhost:1234".to_string(),
            None,
            "qwen3.6:35b".to_string(),
        );
        assert_eq!(p.kind(), ProviderKind::LmStudio);
        assert_eq!(p.display_name(), "qwen3.6:35b");
    }

    #[test]
    fn build_tool_manifest_produces_sorted_function_array() {
        let p = OpenAICompatProvider::ollama(
            "http://x".to_string(),
            None,
            "m".to_string(),
        );
        let descriptors: Vec<&'static ToolDescriptor> =
            crate::tools::registry::all_descriptors().collect();
        let manifest = p.build_tool_manifest(&descriptors);
        // wire_json is a Vec<{type:"function",function:...}>
        let arr = manifest.wire_json.as_array().expect("array");
        assert!(arr.len() >= 70);
        for tool in arr {
            assert_eq!(tool["type"], "function");
        }
        // Sorted by name: the manifest is part of the prompt prefix a
        // local server caches, so its order must not depend on link order.
        let names: Vec<&str> = arr
            .iter()
            .map(|t| t["function"]["name"].as_str().expect("name"))
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
    }

    #[test]
    fn preset_default_base_url_matches_documented_ports() {
        assert_eq!(
            OpenAiCompatPreset::Ollama.default_base_url(),
            "http://localhost:11434"
        );
        assert_eq!(
            OpenAiCompatPreset::LmStudio.default_base_url(),
            "http://localhost:1234"
        );
    }

    #[test]
    fn known_effort_ladder_names_documented_sets_only() {
        assert_eq!(known_effort_ladder("qwen/qwen3.8-27b"), Some(&["low", "medium", "xhigh"][..]));
        assert_eq!(known_effort_ladder("qwen3.8:27b"), Some(&["low", "medium", "xhigh"][..]));
        assert_eq!(known_effort_ladder("openai/gpt-oss-20b"), Some(&["low", "medium", "high"][..]));
        assert_eq!(known_effort_ladder("o3-mini"), Some(&["low", "medium", "high"][..]));
        // ollama.com's `/api/show`, 2026-10-22 and 2026-12-18 (off aside:
        // not an `/effort` level). Ergo lists none.
        for model in ["deepseek-v4-pro:cloud", "deepseek-v4.1-flash:cloud", "glm-5.4:cloud"] {
            assert_eq!(known_effort_ladder(model), Some(&["low", "high", "max"][..]), "{model}");
        }
        assert_eq!(known_effort_ladder("kimi-k3.1-pro:cloud"), Some(&["low", "medium", "high", "max"][..]));
        assert_eq!(known_effort_ladder("ergo:cloud"), None);
        // Ollama's Nemotron 3.5 Super renderer: `medium`, beside on and off.
        assert_eq!(known_effort_ladder("nemotron-3.5-super:120b-a12b-nvfp4"), Some(&["medium"][..]));
        // Qwen4's model card: three levels, and no `medium` among them.
        for model in ["qwen4:35b-a3b-nvfp4", "qwen4:35b-a3b-q4_K_M", "qwen/qwen4-35b-a3b"] {
            assert_eq!(known_effort_ladder(model), Some(&["low", "high", "xhigh"][..]), "{model}");
        }
        // Inkling 2 Mini: the renderer's levels, `none` aside.
        for model in ["inkling-2-mini:26b-a5b-nvfp4", "inkling2-mini:latest"] {
            assert_eq!(known_effort_ladder(model), Some(&["minimal", "low", "medium", "high", "xhigh", "max"][..]), "{model}");
        }
        // Muse Glimmer 1.5: its renderer's four words, by either tag and by a
        // name of another server's; no word is sent while none is set, since
        // the renderer is at its top strength by itself. Another version of
        // the model is not known by 1.5's levels.
        for model in ["muse-glimmer-1.5:30b-nvfp4", "muse-glimmer-1.5:30b-mlx-bf16", "meta-models/Muse-Glimmer-1.5-30B-GGUF"] {
            assert_eq!(known_effort_ladder(model), Some(&["low", "medium", "high", "xhigh"][..]), "{model}");
            assert_eq!(reasoning_effort_for_model(model), None, "{model}");
        }
        assert_eq!(known_effort_ladder("muse-glimmer-2:30b"), None);
        // Qwen3.6 and Gemma 4 are on or off → no hint, no warning basis.
        assert_eq!(known_effort_ladder("qwen/qwen3.6-27b"), None);
        assert_eq!(known_effort_ladder("gemma4:12b-mlx"), None);
        assert_eq!(known_effort_ladder("llama3.3"), None);
    }

    #[test]
    fn reasoning_effort_for_model_sends_each_evaluated_model_its_top_level() {
        // William, 2026-10-22: the models under evaluation get a preset
        // like V4-Pro's, the top of each one's levels; 2026-12-18: GLM 5.4
        // and Kimi K3.1 Pro in GLM 5.3's and Kimi K3's places. Ergo lists
        // no levels, and is sent none.
        for model in ["deepseek-v4.1-flash:cloud", "glm-5.4:cloud", "kimi-k3.1-pro:cloud", "GLM-5.4:cloud"] {
            assert_eq!(reasoning_effort_for_model(model), Some("max"), "{model}");
        }
        assert_eq!(reasoning_effort_for_model("ergo:cloud"), None);
        // Every Qwen3.8 build on the roster, on either server.
        for model in [
            "qwen3.8:27b-mxfp8",
            "qwen3.8:27b-mlx-bf16",
            "qwen/qwen3.8-27b",
            "mlx-community/Qwen3.8-27B-bf16",
            "qwen3.8-27b",
        ] {
            assert_eq!(reasoning_effort_for_model(model), Some("xhigh"), "{model}");
        }
        // Qwen4 35B-A3B, by any build's name: the top of its three levels,
        // above the `high` it runs at when nothing is sent.
        for model in ["qwen4:35b-a3b-nvfp4", "qwen4:35b-a3b-q4_K_M", "qwen4:35b-a3b", "qwen4", "qwen/qwen4-35b-a3b", "Qwen4-35B-A3B-Q4_K_M.gguf"] {
            assert_eq!(reasoning_effort_for_model(model), Some("xhigh"), "{model}");
        }
    }

    /// PrismML's Bonsai 2 and 2.5 are ternary builds of Qwen3.8 27B on
    /// Qwen3.8's chat template (William, 2026-12-21: "treat bonsai-2 like
    /// Qwen3.8 on Ollama"): by any server's name for them they are sent
    /// `xhigh`, take Qwen3.8's three levels and get their earlier reasoning
    /// back. PrismML's earlier Bonsai 27B, whose names begin the same, is a
    /// build of Qwen3.6 and is sent none of it.
    #[test]
    fn prismmls_bonsai_2_builds_are_sent_what_a_qwen38_build_is() {
        for model in [
            "bonsai-2:27b",
            "bonsai-2:27b-q2_0",
            "bonsai-2",
            "prism-ml/Ternary-Bonsai-2.5-27B-GGUF",
            "ternary-bonsai-2-27b",
            "Ternary-Bonsai-2.5-27B-Q2_0-mtp.gguf",
        ] {
            assert_eq!(reasoning_effort_for_model(model), Some("xhigh"), "{model}");
            assert_eq!(known_effort_ladder(model), Some(&["low", "medium", "xhigh"][..]), "{model}");
            for preset in [OpenAiCompatPreset::Ollama, OpenAiCompatPreset::LmStudio] {
                assert!(keeps_reasoning(preset, model), "{model} on {preset:?}");
            }
        }
        for model in ["prism-ml/Bonsai-27B-gguf", "bonsai-27b", "prism-ml/Ternary-Bonsai-27B-mlx-2bit", "lmstudio-community/Bonsai-27B-GGUF"] {
            assert_eq!(reasoning_effort_for_model(model), None, "{model}");
            assert_eq!(known_effort_ladder(model), None, "{model}");
            for preset in [OpenAiCompatPreset::Ollama, OpenAiCompatPreset::LmStudio] {
                assert!(!keeps_reasoning(preset, model), "{model} on {preset:?}");
            }
        }
    }

    #[test]
    fn the_models_already_at_their_top_setting_get_no_level() {
        // With nothing sent these think at their highest setting: a level
        // changes nothing on Ollama, and Qwen3.6 on LM Studio would log
        // `No valid custom reasoning fields found`.
        for model in [
            "qwen3.6:27b-mxfp8",
            "qwen/qwen3.6-27b",
            "gemma4:12b-mlx",
            "gemma4:31b-mlx",
            "gemma4:12b",
            "nemotron-3.5-super:120b-a12b-nvfp4",
            "nativ-community/NVIDIA-Nemotron-3.5-Super-VL-120B-A12B-NVFP4",
        ] {
            assert_eq!(reasoning_effort_for_model(model), None, "{model}");
        }
    }

    #[test]
    fn a_model_under_evaluation_without_a_preset_runs_at_its_servers_default() {
        // Nothing is sent to Inkling 2 Mini, and Ollama's renderer then
        // takes the model's own default, `high`, below the top of its
        // levels: the Effort column of the recommended models page says
        // `none (high)`. Its levels are known, so `/effort` takes each of
        // its five without a warning.
        let model = "inkling-2-mini:26b-a5b-nvfp4";
        assert_eq!(reasoning_effort_for_model(model), None);
        assert!(["low", "medium", "high", "xhigh", "max"].iter().all(|level| known_effort_ladder(model).is_some_and(|ladder| ladder.contains(level))));
        let page = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md")).unwrap();
        let row = page.lines().find(|line| line.starts_with("| Ollama |") && line.contains(&format!("`{model}`"))).expect("its row");
        assert!(row.contains("| none (`high`) | under evaluation |"), "{row}");
    }

    /// The page's Effort column against the routing, for every row of the
    /// two local servers: a level in backticks where one is sent, and
    /// `none (…)` where nothing is. A preset that the page does not say,
    /// or one the page says and the code does not send, fails here.
    #[test]
    fn the_recommended_models_page_says_what_each_local_row_is_sent() {
        let page = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md")).unwrap();
        let header = "| Server | Model | Tag | Size | Context | Effort sent (default) | Status |";
        assert!(page.contains(header), "the table's columns are the ones this test reads");
        let mut rows = Vec::new();
        for line in page.lines().filter(|line| line.starts_with("| Ollama |") || line.starts_with("| LM Studio |")) {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let (tag, effort) = (cells[3].trim_matches('`'), cells[6]);
            match reasoning_effort_for_model(tag) {
                Some(level) => assert_eq!(effort, format!("`{level}`"), "{tag} is sent {level}: {line}"),
                None => assert!(effort.starts_with("none ("), "{tag} is sent nothing: {line}"),
            }
            rows.push(tag);
        }
        assert!(rows.len() >= 13 && rows.contains(&"qwen4:35b-a3b-nvfp4") && rows.contains(&"qwen/qwen3.8-27b"), "the rows were found: {rows:?}");
    }

    /// The page's Ollama Cloud table against the routing: each row's Effort
    /// column says the level the brain sends its tag, or `none (…)` where
    /// it sends none. A cloud preset the page does not say, or one it says
    /// and the code does not send, fails here.
    #[test]
    fn the_recommended_models_page_says_what_each_cloud_row_is_sent() {
        let page = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md")).unwrap();
        let header = "| Model | Tag | Parameters | Context | Input | Effort sent (default) | Status |";
        let table = page.split_once(header).expect("the cloud table's columns are the ones this test reads").1;
        let mut tags = Vec::new();
        for line in table.lines().skip(2).take_while(|line| line.starts_with("| ")) {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let (tag, effort) = (cells[2].trim_matches('`'), cells[6]);
            match reasoning_effort_for_model(tag) {
                Some(level) => assert_eq!(effort, format!("`{level}`"), "{tag} is sent {level}: {line}"),
                None => assert!(effort.starts_with("none ("), "{tag} is sent nothing: {line}"),
            }
            tags.push(tag);
        }
        assert_eq!(tags, ["deepseek-v4-pro:cloud", "deepseek-v4.1-flash:cloud", "glm-5.4:cloud", "kimi-k3.1-pro:cloud", "ergo:cloud"]);
    }

    /// Every row of the two local servers on the recommended models page:
    /// the Qwen3.8, Qwen4 and Inkling 2 Mini rows get the reasoning of
    /// their earlier turns back, by the tag the row names, and no other row
    /// does. The family is read from the row's Model column, apart from the
    /// test the code makes of the tag: a row the two disagree on fails.
    #[test]
    fn on_the_local_servers_the_models_whose_templates_write_earlier_reasoning_get_it_back_and_no_other_does() {
        let page = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md")).unwrap();
        let (mut rows, mut kept) = (0usize, Vec::new());
        for line in page.lines().filter(|line| line.starts_with("| Ollama |") || line.starts_with("| LM Studio |")) {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let (model, tag) = (cells[2], cells[3].trim_matches('`'));
            let preset = if line.starts_with("| Ollama |") { OpenAiCompatPreset::Ollama } else { OpenAiCompatPreset::LmStudio };
            // Bonsai 2 is a build of Qwen3.8 27B on its template.
            let template_writes_it = ["Qwen3.8 ", "Qwen4 ", "Inkling 2 Mini ", "Bonsai 2 "].iter().any(|family| model.starts_with(family));
            assert_eq!(keeps_reasoning(preset, tag), template_writes_it, "{line}");
            if template_writes_it {
                kept.push(tag);
            }
            rows += 1;
        }
        assert!(rows >= 13, "the rows were found: {rows}");
        for tag in ["qwen3.8:27b-mxfp8", "qwen3.8-flash-next:125b-mlx", "inkling-2-mini:26b-a5b-nvfp4", "qwen4:35b-a3b-nvfp4", "qwen/qwen3.8-27b"] {
            assert!(kept.contains(&tag), "{tag} among {kept:?}");
        }
        // A name the page does not have is told the same way; a Qwen3.5
        // or Qwen3.6 build, a Gemma and a cloud model are sent none.
        for (preset, tag, keeps) in [
            (OpenAiCompatPreset::LmStudio, "Qwen4-35B-A3B-Q4_K_M.gguf", true),
            (OpenAiCompatPreset::Ollama, "inkling2-mini:latest", true),
            (OpenAiCompatPreset::Ollama, "qwen3.6:27b-mxfp8", false),
            (OpenAiCompatPreset::LmStudio, "qwen/qwen3.5-9b", false),
            (OpenAiCompatPreset::Ollama, "gemma4:31b-mxfp8", false),
            (OpenAiCompatPreset::Ollama, "deepseek-v4.1-flash:cloud", false),
        ] {
            assert_eq!(keeps_reasoning(preset, tag), keeps, "{tag}");
        }
    }

    /// A stored turn's reasoning reaches each local server's model in front
    /// of the answer, under the name that server reads: the history as the
    /// turn loop makes it (`media::replay::put_back_reasoning`), the request
    /// body as the server receives it.
    #[tokio::test]
    async fn a_stored_turns_reasoning_reaches_each_local_server_under_the_name_it_reads() {
        use crate::brain::Message;
        for (preset, model, field, other) in [
            (OpenAiCompatPreset::Ollama, "qwen3.8:27b-mxfp8", "reasoning", "reasoning_content"),
            (OpenAiCompatPreset::LmStudio, "qwen/qwen3.8-27b", "reasoning", "reasoning_content"),
        ] {
            let server = MockServer::start().await;
            let body = sse_body(&[r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"4731"},"finish_reason":"stop"}]}"#]);
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body).insert_header("content-type", "text/event-stream"))
                .mount(&server)
                .await;
            let history = vec![
                Message::user("Think of a number."),
                Message::assistant("Chosen").with_reasoning(Some("The number is 4731.".to_string())),
                Message::user("Which number?"),
            ];
            let mut api: Vec<ApiMessage> = history.iter().map(crate::media::replay::legacy_message_to_api).collect();
            crate::media::replay::put_back_reasoning(&mut api, &history);
            let provider = OpenAICompatProvider::new(preset, server.uri(), None, model.to_string());
            let _stream = provider.stream_turn(&api, &system_bundle(), &ToolManifest { wire_json: json!([]) }, LlmRequestOptions::default()).await.unwrap();
            let requests = server.received_requests().await.unwrap();
            let sent: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
            let answer = sent["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").expect("the earlier answer is sent");
            assert_eq!(answer[field], "The number is 4731.", "{preset:?}: {answer}");
            assert!(answer.get(other).is_none(), "{preset:?} is sent the reasoning once: {answer}");
            assert_eq!(answer["content"], "Chosen", "{preset:?}: {answer}");
        }
    }

    #[test]
    fn an_automatic_level_is_on_the_models_own_ladder() {
        // Ollama runs a level the model does not list at the model's
        // default (`ResolveThinking`): Qwen3.8 sent `high` would run at
        // `medium`.
        for model in [
            "deepseek-v4-pro:cloud",
            "deepseek-v4.1-flash:cloud",
            "glm-5.4:cloud",
            "kimi-k3.1-pro:cloud",
            "qwen3.8:27b-mxfp8",
            "qwen/qwen3.8-27b",
            "qwen4:35b-a3b-nvfp4",
            "gpt-oss:20b",
            "o3-mini",
        ] {
            let level = reasoning_effort_for_model(model).expect(model);
            let ladder = known_effort_ladder(model).expect(model);
            assert!(ladder.contains(&level), "{model}: {level} is not on {ladder:?}");
        }
    }

    #[test]
    fn reasoning_effort_for_model_routes_gpt_oss_to_high() {
        assert_eq!(reasoning_effort_for_model("gpt-oss:20b"), Some("high"));
        assert_eq!(reasoning_effort_for_model("gpt-oss:120b"), Some("high"));
        assert_eq!(
            reasoning_effort_for_model("openai/gpt-oss-120b"),
            Some("high")
        );
    }

    #[test]
    fn reasoning_effort_for_model_routes_o_series_to_high() {
        assert_eq!(reasoning_effort_for_model("o1-mini"), Some("high"));
        assert_eq!(reasoning_effort_for_model("o1-preview"), Some("high"));
        assert_eq!(reasoning_effort_for_model("o3-mini"), Some("high"));
        assert_eq!(reasoning_effort_for_model("o3-pro-2026"), Some("high"));
        assert_eq!(
            reasoning_effort_for_model("o4-mini-preview"),
            Some("high")
        );
    }

    #[test]
    fn reasoning_effort_for_model_routes_thinking_variants_to_high() {
        assert_eq!(
            reasoning_effort_for_model("qwen3.6-32b-thinking-mlx-4bit"),
            Some("high")
        );
        assert_eq!(
            reasoning_effort_for_model("Claude-3.5-thinking"),
            Some("high")
        );
        assert_eq!(
            reasoning_effort_for_model("unsloth/Qwen3-thinking-32b"),
            Some("high")
        );
    }

    #[test]
    fn reasoning_effort_for_model_routes_deepseek_r_to_high() {
        assert_eq!(
            reasoning_effort_for_model("deepseek-r1:32b"),
            Some("high")
        );
        assert_eq!(reasoning_effort_for_model("DeepSeek-r2-7B"), Some("high"));
    }

    #[test]
    fn reasoning_effort_for_model_returns_none_for_standard_models() {
        // Non-reasoning models — sending reasoning_effort to these
        // produces "No valid custom reasoning fields found" warnings
        // in LM Studio's server logs.
        assert_eq!(
            reasoning_effort_for_model("unsloth/Qwen3.6-35B-A3B-UD-MLX-4bit"),
            None
        );
        assert_eq!(reasoning_effort_for_model("qwen3.6:35b"), None);
        assert_eq!(reasoning_effort_for_model("llama3.2:8b"), None);
        assert_eq!(reasoning_effort_for_model("mistral:7b"), None);
        assert_eq!(
            reasoning_effort_for_model("mlx-community/Llama-3.3-70B-Instruct"),
            None
        );
        // Bare `o1` / `o3` / `o4` substrings shouldn't false-positive
        // (only the canonical OpenAI o-series-mini/pro/preview names).
        assert_eq!(reasoning_effort_for_model("hello1"), None);
        assert_eq!(reasoning_effort_for_model("o3"), None);
    }

    #[test]
    fn reasoning_effort_for_model_routes_deepseek_v4_pro_to_max() {
        // Per `api-docs.deepseek.com/guides/thinking_mode`, V4-Pro
        // selects Max thinking via `reasoning_effort: "max"`. Matches
        // both bare `deepseek-v4-pro` and the `:cloud` variant.
        assert_eq!(
            reasoning_effort_for_model("deepseek-v4-pro"),
            Some("max")
        );
        assert_eq!(
            reasoning_effort_for_model("deepseek-v4-pro:cloud"),
            Some("max")
        );
        assert_eq!(
            reasoning_effort_for_model("DeepSeek-v4-Pro:cloud"),
            Some("max")
        );
        // Narrow scope: V4-Flash, retired from Ollama Cloud on
        // 2026-08-27, stays `None`; V4.1 Flash has its own entry
        // (`reasoning_effort_for_model_sends_each_evaluated_model_its_top_level`).
        assert_eq!(reasoning_effort_for_model("deepseek-v4-flash"), None);
        assert_eq!(
            reasoning_effort_for_model("deepseek-v4-flash:cloud"),
            None
        );
    }

    /// The model server takes its key, on its socket: a native model's
    /// request is made there and carries it, read from embrad's file at the
    /// send, and so do the check of a key and the two probes, the models'
    /// list and the window (`/props`).
    #[tokio::test]
    async fn a_native_request_and_both_probes_carry_the_model_servers_key_over_its_socket() {
        let body = sse_body(&[r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#]);
        let (root, env) = crate::native_model::test_support::machine("server-key");
        let heads = crate::native_model::test_support::serve(
            &env,
            vec![
                ("/v1/chat/completions", "text/event-stream", body),
                ("/v1/models", "application/json", json!({"object": "list", "data": [{"id": "qwen3.8-27b", "object": "model"}]}).to_string()),
                ("/props", "application/json", json!({"default_generation_settings": {"n_ctx": 65536}}).to_string()),
            ],
        );
        std::fs::write(&env.key, "stand-in-key\n").unwrap();
        let base = embra_boot::native_model::BASE_URL.to_string();
        let native = OpenAICompatProvider::new(OpenAiCompatPreset::Native, base.clone(), None, "qwen3.8-27b".to_string()).with_native_env(env.clone());
        let turn = [ApiMessage::User { content: vec![Block::Text("hello".into())] }];
        let manifest = ToolManifest { wire_json: json!([]) };
        let events = collect_events(native.stream_turn(&turn, &system_bundle(), &manifest, LlmRequestOptions::default()).await.unwrap()).await;
        assert!(events.iter().any(|event| matches!(event, StreamEvent::Complete(_))), "{events:?}");
        assert_eq!(native.validate_key("stand-in-key").await, ValidationResult::Valid);
        let target = crate::provider::health::ProbeTarget { kind: ProviderKind::Native, model: "qwen3.8-27b".into(), key: "stand-in-key".into(), endpoint: base };
        let probed = crate::provider::health::probe_on(Some(&target), &env).await;
        assert!(matches!(probed.context_window, Some(crate::provider::health::ContextWindow::Loaded { tokens: 65536, .. })), "{probed:?}");
        let heads = heads.lock().unwrap().clone();
        let paths: Vec<&str> = heads.iter().filter_map(|head| head.split_whitespace().nth(1)).collect();
        assert_eq!(paths, ["/v1/chat/completions", "/v1/models", "/v1/models", "/props"]);
        for head in &heads {
            assert!(head.lines().any(|line| line.eq_ignore_ascii_case("authorization: Bearer stand-in-key")), "{head}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Ollama and LM Studio are asked what the call cost, and the size of
    /// the request they then say after the reply's end is the reading of
    /// the session the call was for; a native model's server is asked
    /// nothing and says it in its timings. A call that names no session
    /// (a judge's, `native_ask`'s) leaves no reading. A request the server
    /// refuses for its size is the session's reading at the size the
    /// server named, before the stream or inside it, and any other failure
    /// is none.
    #[tokio::test]
    async fn a_local_server_is_asked_what_a_call_cost_and_its_answer_is_the_sessions_reading() {
        use crate::provider::context;
        let bundle = |session: &str| SystemPromptBundle { text: "you are a test".to_string(), session_name: session.to_string() };
        let sent = |n: usize, requests: &[wiremock::Request]| -> JsonValue { serde_json::from_slice(&requests[n].body).unwrap() };
        let counted = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":934,\"prompt_tokens_details\":{\"cached_tokens\":910},\"completion_tokens\":24,\"total_tokens\":958}}\n\ndata: [DONE]\n\n";
        for (preset, model, session) in [
            (OpenAiCompatPreset::Ollama, "reading-test-ollama", "reading-test-session-ollama"),
            (OpenAiCompatPreset::LmStudio, "reading-test-lm-studio", "reading-test-session-lm-studio"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(200).set_body_string(counted).insert_header("content-type", "text/event-stream")).mount(&server).await;
            let provider = OpenAICompatProvider::new(preset, server.uri(), None, model.to_string());
            let events = collect_events(provider.stream_turn(&[ApiMessage::user_text("hello")], &bundle(session), &empty_manifest(), LlmRequestOptions::default()).await.unwrap()).await;
            assert!(events.iter().any(|e| matches!(e, StreamEvent::Complete(_))), "{model}: {events:?}");
            assert_eq!(sent(0, &server.received_requests().await.unwrap())["stream_options"], json!({"include_usage": true}), "{model}");
            let reading = context::read_by(session, model).expect("the server's count is the session's reading");
            assert_eq!((reading.tokens, reading.refused), (934, false), "{model}: the whole prompt, the cached part in it");
            // A call that names no session: the judge's.
            collect_events(provider.stream_turn(&[ApiMessage::user_text("hello")], &bundle(""), &empty_manifest(), LlmRequestOptions::default()).await.unwrap()).await;
            assert_eq!(context::read_by("", model), None, "{model}");
        }

        // A native model's server: asked nothing more, and its timings say what its cache held and what it read.
        let server = MockServer::start().await;
        let timed = sse_body(&[r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],"timings":{"cache_n":23398,"prompt_n":4,"predicted_n":13}}"#]);
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(200).set_body_string(timed).insert_header("content-type", "text/event-stream")).mount(&server).await;
        let native = OpenAICompatProvider::new(OpenAiCompatPreset::Native, server.uri(), None, "reading-test-not-of-the-catalogue".to_string());
        collect_events(native.stream_turn(&[ApiMessage::user_text("hello")], &bundle("reading-test-session-native"), &empty_manifest(), LlmRequestOptions::default()).await.unwrap()).await;
        assert!(sent(0, &server.received_requests().await.unwrap()).get("stream_options").is_none(), "a native request is the one it was");
        assert_eq!(context::read_by("reading-test-session-native", "reading-test-not-of-the-catalogue").map(|reading| reading.tokens), Some(23_402));

        // Refused for its size before any stream (Ollama, an MLX build), and inside the stream (LM Studio).
        let (model, session) = ("reading-test-refused", "reading-test-session-refused");
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(400).set_body_string(r#"{"error":{"message":"input length (268939 tokens) exceeds the model's maximum context length (262144 tokens)","type":"invalid_request_error","param":null,"code":null}}"#)).mount(&server).await;
        let ollama = OpenAICompatProvider::new(OpenAiCompatPreset::Ollama, server.uri(), None, model.to_string());
        assert!(matches!(ollama.stream_turn(&[ApiMessage::user_text("hello")], &bundle(session), &empty_manifest(), LlmRequestOptions::default()).await, Err(ProviderError::Http { status: 400, .. })));
        assert_eq!(context::read_by(session, model).map(|reading| (reading.tokens, reading.refused)), Some((268_939, true)));
        assert_eq!(context::stated_window(model), Some(262_144));

        let (model, session) = ("reading-test-refused-inside", "reading-test-session-refused-inside");
        let server = MockServer::start().await;
        let inside = "event: error\ndata: {\"error\":{\"message\":\"Engine protocol predict request returned 400: {\\\"error\\\":{\\\"code\\\":400,\\\"message\\\":\\\"request (12714 tokens) exceeds the available context size (8192 tokens), try increasing it\\\",\\\"type\\\":\\\"exceed_context_size_error\\\",\\\"n_prompt_tokens\\\":12714,\\\"n_ctx\\\":8192}}\"}}\n\n";
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(200).set_body_string(inside).insert_header("content-type", "text/event-stream")).mount(&server).await;
        let lm_studio = OpenAICompatProvider::new(OpenAiCompatPreset::LmStudio, server.uri(), None, model.to_string());
        let events = collect_events(lm_studio.stream_turn(&[ApiMessage::user_text("hello")], &bundle(session), &empty_manifest(), LlmRequestOptions::default()).await.unwrap()).await;
        assert!(matches!(events.last(), Some(StreamEvent::Error(said)) if said.contains("exceeds the available context size")), "{events:?}");
        assert_eq!(context::read_by(session, model).map(|reading| (reading.tokens, reading.refused)), Some((12_714, true)));
        assert_eq!(context::stated_window(model), Some(8192));

        // Any other refusal is no reading, and states no window.
        let (model, session) = ("reading-test-refused-otherwise", "reading-test-session-refused-otherwise");
        let server = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(400).set_body_string(r#"{"error":{"message":"model 'm' not found"}}"#)).mount(&server).await;
        let other = OpenAICompatProvider::new(OpenAiCompatPreset::Ollama, server.uri(), None, model.to_string());
        assert!(other.stream_turn(&[ApiMessage::user_text("hello")], &bundle(session), &empty_manifest(), LlmRequestOptions::default()).await.is_err());
        assert_eq!((context::read_by(session, model), context::stated_window(model)), (None, None));
    }

    /// A native model's request as its server gets it: thinking switched,
    /// the model card's sampling, no `reasoning_effort`, an earlier step's
    /// reasoning as `reasoning_content`, an image as a line of text, and
    /// no ask for a `usage`, which its server's timings stand in for. The
    /// same turn to LM Studio is the request it always was, with that ask.
    #[tokio::test]
    async fn a_native_models_request_is_the_presets_with_its_own_six_differences() {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"choices":[{"index":0,"delta":{"reasoning_content":"thinking"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],"timings":{"cache_n":23398,"prompt_n":4,"prompt_per_second":8.4,"predicted_n":13,"predicted_per_second":4.5}}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body).insert_header("content-type", "text/event-stream"))
            .mount(&server)
            .await;
        let manifest = ToolManifest {
            wire_json: json!([{"type": "function", "function": {"name": "time", "description": "x", "parameters": {"type":"object","properties":{}}}}]),
        };
        let image = crate::provider::ir::ImageData {
            media_type: "image/png".into(),
            data_b64: "AAAA".into(),
            width: 1,
            height: 1,
            name: "shot.png".into(),
        };
        let turn = [
            ApiMessage::User { content: vec![Block::Image(image), Block::Text("what time is it?".into())] },
            ApiMessage::Assistant {
                content: vec![
                    conv::reasoning_block("I need the time tool."),
                    Block::ToolCall { id: "c1".into(), name: "time".into(), args: json!({}), provider_opaque: None },
                ],
            },
            ApiMessage::User { content: vec![Block::ToolResult { call_id: "c1".into(), content: "12:34".into(), is_error: false, images: Vec::new() }] },
        ];
        let sent = |n: usize, requests: &[wiremock::Request]| -> JsonValue { serde_json::from_slice(&requests[n].body).unwrap() };

        // A name the catalogue does not have takes the first family's
        // shape: thinking is on unless the operator's level is `low`, and
        // no level is sent.
        let native = OpenAICompatProvider::new(OpenAiCompatPreset::Native, server.uri(), None, "not-of-the-catalogue".to_string());
        let events = collect_events(native.stream_turn(&turn, &system_bundle(), &manifest, LlmRequestOptions { include_reasoning: true }).await.unwrap()).await;
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ReasoningDelta(r) if r == "thinking")), "its reasoning is read: {events:?}");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Complete(_))), "a chunk with timings is a chunk: {events:?}");
        let direct = OpenAICompatProvider::new(OpenAiCompatPreset::Native, server.uri(), None, "not-of-the-catalogue".to_string())
            .with_reasoning_effort(Some("low".to_string()));
        let _ = direct.stream_turn(&turn, &system_bundle(), &manifest, LlmRequestOptions::default()).await.unwrap();
        let studio = OpenAICompatProvider::lm_studio(server.uri(), None, "qwen/qwen3.8-27b".to_string()).with_reasoning_effort(Some("low".to_string()));
        let _ = studio.stream_turn(&turn, &system_bundle(), &manifest, LlmRequestOptions::default()).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let (thinking, direct, studio) = (sent(0, &requests), sent(1, &requests), sent(2, &requests));
        assert_eq!(thinking["chat_template_kwargs"], json!({"enable_thinking": true}));
        assert_eq!((thinking["temperature"].as_f64(), thinking["top_p"].as_f64(), thinking["top_k"].as_u64()), (Some(1.0), Some(0.95), Some(20)));
        assert_eq!(direct["chat_template_kwargs"], json!({"enable_thinking": false}));
        assert_eq!((direct["temperature"].as_f64(), direct["top_p"].as_f64(), direct["presence_penalty"].as_f64()), (Some(0.7), Some(0.8), Some(1.5)));
        for native in [&thinking, &direct] {
            assert!(native.get("reasoning_effort").is_none(), "no levels: {native}");
            assert_eq!(native["model"], "not-of-the-catalogue");
            assert_eq!(native["tool_choice"], json!("auto"));
            assert_eq!(native["stream"], json!(true));
            assert!(native.get("stream_options").is_none(), "its timings say the request's size: {native}");
            let messages = native["messages"].as_array().unwrap();
            assert_eq!(messages[1]["content"], format!("{}\nwhat time is it?", native::IMAGE_LINE), "the image is a line of text");
            assert_eq!(messages[2]["reasoning_content"], "I need the time tool.");
            assert!(messages[2].get("reasoning").is_none());
            assert_eq!(messages[3]["role"], "tool");
            assert!(!native.to_string().contains("base64"), "no image leaves");
        }
        // A model whose family has levels (Qwen3.8 27B): a level of its own
        // is in the request with its card's sampling for thinking, which
        // has no presence penalty; a level of another provider is no word
        // at all, since its template answers one with an error; and `off`
        // is its switch, where `low` is a level.
        let ask = |effort: Option<&str>| {
            OpenAICompatProvider::new(OpenAiCompatPreset::Native, server.uri(), None, "qwen3.8-27b".to_string()).with_reasoning_effort(effort.map(str::to_string))
        };
        for effort in [Some("medium"), Some("low"), Some("high"), None, Some("off")] {
            let _ = ask(effort).stream_turn(&turn, &system_bundle(), &manifest, LlmRequestOptions::default()).await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let (medium, low, high, own, off) = (sent(3, &requests), sent(4, &requests), sent(5, &requests), sent(6, &requests), sent(7, &requests));
        assert_eq!((medium["reasoning_effort"].as_str(), low["reasoning_effort"].as_str()), (Some("medium"), Some("low")));
        for no_word in [&high, &own, &off] {
            assert!(no_word.get("reasoning_effort").is_none(), "{no_word}");
        }
        for thinks in [&medium, &low, &high, &own] {
            assert_eq!(thinks["chat_template_kwargs"], json!({"enable_thinking": true}));
            assert_eq!((thinks["temperature"].as_f64(), thinks["top_p"].as_f64(), thinks["presence_penalty"].as_f64()), (Some(1.0), Some(0.95), Some(0.0)));
            assert_eq!(thinks["model"], "qwen3.8-27b");
        }
        assert_eq!(off["chat_template_kwargs"], json!({"enable_thinking": false}));
        assert_eq!((off["temperature"].as_f64(), off["presence_penalty"].as_f64()), (Some(0.7), Some(1.5)));

        // LM Studio's request for the same turn: its level as typed, the
        // reasoning under the name it always had, the image as an image,
        // and none of a native model's fields.
        assert_eq!(studio["reasoning_effort"], "low");
        assert_eq!(studio["stream_options"], json!({"include_usage": true}), "a server that says the request's size only when asked");
        let messages = studio["messages"].as_array().unwrap();
        assert_eq!(messages[2]["reasoning"], "I need the time tool.");
        assert!(messages[2].get("reasoning_content").is_none());
        assert_eq!(messages[1]["content"][0]["type"], "image_url");
        for field in ["chat_template_kwargs", "temperature", "top_p", "top_k", "min_p", "presence_penalty"] {
            assert!(studio.get(field).is_none(), "{field}: {studio}");
        }
    }

    /// A native model's request asks the two records first. Nothing is sent
    /// to a port no server for this model will come to, and the operator
    /// reads why; with the server embrad keeps for the model, the request
    /// goes. (The wait for an embrad that has not followed yet is
    /// `native_model`'s own test, on the paused clock.)
    #[tokio::test]
    async fn a_native_models_request_is_sent_to_the_server_embrad_keeps_for_it_and_to_no_other() {
        use embra_boot::native_model::{self as contract, ServiceState, Wanted};
        let server = MockServer::start().await;
        let body = sse_body(&[r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body).insert_header("content-type", "text/event-stream"))
            .mount(&server)
            .await;
        let (_root, env) = crate::native_model::test_support::machine("provider-gate");
        let wanted = Wanted::new(contract::by_id("qwen3.8-27b").unwrap());
        let status = crate::native_model::test_support::status;
        let provider = || {
            OpenAICompatProvider::new(OpenAiCompatPreset::Native, server.uri(), None, "qwen3.8-27b".to_string()).with_native_env(env.clone())
        };
        let turn = [ApiMessage::user_text("hi")];
        let (system, tools) = (system_bundle(), empty_manifest());
        let sent = || async { server.received_requests().await.unwrap().len() };

        // The model's file is not installed: no server will come.
        contract::write_settings(&env.settings, Some(&wanted)).unwrap();
        contract::write_status(&env.status, &status(ServiceState::Unavailable, Some(wanted), "qwen3.8-27b is not installed")).unwrap();
        let Err(err) = provider().stream_turn(&turn, &system, &tools, LlmRequestOptions::default()).await else {
            panic!("a request went to a server that holds no model")
        };
        assert!(matches!(&err, ProviderError::Connect(_)), "{err:?}");
        assert_eq!(err.to_string(), "the native model is not loaded: qwen3.8-27b is not installed. /native shows what the model server is doing");
        // Nothing is asked for at all.
        contract::write_settings(&env.settings, None).unwrap();
        contract::write_status(&env.status, &status(ServiceState::Off, None, "")).unwrap();
        let Err(err) = provider().stream_turn(&turn, &system, &tools, LlmRequestOptions::default()).await else {
            panic!("a request went though no model is loaded")
        };
        assert_eq!(err.to_string(), "No native model is chosen. /native lists the models, and /native use <model> loads one (experimental).");
        assert_eq!(sent().await, 0, "nothing was sent");

        // embrad keeps the server for this model: the request goes.
        contract::write_settings(&env.settings, Some(&wanted)).unwrap();
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(wanted), "")).unwrap();
        let events = collect_events(provider().stream_turn(&turn, &system, &tools, LlmRequestOptions::default()).await.unwrap()).await;
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Complete(_))), "{events:?}");
        assert_eq!(sent().await, 1);

        // An image: a line of text to a server that was started without the
        // model's image file, the image itself to one that was started with
        // it. The status says which, and nothing else differs.
        let image = crate::provider::ir::ImageData { media_type: "image/png".into(), data_b64: "AAAA".into(), width: 1, height: 1, name: "dot.png".into() };
        let seen = [ApiMessage::user_with_images(vec![image], "what is this?")];
        assert!(!provider().reads_images().await.unwrap());
        let _ = collect_events(provider().stream_turn(&seen, &system, &tools, LlmRequestOptions::default()).await.unwrap()).await;
        let mut with_file = status(ServiceState::Ready, Some(wanted), "");
        with_file.images = true;
        contract::write_status(&env.status, &with_file).unwrap();
        assert!(provider().reads_images().await.unwrap());
        let _ = collect_events(provider().stream_turn(&seen, &system, &tools, LlmRequestOptions::default()).await.unwrap()).await;
        let requests = server.received_requests().await.unwrap();
        let (as_text, as_image): (JsonValue, JsonValue) = (serde_json::from_slice(&requests[1].body).unwrap(), serde_json::from_slice(&requests[2].body).unwrap());
        let user = |body: &JsonValue| body["messages"].as_array().unwrap().iter().find(|m| m["role"] == "user").cloned().unwrap();
        assert_eq!(user(&as_text)["content"], format!("{}\nwhat is this?", native::IMAGE_LINE));
        assert!(!as_text.to_string().contains("base64"), "nothing of the image is sent to a server that cannot read it");
        assert_eq!(user(&as_image)["content"][0], json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}));
        assert_eq!(user(&as_image)["content"][1], json!({"type": "text", "text": "what is this?"}));
        // The image file of another model's server says nothing for this one.
        let other = Wanted::new(contract::by_id("qwen4-35b-a3b").unwrap());
        let mut others = status(ServiceState::Ready, Some(other), "");
        others.images = true;
        contract::write_status(&env.status, &others).unwrap();
        assert!(!env.reads_images("qwen3.8-27b") && env.reads_images("qwen4-35b-a3b"));
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(wanted), "")).unwrap();
        assert_eq!(sent().await, 3);

        // A server preset asks nothing of the records, whatever they say.
        contract::write_status(&env.status, &status(ServiceState::Halted, Some(wanted), "ended")).unwrap();
        let studio = OpenAICompatProvider::lm_studio(server.uri(), None, "m".to_string()).with_native_env(env.clone());
        let _ = studio.stream_turn(&turn, &system, &tools, LlmRequestOptions::default()).await.unwrap();
        assert_eq!(sent().await, 4);
    }

    /// A native model's server that embrad has started does not listen
    /// until its backends have started. A request that finds nobody at its
    /// socket (no file yet, or one a server that was killed left) reads
    /// embrad's records at each refusal: it waits while they say the server
    /// is coming, and ends in embrad's words once they say none will come.
    /// With one retry a resume briefing at a boot was cut in that window.
    /// (The wait that ends with an answer is `native`'s own test.)
    #[tokio::test(start_paused = true)]
    async fn a_native_request_that_finds_nobody_listening_waits_for_embrads_word() {
        use embra_boot::native_model::{self as contract, ServiceState, Wanted};
        for left in [false, true] {
            let (_root, env) = crate::native_model::test_support::machine("nobody-listens");
            if left {
                std::fs::create_dir_all(env.socket.parent().unwrap()).unwrap();
                drop(std::os::unix::net::UnixListener::bind(&env.socket).unwrap());
            }
            assert_eq!(env.socket.exists(), left);
            let wanted = Wanted::new(contract::by_id("qwen3.8-27b").unwrap());
            let status = crate::native_model::test_support::status;
            contract::write_settings(&env.settings, Some(&wanted)).unwrap();
            // embrad has started the server, which does not listen yet.
            contract::write_status(&env.status, &status(ServiceState::Loading, Some(wanted), "")).unwrap();
            let provider = OpenAICompatProvider::new(OpenAiCompatPreset::Native, contract::BASE_URL.to_string(), None, "qwen3.8-27b".to_string())
                .with_native_env(env.clone());
            let (system, tools) = (system_bundle(), empty_manifest());
            let turn = [ApiMessage::user_text("hi")];
            let said = "the model server ended 3 times before it answered (signal 6: aborted); nothing more is tried until the settings change";
            let start = tokio::time::Instant::now();
            let embrad = async {
                // The server ends a third time before it answered, half a minute on.
                tokio::time::sleep(Duration::from_secs(30)).await;
                contract::write_status(&env.status, &status(ServiceState::Halted, Some(wanted), said)).unwrap();
            };
            // A day on the paused clock: a wait without a bound is at it at once.
            let (answer, ()) = tokio::time::timeout(Duration::from_secs(24 * 3600), async {
                tokio::join!(provider.stream_turn(&turn, &system, &tools, LlmRequestOptions::default()), embrad)
            })
            .await
            .expect("the request ends by its own bound");
            let Err(err) = answer else { panic!("nobody listens, and a stream came back") };
            assert!(matches!(err, ProviderError::Connect(_)), "{err:?}");
            assert_eq!(err.to_string(), format!("the native model is not loaded: {said}. /native shows what the model server is doing"));
            assert!(start.elapsed() >= Duration::from_secs(30), "it waited for embrad's word: {:?}", start.elapsed());
        }
    }

    #[tokio::test]
    async fn stream_turn_sends_tool_choice_as_string_not_object() {
        // LM Studio rejects `tool_choice: {"type":"auto"}` with
        // `Invalid tool_choice type: 'object'`. OpenAI canonical
        // form is the plain string `"auto"`. This test asserts the
        // wire body sends the string form when tools are present.
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider =
            OpenAICompatProvider::lm_studio(server.uri(), None, "qwen3.6:35b".to_string());
        // Manifest with one tool so has_tools is true and tool_choice
        // is emitted.
        let manifest = ToolManifest {
            wire_json: json!([{
                "type": "function",
                "function": {"name": "test", "description": "x", "parameters": {"type":"object","properties":{}}}
            }]),
        };
        let _stream = provider
            .stream_turn(
                &[ApiMessage::user_text("hi")],
                &system_bundle(),
                &manifest,
                LlmRequestOptions::default(),
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let body_json: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
        // Must be the string "auto", NOT an object {"type":"auto"}.
        assert_eq!(
            body_json["tool_choice"],
            json!("auto"),
            "tool_choice must be the canonical OpenAI string form"
        );
        assert!(
            !body_json["tool_choice"].is_object(),
            "tool_choice must not be an object (LM Studio rejects)"
        );
    }

    #[tokio::test]
    async fn stream_turn_omits_tool_choice_when_no_tools() {
        // No tools → tool_choice must be absent, not "none".
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::ollama(server.uri(), None, "m".to_string());
        let _stream = provider
            .stream_turn(
                &[ApiMessage::user_text("hi")],
                &system_bundle(),
                &empty_manifest(),
                LlmRequestOptions::default(),
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let body_json: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
        assert!(
            body_json.get("tool_choice").is_none(),
            "tool_choice must be omitted when no tools are present"
        );
        assert!(
            body_json.get("tools").is_none(),
            "tools array must also be omitted"
        );
    }

    #[tokio::test]
    async fn stream_turn_omits_reasoning_effort_for_non_reasoning_model() {
        // Capture the request body LM Studio receives and assert the
        // reasoning_effort field is absent for a standard model.
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(wiremock::matchers::body_partial_json(json!({
                "stream": true,
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::lm_studio(
            server.uri(),
            None,
            "unsloth/Qwen3.6-35B-A3B-UD-MLX-4bit".to_string(),
        );
        let _stream = provider
            .stream_turn(
                &[ApiMessage::user_text("hi")],
                &system_bundle(),
                &empty_manifest(),
                LlmRequestOptions::default(),
            )
            .await
            .unwrap();
        // Inspect the captured request via wiremock's received_requests.
        let requests = server.received_requests().await.unwrap();
        let req = requests.first().expect("expected one request");
        let body_str = std::str::from_utf8(&req.body).unwrap();
        let body_json: JsonValue = serde_json::from_str(body_str).unwrap();
        assert!(
            body_json.get("reasoning_effort").is_none(),
            "reasoning_effort must be omitted for non-reasoning models, got: {}",
            body_str
        );
    }

    #[tokio::test]
    async fn stream_turn_sends_reasoning_effort_for_gpt_oss() {
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider =
            OpenAICompatProvider::ollama(server.uri(), None, "gpt-oss:20b".to_string());
        let _stream = provider
            .stream_turn(
                &[ApiMessage::user_text("hi")],
                &system_bundle(),
                &empty_manifest(),
                LlmRequestOptions::default(),
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let req = requests.first().expect("expected one request");
        let body_json: JsonValue = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(
            body_json.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("high")
        );
    }

    #[tokio::test]
    async fn a_level_outside_the_models_ladder_is_sent_as_typed() {
        // `high` is not on Qwen3.8's ladder (low|medium|xhigh), and `max`
        // is not on gpt-oss's. The ladder feeds the hint `/effort` prints;
        // a clamp to it would send another level than the operator typed.
        for (model, level) in [("qwen/qwen3.8-27b", "high"), ("openai/gpt-oss-20b", "max")] {
            assert!(
                !known_effort_ladder(model).unwrap().contains(&level),
                "{model}: {level} has to be off the ladder for this test to tell"
            );
            let server = MockServer::start().await;
            let body = sse_body(&[
                r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            ]);
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(body)
                        .insert_header("content-type", "text/event-stream"),
                )
                .mount(&server)
                .await;
            let provider = OpenAICompatProvider::lm_studio(server.uri(), None, model.to_string())
                .with_reasoning_effort(Some(level.to_string()));
            let _stream = provider
                .stream_turn(
                    &[ApiMessage::user_text("hi")],
                    &system_bundle(),
                    &empty_manifest(),
                    LlmRequestOptions::default(),
                )
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            let body_json: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(
                body_json.get("reasoning_effort").and_then(|v| v.as_str()),
                Some(level),
                "{model}"
            );
        }
    }

    #[tokio::test]
    async fn stream_turn_sends_operator_effort_override_verbatim() {
        // Qwen3.8 on LM Studio: the auto-map sends `xhigh`, and an
        // operator `/effort medium` replaces it exactly as given —
        // Qwen3.8's own ladder is low|medium|xhigh, so no clamping may
        // happen here.
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider =
            OpenAICompatProvider::lm_studio(server.uri(), None, "qwen/qwen3.8-27b".to_string())
                .with_reasoning_effort(Some("medium".to_string()));
        let _stream = provider
            .stream_turn(
                &[ApiMessage::user_text("hi")],
                &system_bundle(),
                &empty_manifest(),
                LlmRequestOptions::default(),
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let body_json: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            body_json.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("medium")
        );
    }

    #[tokio::test]
    async fn stream_turn_sends_the_automatic_level_when_unset() {
        // No `/effort` set: the auto-map's level reaches the wire, on
        // both presets and for a `:cloud` tag.
        for (preset, model, level) in [
            (OpenAiCompatPreset::Ollama, "qwen3.8:27b-mxfp8", "xhigh"),
            (OpenAiCompatPreset::Ollama, "glm-5.4:cloud", "max"),
            (OpenAiCompatPreset::LmStudio, "qwen/qwen3.8-27b", "xhigh"),
        ] {
            let server = MockServer::start().await;
            let body = sse_body(&[
                r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            ]);
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(body)
                        .insert_header("content-type", "text/event-stream"),
                )
                .mount(&server)
                .await;
            let provider = OpenAICompatProvider::new(preset, server.uri(), None, model.to_string());
            let _stream = provider
                .stream_turn(
                    &[ApiMessage::user_text("hi")],
                    &system_bundle(),
                    &empty_manifest(),
                    LlmRequestOptions::default(),
                )
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            let body_json: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(
                body_json.get("reasoning_effort").and_then(|v| v.as_str()),
                Some(level),
                "{model}"
            );
        }
    }

    #[tokio::test]
    async fn stream_turn_operator_override_beats_the_auto_map() {
        // gpt-oss auto-maps to "high"; an explicit "low" wins. And an
        // empty/None override keeps the auto-map (covered by the two
        // no-override tests above staying byte-identical).
        let server = MockServer::start().await;
        let body = sse_body(&[
            r#"{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(body)
                    .insert_header("content-type", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let provider = OpenAICompatProvider::ollama(server.uri(), None, "gpt-oss:20b".to_string())
            .with_reasoning_effort(Some("low".to_string()));
        let _stream = provider
            .stream_turn(
                &[ApiMessage::user_text("hi")],
                &system_bundle(),
                &empty_manifest(),
                LlmRequestOptions::default(),
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let body_json: JsonValue = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            body_json.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("low")
        );
        // Blank override → treated as unset.
        let p = OpenAICompatProvider::ollama(server.uri(), None, "gpt-oss:20b".to_string())
            .with_reasoning_effort(Some("   ".to_string()));
        assert!(p.reasoning_effort_override.is_none());
    }

    /// The kind of the failure decides the one retry, never its text. The
    /// rule this replaces looked for `connection refused` and `timeout` in
    /// reqwest's own line, which carries neither: no network error was
    /// tried again, though the comment said a refused connection was.
    #[test]
    fn should_retry_follows_the_kind_of_the_failure() {
        let http = |status| Err(ProviderError::Http { status, body: String::new() });
        assert!(should_retry(&http(503)), "a 5xx is tried once more");
        assert!(!should_retry(&http(401)), "a 4xx is the server's answer");
        assert!(
            should_retry(&Err(ProviderError::Connect("could not connect".to_string()))),
            "a server that could not be reached is tried once more"
        );
        assert!(
            !should_retry(&Err(ProviderError::Network("timeout: connection refused".to_string()))),
            "a request that got through and was lost is not sent again, whatever its text says"
        );
        assert!(!should_retry(&Err(ProviderError::Decode("json".to_string()))));
    }

    /// A server that takes the request and holds it: how many connections
    /// it took, and a signal when a request's head has been read.
    struct Holding {
        base: String,
        connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        asked: std::sync::Arc<tokio::sync::Notify>,
    }

    /// `answer` is written once the request's head has been read; the
    /// connection is then held open with nothing more sent.
    async fn holding(answer: &'static str) -> Holding {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let base = format!("http://{}", listener.local_addr().expect("its address"));
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked = std::sync::Arc::new(tokio::sync::Notify::new());
        let (count, said) = (connections.clone(), asked.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                count.fetch_add(1, Ordering::SeqCst);
                let said = said.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket.write_all(answer.as_bytes()).await;
                    let _ = socket.flush().await;
                    said.notify_one();
                    // Held open, silent, until the client goes.
                    while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                });
            }
        });
        Holding { base, connections, asked }
    }

    /// The model server has the request and sends nothing. The call ends
    /// when the model wait runs out, on the brain's own clock, with a
    /// sentence that says so; it is not sent again. The clock is paused
    /// once the request has arrived: from there the wait's end is the next
    /// timer, and two hours pass at once.
    #[tokio::test]
    async fn a_server_that_never_answers_fails_the_call_when_the_wait_runs_out() {
        use std::sync::atomic::Ordering;

        let server = holding("").await;
        let provider = OpenAICompatProvider::ollama(server.base.clone(), None, "m".to_string());
        assert_eq!(provider.model_wait, Duration::from_secs(120 * 60), "the default: two hours");

        let (system, tools) = (system_bundle(), empty_manifest());
        let messages = [ApiMessage::user_text("hi")];
        let call = provider.stream_turn(&messages, &system, &tools, LlmRequestOptions::default());
        let clock = async {
            server.asked.notified().await;
            tokio::time::pause();
            tokio::time::Instant::now()
        };
        // A day on the paused clock: a call that waits without a bound is
        // at this deadline at once, where it would never return.
        let (answer, paused_at) =
            tokio::time::timeout(Duration::from_secs(24 * 3600), async { tokio::join!(call, clock) })
                .await
                .expect("the call ends when the model wait runs out");

        let Err(err) = answer else { panic!("the call came back with an answer") };
        let ProviderError::Silent(text) = &err else { panic!("a silent server: {err:?}") };
        assert_eq!(
            text,
            "the model server sent nothing for 120 minutes before its answer began; the request was dropped. /model-wait sets how long embraOS waits"
        );
        assert!(paused_at.elapsed() >= Duration::from_secs(119 * 60), "not before the wait's end");
        assert_eq!(server.connections.load(Ordering::SeqCst), 1, "a wait that ran out is not tried again");
        assert!(!should_retry(&Err(err)));
    }

    /// A server that answers with an error status and never finishes the
    /// error's body: reading that body is a wait for the server too, and
    /// the client has no read bound of its own.
    #[tokio::test]
    async fn an_error_answer_whose_body_never_comes_is_bounded_by_the_same_wait() {
        let server = holding("HTTP/1.1 400 Bad Request\r\ncontent-type: text/plain\r\ncontent-length: 100\r\n\r\nno such").await;
        let provider = OpenAICompatProvider::lm_studio(server.base.clone(), None, "m".to_string())
            .with_model_wait(Duration::from_secs(5 * 60));

        let url = format!("{}/v1/chat/completions", server.base);
        let request = any_request();
        let call = provider.post_once(&url, &request);
        let clock = async {
            server.asked.notified().await;
            tokio::time::pause();
        };
        let (answer, ()) = tokio::time::timeout(Duration::from_secs(24 * 3600), async { tokio::join!(call, clock) })
            .await
            .expect("the call ends when the model wait runs out");

        let err = answer.expect_err("the wait ran out");
        assert!(
            matches!(&err, ProviderError::Silent(text) if text.starts_with("the model server sent nothing for 5 minutes")),
            "{err:?}"
        );
    }

    #[test]
    fn the_silence_is_said_in_minutes_and_where_it_fell() {
        assert_eq!(
            silent_sentence(Duration::from_secs(60), false),
            "the model server sent nothing for 1 minute before its answer began; the request was dropped. /model-wait sets how long embraOS waits"
        );
        assert_eq!(
            silent_sentence(Duration::from_secs(240 * 60), true),
            "the model server sent nothing for 240 minutes in the middle of its answer; the connection was closed. /model-wait sets how long embraOS waits"
        );
        // A wait that is not whole minutes exists in tests alone.
        assert!(silent_sentence(Duration::from_secs(90), false).contains("for 90 seconds"));
    }

    fn any_request() -> OpenAIChatRequest {
        OpenAIChatRequest {
            model: "m".to_string(),
            messages: Vec::new(),
            stream: true,
            tools: None,
            tool_choice: None,
            reasoning_effort: None,
            max_tokens: None,
            chat_template_kwargs: None,
            return_progress: None,
            sampling: None,
            stream_options: None,
        }
    }

    /// A port nothing listens on.
    async fn closed_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        listener.local_addr().expect("its address").port()
    }

    /// The server is not there. The operator read "error sending request
    /// for url (…)": nothing of what happened, and the whole URL, of which
    /// a stored endpoint keeps whatever was typed after the host. The
    /// failure is a `Connect`, named by the server's host and the cause.
    #[tokio::test]
    async fn a_refused_connection_is_a_connect_error_that_names_the_host_and_the_cause() {
        let port = closed_port().await;
        let base = format!("http://127.0.0.1:{port}/proxy?token=SECRET");
        let provider = OpenAICompatProvider::ollama(base.clone(), None, "m".to_string());
        let url = format!("{base}/v1/chat/completions");

        let err = provider.post_once(&url, &any_request()).await.expect_err("nothing listens there");

        let ProviderError::Connect(text) = &err else { panic!("a connect error: {err:?}") };
        assert!(text.starts_with(&format!("could not connect to the model server at 127.0.0.1:{port}: ")), "{text}");
        assert!(text.to_lowercase().contains("refused"), "the cause is said: {text}");
        for part in ["SECRET", "token=", "/proxy", "/v1/chat"] {
            assert!(!text.contains(part), "{text} carries {part}");
        }
        assert_eq!(err.to_string(), *text, "said as it is, with no label in front");
        assert!(should_retry(&Err(err)));
    }

    /// The server took the connection and closed it without an answer: the
    /// request got through, so it is not sent again.
    #[tokio::test]
    async fn a_connection_closed_without_an_answer_is_said_and_not_tried_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let port = listener.local_addr().expect("its address").port();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.expect("the request's connection");
            // Read the request's head, then go without a word.
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
        });
        let base = format!("http://127.0.0.1:{port}");
        let provider = OpenAICompatProvider::lm_studio(base.clone(), None, "m".to_string());

        let err = provider
            .post_once(&format!("{base}/v1/chat/completions"), &any_request())
            .await
            .expect_err("the server said nothing");
        server.await.expect("the server task");

        let ProviderError::Network(text) = &err else { panic!("a lost request: {err:?}") };
        assert!(text.starts_with(&format!("the model server at 127.0.0.1:{port} gave no answer: ")), "{text}");
        assert!(!text.contains("/v1/chat"), "{text}");
        assert!(!should_retry(&Err(err)));
    }

    /// The connection goes in the middle of the answer. The operator read
    /// "error decoding response body"; the cause was behind it.
    #[tokio::test]
    async fn a_connection_lost_in_the_middle_of_the_answer_is_said_with_its_cause() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let port = listener.local_addr().expect("its address").port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.expect("the request's connection");
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            // The head and one chunk of a chunked body, then the connection
            // goes with the body unfinished.
            let frame = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Half\"},\"finish_reason\":null}]}\n\n";
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            let _ = socket.write_all(format!("{head}{:x}\r\n{frame}\r\n", frame.len()).as_bytes()).await;
            let _ = socket.flush().await;
        });
        let provider = OpenAICompatProvider::lm_studio(format!("http://127.0.0.1:{port}"), None, "m".to_string());

        let stream = provider
            .stream_turn(&[ApiMessage::user_text("hi")], &system_bundle(), &empty_manifest(), LlmRequestOptions::default())
            .await
            .expect("the answer began");
        let events = collect_events(stream).await;
        server.await.expect("the server task");

        let said: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                ProviderStreamEvent::Error(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said.len(), 1, "{events:?}");
        assert!(
            said[0].starts_with("the connection to the model server was lost in the middle of its answer: "),
            "{}",
            said[0]
        );
        assert!(!said[0].contains("error decoding response body"), "{}", said[0]);
        assert!(
            !events.iter().any(|e| matches!(e, ProviderStreamEvent::Complete(_))),
            "a lost answer is not a finished one: {events:?}"
        );
    }

    // EarlyStopReason is referenced via the imports for clarity.
    #[allow(dead_code)]
    fn _early_stop_compile_check(r: EarlyStopReason) -> EarlyStopReason {
        r
    }
}
