//! Provider endpoint health — the periodic reachability + model-presence
//! probe of the ACTIVE LLM provider (Sprint 6 close-out: S5-D4 endpoint
//! health, S5-D7 model validation after config load).
//!
//! The proactive health loop runs one probe per tick (5 min; the first
//! ~30 s after boot doubles as the config-load model check) and again on
//! demand after `/provider` switches and setup flows ([`request_probe`]).
//! The latest result is process-wide ([`latest`]) — read by `/status`,
//! the `system_status` tool and the `GetSystemStatus` RPC — the same
//! idea as the embedding provider's `OnceCell`, but mutable. The loop
//! decides what to tell the operator through the pure
//! [`transition_events`]: notifications fire on state CHANGES only, and
//! never for an unconfigured provider (pre-wizard boot).
//!
//! Model and key resolution is the caller's job ([`ProbeTarget`] is
//! built by `grpc_service::provider_probe_target` with the turn path's
//! own resolvers), so the probe checks exactly what a turn would use.
//!
//! On Ollama the probe also reads the context window the model is loaded
//! with (`/api/ps`, [`ContextWindow`]): on a GGUF build Ollama drops a
//! session's oldest messages to fit it and reports no error, so a window below
//! [`CONTEXT_FLOOR_TOKENS`] is announced once, and its fix once. The
//! window of an MLX build, and of a cloud model, is the model's own
//! maximum, which `/api/show` names.
//!
//! On a native model's server (experimental) the list is read the same
//! way. While the server reads the model's file it answers 503: the
//! provider is reachable, the result says that the model is loading, and
//! nothing is announced. The window the model was loaded with is read from
//! `/props`; the server refuses a longer request and never trims one, so
//! the figure is shown and never announced.

use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::anthropic::{API_VERSION as ANTHROPIC_API_VERSION, MODELS_PATH as ANTHROPIC_MODELS_PATH};
use super::gateway::host_label;
use super::gemini::V1BETA as GEMINI_V1BETA;
use super::openai_compat::{OpenAICompatProvider, OpenAiCompatPreset, native};
use super::{ProviderError, ProviderKind, Wire};
use crate::proactive::{Notification, Priority};

/// Bound on one probe request (mirrors the providers' key-validation
/// clients and `probe_models`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The smallest context window, in tokens, the docs ask for on a server
/// that trims (`docs/LOCAL-MODELS/RECOMMENDED-LOCAL-MODELS.md`; Ollama's own figure
/// for agents). A GGUF model Ollama loads with less is announced.
pub const CONTEXT_FLOOR_TOKENS: u64 = 64_000;

/// What to probe — resolved by the caller from `SystemConfig` exactly the
/// way a turn resolves it (env model overrides, per-provider key with the
/// boot-key fallback, the preset's bearer).
#[derive(Debug, Clone)]
pub struct ProbeTarget {
    pub kind: ProviderKind,
    /// Resolved model id.
    pub model: String,
    /// Anthropic/Gemini API key, or the OpenAI-compat bearer (may be empty).
    pub key: String,
    /// The base every request of the provider is built on, as the turn
    /// path resolves it (`provider::gateway::base_for`): the provider's own
    /// host or the preset's stored endpoint direct, the provider gateway's
    /// prefixed base while it is on.
    pub endpoint: String,
}

/// One probe result. Serializes into the `provider` block of
/// `system_status` / `/status`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProviderProbe {
    pub kind: String,
    pub model: String,
    /// The host reached for the cloud providers (the gateway's while the
    /// provider gateway is on), the base URL for the local presets.
    pub endpoint: String,
    /// False when no request was made (no provider configured yet).
    pub configured: bool,
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_present: Option<bool>,
    /// `valid` | `invalid` | `forbidden` once the endpoint answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    pub checked_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The model's context window. On Ollama it is read from `/api/ps`
    /// (an MLX build's from `/api/show` as well) while the model is loaded
    /// and kept while it is not ([`carry_context_window`]), and a cloud
    /// model's from `/api/show` alone; on a native model's server, from
    /// `/props` at every probe that finds the model; on LM Studio, from its
    /// own list of models while the model is loaded; on Anthropic and
    /// Gemini, from the model's entry in the provider's models API. Absent
    /// until first seen, and on OpenAI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<ContextWindow>,
    /// A native model's server is reading the model's file: it is
    /// reachable, and a request waits until it has. Absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub loading: bool,
}

/// What the model server says about the model's context window.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ContextWindow {
    /// Ollama drops the oldest messages of a request longer than `tokens`
    /// without an error, and 0.40.25 refuses one that does not fit even
    /// then, where an earlier Ollama cut it.
    Window {
        tokens: u64,
        below_floor: bool,
        seen_at: DateTime<Utc>,
    },
    /// An MLX build: the window is the model's own maximum, and Ollama
    /// never trims a chat request to fit it. `tokens` is that maximum as
    /// `/api/show` names it (`model_info`, `<architecture>.context_length`);
    /// absent where the server did not say it. `ShowAnswer` says where the
    /// figure comes from and how it stands to the length Ollama's MLX
    /// runner refuses a prompt at. A cloud model's window is its own
    /// maximum too ([`read_cloud_window`]), and always comes with it.
    ModelMaximum {
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
        seen_at: DateTime<Utc>,
    },
    /// The server does not report it: no `/api/ps`, or an Ollama that
    /// predates the field.
    Unavailable { reason: String },
    /// A native model's server (experimental), and LM Studio: the window
    /// the model was loaded with. A longer request is refused with its
    /// size, never trimmed, so the figure is never compared with a floor.
    Loaded { tokens: u64, seen_at: DateTime<Utc> },
    /// A hosted model's own window, as its provider's models API says it:
    /// Anthropic's `max_input_tokens`, Gemini's `inputTokenLimit`. A longer
    /// request is the provider's to refuse.
    ModelsOwn { tokens: u64, seen_at: DateTime<Utc> },
}

impl ContextWindow {
    /// A window below [`CONTEXT_FLOOR_TOKENS`] that Ollama trims to.
    fn is_short(&self) -> bool {
        matches!(self, ContextWindow::Window { below_floor: true, .. })
    }

    /// The window in tokens, where the server or the provider's API gave a
    /// figure: what a session's last request is measured against
    /// (`provider::context`), for an MLX build after a window its server
    /// stated. An MLX build's and a cloud model's is the model's maximum,
    /// which `/api/ps` does not say and `/api/show` does, and an unreported
    /// one has none.
    pub fn tokens(&self) -> Option<u64> {
        match self {
            ContextWindow::Window { tokens, .. } | ContextWindow::Loaded { tokens, .. } | ContextWindow::ModelsOwn { tokens, .. } => Some(*tokens),
            ContextWindow::ModelMaximum { tokens, .. } => *tokens,
            ContextWindow::Unavailable { .. } => None,
        }
    }

    /// Whether the figure is the model's own maximum as its metadata says
    /// it, and not what a server reported of a model it loaded. A window
    /// the server itself stated when it refused a request stands before
    /// such a figure (`provider::context`), and a probe that reads one
    /// does not retire it ([`record`]).
    pub fn is_the_models_own_by_its_metadata(&self) -> bool {
        matches!(self, ContextWindow::ModelMaximum { .. })
    }

    /// Whether the figure stands while the model is not loaded: a hosted
    /// model's, and what Ollama says of one. The window LM Studio or a
    /// native model's server loaded the model with does not: the next load
    /// may have another. What a probe carries over
    /// ([`carry_context_window`]) and what a session's record keeps
    /// (`provider::context::LastRequest`).
    pub fn stands_while_unloaded(&self) -> bool {
        match self {
            ContextWindow::Loaded { .. } => false,
            ContextWindow::Window { .. } | ContextWindow::ModelMaximum { .. } | ContextWindow::ModelsOwn { .. } | ContextWindow::Unavailable { .. } => true,
        }
    }

    fn summary(&self) -> String {
        match self {
            ContextWindow::Window {
                tokens,
                below_floor: true,
                ..
            } => format!(
                "context window {tokens} tokens, under {CONTEXT_FLOOR_TOKENS}: Ollama trims without an error, or refuses"
            ),
            ContextWindow::Window { tokens, .. } | ContextWindow::Loaded { tokens, .. } | ContextWindow::ModelsOwn { tokens, .. } => {
                format!("context window {tokens} tokens")
            }
            ContextWindow::ModelMaximum { tokens: Some(tokens), .. } => format!("context window {tokens} tokens, the model's maximum"),
            ContextWindow::ModelMaximum { tokens: None, .. } => "context window: the model's maximum".to_string(),
            ContextWindow::Unavailable { reason } => format!("context window not reported ({reason})"),
        }
    }
}

impl ProviderProbe {
    pub(crate) fn unconfigured() -> Self {
        Self {
            kind: String::new(),
            model: String::new(),
            endpoint: String::new(),
            configured: false,
            reachable: false,
            model_present: None,
            key_state: None,
            latency_ms: None,
            checked_at: Utc::now(),
            error: Some("not configured".into()),
            context_window: None,
            loading: false,
        }
    }

    fn base(target: &ProbeTarget, endpoint: String) -> Self {
        Self {
            kind: target.kind.as_str().to_string(),
            model: target.model.clone(),
            endpoint,
            configured: true,
            reachable: false,
            model_present: None,
            key_state: None,
            latency_ms: None,
            checked_at: Utc::now(),
            error: None,
            context_window: None,
            loading: false,
        }
    }

    /// `up` / `down` / `unknown` — the value the RPC `services` map and
    /// the web console's pill carry.
    pub fn state(&self) -> &'static str {
        if !self.configured {
            "unknown"
        } else if self.reachable {
            "up"
        } else {
            "down"
        }
    }

    /// Seconds since the probe ran.
    pub fn age_secs(&self) -> u64 {
        (Utc::now() - self.checked_at).num_seconds().max(0) as u64
    }

    /// True when nothing about the result needs the operator's attention.
    pub fn healthy(&self) -> bool {
        self.configured
            && self.reachable
            && self.model_present != Some(false)
            && self.key_state.as_deref().unwrap_or("valid") == "valid"
    }

    /// One-line summary for the RPC detail entry / pill tooltip.
    pub fn summary_line(&self) -> String {
        if !self.configured {
            return "no LLM provider configured yet".to_string();
        }
        let mut parts = vec![self.kind.clone(), self.model.clone(), self.endpoint.clone()];
        parts.push(
            match (self.reachable, self.model_present) {
                (false, _) => "unreachable",
                (true, _) if self.loading => "the model is loading",
                (true, Some(true)) => "model present",
                (true, Some(false)) => "model NOT found",
                (true, None) => "reachable",
            }
            .to_string(),
        );
        if let Some(w) = &self.context_window {
            parts.push(w.summary());
        }
        if let Some(k) = self.key_state.as_deref().filter(|k| *k != "valid") {
            parts.push(format!("key {k}"));
        }
        if let Some(ms) = self.latency_ms {
            parts.push(format!("{ms} ms"));
        }
        parts.push(format!("checked {} s ago", self.age_secs()));
        if let Some(e) = &self.error {
            parts.push(e.clone());
        }
        parts.join(" · ")
    }
}

static LATEST: RwLock<Option<ProviderProbe>> = RwLock::new(None);
static PROBE_REQUESTED: OnceLock<Notify> = OnceLock::new();

fn probe_notify() -> &'static Notify {
    PROBE_REQUESTED.get_or_init(Notify::new)
}

/// The most recent probe, if the loop has run one.
pub fn latest() -> Option<ProviderProbe> {
    LATEST.read().ok().and_then(|g| g.clone())
}

/// Whether a call of `model` that just completed, whose request was
/// `tokens`, is a reason to probe now and not at the next round, five
/// minutes away at most: the last probe is of that model, and it read no
/// window for it (Ollama lists a model once it is loaded and LM Studio
/// names the window a model is loaded with, so before a model's first call
/// neither has one), or it read one the request was larger than (the model
/// was loaded again with another since). Once (`asked`) for each state a
/// probe left the window in: [`record`] takes the latch off when a probe
/// reads another.
fn wants_a_probe(latest: Option<&ProviderProbe>, model: &str, tokens: Option<u64>, asked: bool) -> bool {
    let Some(probe) = latest.filter(|probe| probe.configured && probe.model == model) else { return false };
    let outgrown = match (probe.context_window.as_ref().map(ContextWindow::tokens), tokens) {
        (None, _) => true,
        (Some(Some(window)), Some(tokens)) => tokens > window,
        (Some(_), _) => false,
    };
    outgrown && !asked
}

/// Set once a completed call asked for a probe; off again when a probe
/// reads the window in another state than the one before.
static WINDOW_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A call of `model` on a local server completed, its request `tokens`
/// where the server said so: probe now where that is a reason to
/// ([`wants_a_probe`]).
pub fn window_wanted(model: &str, tokens: Option<u64>) {
    use std::sync::atomic::Ordering;
    if wants_a_probe(latest().as_ref(), model, tokens, WINDOW_ASKED.load(Ordering::Relaxed)) {
        WINDOW_ASKED.store(true, Ordering::Relaxed);
        request_probe();
    }
}

/// The model a probe is of and the window it read for it, in tokens.
fn window_state(probe: &ProviderProbe) -> (&str, Option<u64>) {
    (probe.model.as_str(), probe.context_window.as_ref().and_then(ContextWindow::tokens))
}

/// Publish a probe result for `latest()` readers. A window it read for its
/// model is the word on that model's window from here on
/// (`context::window_read`), but for a maximum its metadata names
/// ([`retires_a_stated_window`]), and a window in another state than the
/// probe before left it lets the next completed call ask for a probe again.
pub fn record(probe: ProviderProbe) {
    if probe.context_window.as_ref().is_some_and(retires_a_stated_window) {
        crate::provider::context::window_read(&probe.model);
    }
    if let Ok(mut g) = LATEST.write() {
        if g.as_ref().map(window_state) != Some(window_state(&probe)) {
            WINDOW_ASKED.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        *g = Some(probe);
    }
}

/// Whether a window a probe read is the word on its model's window from
/// here on, before one the server stated when it refused a request: a
/// figure a server reported of a model it loaded, or a provider's API of
/// its model. Not the maximum of an MLX build or a cloud model, which is
/// read from the model's metadata: there the server's own refusal stands
/// before it.
fn retires_a_stated_window(window: &ContextWindow) -> bool {
    window.tokens().is_some() && !window.is_the_models_own_by_its_metadata()
}

/// Ask the health loop to re-probe now (provider switch, setup completed).
/// A request that arrives mid-probe is kept as a permit, so the loop runs
/// once more right after.
pub fn request_probe() {
    probe_notify().notify_one();
}

/// Resolves when a re-probe was requested — the loop `select!`s this
/// against its interval sleep.
pub async fn probe_requested() {
    probe_notify().notified().await;
}

/// Run one probe. `None` = nothing configured yet (recorded as such,
/// never notified).
pub async fn probe(target: Option<&ProbeTarget>) -> ProviderProbe {
    probe_on(target, &crate::native_model::Env::in_force()).await
}

/// The same, on a machine whose records and socket of the native models'
/// server are `native`'s.
pub(crate) async fn probe_on(target: Option<&ProbeTarget>, native: &crate::native_model::Env) -> ProviderProbe {
    let Some(t) = target else {
        return ProviderProbe::unconfigured();
    };
    match t.kind.wire() {
        Wire::Anthropic => {
            let url = format!("{}{ANTHROPIC_MODELS_PATH}/{}", t.endpoint, t.model);
            probe_model_url(t, &url, &host_label(&t.endpoint)).await
        }
        Wire::Gemini => {
            let url = format!("{}{GEMINI_V1BETA}/models/{}", t.endpoint, t.model);
            probe_model_url(t, &url, &host_label(&t.endpoint)).await
        }
        Wire::OpenAi => {
            let url = format!("{}{}/models/{}", t.endpoint, crate::provider::openai::V1, t.model);
            probe_model_url(t, &url, &host_label(&t.endpoint)).await
        }
        Wire::OpenAiCompat(preset) => probe_openai_compat(t, preset, native).await,
    }
}

/// Per-model GET against a cloud provider's models endpoint. `url` is a
/// parameter (not derived) so tests can point it at a mock server.
async fn probe_model_url(t: &ProbeTarget, url: &str, endpoint_label: &str) -> ProviderProbe {
    let mut out = ProviderProbe::base(t, endpoint_label.to_string());
    let client = match crate::net::builder().timeout(PROBE_TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(format!("http client: {e}"));
            return out;
        }
    };
    let mut req = client.get(url);
    req = match t.kind {
        ProviderKind::Anthropic => req
            .header("x-api-key", &t.key)
            .header("anthropic-version", ANTHROPIC_API_VERSION),
        ProviderKind::Gemini => req.header("x-goog-api-key", &t.key),
        ProviderKind::OpenAi => req.bearer_auth(&t.key),
        ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => req,
    };
    let started = Instant::now();
    match req.send().await {
        Ok(resp) => {
            out.reachable = true;
            out.latency_ms = Some(started.elapsed().as_millis() as u64);
            let status = resp.status();
            classify_model_status(&mut out, status.as_u16());
            // The model's entry says its window on two of the three
            // providers; an entry that could not be read says nothing.
            if status.is_success()
                && let Ok(body) = crate::net::read_capped(resp, crate::net::WHOLE_ANSWER_MAX).await
            {
                out.context_window = models_own_window(t.kind, &body, Utc::now());
            }
        }
        Err(e) => out.error = Some(network_error_text(e)),
    }
    out
}

/// A hosted model's window out of its entry in the provider's models API:
/// Anthropic's `max_input_tokens` ("Maximum input context window size in
/// tokens for this model", `GET /v1/models/{model_id}`) and Gemini's
/// `inputTokenLimit` ("Maximum number of input tokens allowed for this
/// model", `GET /v1beta/models/{model}`), both read in the providers' own
/// references on 2026-12-25. OpenAI's model object has no such field (`id`,
/// `created`, `object`, `owned_by`, `shutdown_date`), and a local preset's
/// window is its server's to say.
fn models_own_window(kind: ProviderKind, body: &[u8], seen_at: DateTime<Utc>) -> Option<ContextWindow> {
    let field = match kind {
        ProviderKind::Anthropic => "max_input_tokens",
        ProviderKind::Gemini => "inputTokenLimit",
        ProviderKind::OpenAi | ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => return None,
    };
    let tokens = serde_json::from_slice::<serde_json::Value>(body).ok()?.get(field)?.as_u64().filter(|tokens| *tokens > 0)?;
    Some(ContextWindow::ModelsOwn { tokens, seen_at })
}

/// HTTP status of a per-model GET → model presence + key state. A 404
/// means the key was accepted and the model id is wrong — exactly the
/// stale-model case S5-D7 is about.
fn classify_model_status(out: &mut ProviderProbe, status: u16) {
    match status {
        200..=299 => {
            out.model_present = Some(true);
            out.key_state = Some("valid".into());
        }
        404 => {
            out.model_present = Some(false);
            out.key_state = Some("valid".into());
            out.error = Some(format!("model '{}' not found (404)", out.model));
        }
        401 => {
            out.key_state = Some("invalid".into());
            out.error = Some("API key rejected (401)".into());
        }
        403 => {
            out.key_state = Some("forbidden".into());
            out.error = Some("API key not authorized (403)".into());
        }
        s => out.error = Some(format!("HTTP {s}")),
    }
}

fn network_error_text(e: reqwest::Error) -> String {
    let e = e.without_url();
    if e.is_timeout() {
        "timeout".to_string()
    } else if e.is_connect() {
        crate::net::connect_fault(&e)
    } else {
        crate::net::error_chain(&e)
    }
}

/// Ollama, LM Studio and a native model's server: `GET {base}/v1/models`
/// through the wizard's own `probe_models`, then an exact-id membership
/// check (the wizard stores the id the server listed, and embrad starts the
/// native model's server under the catalogue's id, so exact is right).
///
/// `native` is where a native model's server listens and where its two
/// records are read, for a server that does not answer: they say whether one
/// is coming, and why not when none is.
async fn probe_openai_compat(t: &ProbeTarget, preset: OpenAiCompatPreset, native: &crate::native_model::Env) -> ProviderProbe {
    let mut out = ProviderProbe::base(t, crate::provider::gateway::without_credentials(&t.endpoint));
    let started = Instant::now();
    match OpenAICompatProvider::probe_models_on(preset, &t.endpoint, Some(&t.key), native).await {
        Ok(models) => {
            out.reachable = true;
            out.latency_ms = Some(started.elapsed().as_millis() as u64);
            out.key_state = Some("valid".into());
            let present = models.iter().any(|m| m == &t.model);
            // A native model's server that lists another model is the one
            // before it: the operator asked for this one (`/native use`),
            // and embrad starts it at its next look. The two records say
            // that it is coming, as for a server that does not answer yet,
            // and nothing is announced.
            let coming = !present
                && match preset {
                    OpenAiCompatPreset::Native => {
                        matches!(crate::native_model::no_answer(native, &t.model), crate::native_model::NoAnswer::Starting)
                    }
                    OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => false,
                };
            if coming {
                out.loading = true;
                return out;
            }
            out.model_present = Some(present);
            if !present {
                out.error = Some(format!(
                    "model '{}' is not in the server's list ({} models)",
                    t.model,
                    models.len()
                ));
            } else {
                out.context_window = match preset {
                    OpenAiCompatPreset::Ollama if is_cloud_model(&t.model) => read_cloud_window(t).await,
                    OpenAiCompatPreset::Ollama => read_context_window(t).await,
                    OpenAiCompatPreset::LmStudio => read_lm_studio_window(t).await,
                    OpenAiCompatPreset::Native => read_native_window(t, native).await,
                };
            }
        }
        Err(ProviderError::Http { status, body }) => {
            out.reachable = true;
            out.latency_ms = Some(started.elapsed().as_millis() as u64);
            // A bearer is a server preset's: a native model's server has
            // none to reject.
            let takes_a_bearer = match preset {
                OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => true,
                OpenAiCompatPreset::Native => false,
            };
            match status {
                401 if takes_a_bearer => {
                    out.key_state = Some("invalid".into());
                    out.error = Some("bearer rejected (401)".into());
                }
                403 if takes_a_bearer => {
                    out.key_state = Some("forbidden".into());
                    out.error = Some("bearer not authorized (403)".into());
                }
                // The native model's server while it reads the model's file:
                // there, and not an error.
                503 if !takes_a_bearer && native::is_loading(&body) => out.loading = true,
                s => out.error = Some(format!("HTTP {s} from /v1/models")),
            }
        }
        Err(e @ ProviderError::Network(_)) => {
            use crate::native_model::NoAnswer;
            let coming = match preset {
                OpenAiCompatPreset::Native => crate::native_model::no_answer(native, &t.model),
                OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio => NoAnswer::Unknown,
            };
            match coming {
                // embrad has not followed the record yet (it looks every five
                // seconds), or its server does not listen yet: there soon,
                // and nothing to announce.
                NoAnswer::Starting => {
                    out.reachable = true;
                    out.loading = true;
                }
                NoAnswer::NotLoaded(refusal) => out.error = Some(refusal.why),
                NoAnswer::Unknown => out.error = Some(e.to_string()),
            }
        }
        Err(e) => out.error = Some(e.to_string()),
    }
    out
}

/// The window LM Studio loaded the model with: `GET {base}/api/v0/models`
/// (its REST API), the entry of the model's id, `loaded_context_length`
/// while its `state` is `loaded` (seen on LM Studio's own server on
/// 2026-12-25: `not-loaded` with `loaded_context_length: null` before the
/// first request, `loaded` with 8192 after it; `max_context_length` is the
/// model's own, which a load need not use). Built like
/// `read_context_window`: a fresh client under `PROBE_TIMEOUT`.
///
/// `None` while the model is not loaded (LM Studio loads it at the first
/// request, with the window its own settings give it), when the server
/// does not serve that list or names no such model, and when it could not
/// answer now.
async fn read_lm_studio_window(t: &ProbeTarget) -> Option<ContextWindow> {
    let url = format!("{}/api/v0/models", t.endpoint.trim_end_matches('/'));
    let client = crate::net::builder().timeout(PROBE_TIMEOUT).build().ok()?;
    let mut req = client.get(&url);
    if !t.key.is_empty() {
        req = req.bearer_auth(&t.key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    lm_studio_window_of(&crate::net::read_capped(resp, crate::net::WHOLE_ANSWER_MAX).await.ok()?, &t.model, Utc::now())
}

/// LM Studio's list of models → the window `model` is loaded with.
fn lm_studio_window_of(body: &[u8], model: &str, seen_at: DateTime<Utc>) -> Option<ContextWindow> {
    let list = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let entry = list.get("data")?.as_array()?.iter().find(|entry| entry.get("id").and_then(|id| id.as_str()) == Some(model))?;
    if entry.get("state").and_then(|state| state.as_str()) != Some("loaded") {
        return None;
    }
    let tokens = entry.get("loaded_context_length")?.as_u64().filter(|tokens| *tokens > 0)?;
    Some(ContextWindow::Loaded { tokens, seen_at })
}

/// The window a native model's server loaded the model with: `GET /props`,
/// `default_generation_settings.n_ctx` (llama.cpp's server; embrad starts it
/// with one slot, so the figure is the whole window). Built like
/// `read_context_window`: a fresh client under `PROBE_TIMEOUT`.
///
/// `None` when the server could not answer now (a network error, a 5xx:
/// it began to load another model between the two requests). `Unavailable`
/// when it answered something else: a 4xx, or a body without the figure.
async fn read_native_window(t: &ProbeTarget, native: &crate::native_model::Env) -> Option<ContextWindow> {
    let url = format!("{}/props", t.endpoint.trim_end_matches('/'));
    let client = native.reach(&url, crate::net::builder().timeout(PROBE_TIMEOUT)).build().ok()?;
    // The server's key: `/props` answers nothing without it.
    let mut request = client.get(&url);
    if !t.key.is_empty() {
        request = request.bearer_auth(&t.key);
    }
    let resp = request.send().await.ok()?;
    let status = resp.status();
    if status.is_client_error() {
        return Some(ContextWindow::Unavailable {
            reason: format!("HTTP {} from /props", status.as_u16()),
        });
    }
    if !status.is_success() {
        return None;
    }
    let body = crate::net::read_capped(resp, crate::net::WHOLE_ANSWER_MAX).await.ok()?;
    let tokens = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.pointer("/default_generation_settings/n_ctx").and_then(serde_json::Value::as_u64))
        .filter(|tokens| *tokens > 0);
    Some(match tokens {
        Some(tokens) => ContextWindow::Loaded { tokens, seen_at: Utc::now() },
        None => ContextWindow::Unavailable {
            reason: "the answer from /props names no context window".into(),
        },
    })
}

/// Ollama's cloud models (`:cloud`, `:<tag>-cloud`) run on ollama.com and
/// are never loaded locally, so `/api/ps` has nothing to say about them:
/// `/api/show` does ([`read_cloud_window`]).
fn is_cloud_model(id: &str) -> bool {
    id.rsplit_once(':')
        .is_some_and(|(_, tag)| tag == "cloud" || tag.ends_with("-cloud"))
}

/// `GET /api/ps`: the fields read, nothing more. `models` is required, so
/// a 200 that is not this answer (a proxy's page) reads as `Unavailable`,
/// never as "nothing loaded".
#[derive(Deserialize)]
struct PsAnswer {
    models: Vec<PsModel>,
}

#[derive(Deserialize)]
struct PsModel {
    #[serde(default)]
    name: String,
    #[serde(default)]
    model: String,
    /// The loaded window; absent on an Ollama that predates the field.
    context_length: Option<u64>,
    /// `mlx` | `ggml` | `llamacpp`; absent on an older Ollama.
    runner: Option<String>,
    details: Option<PsDetails>,
}

#[derive(Deserialize)]
struct PsDetails {
    /// `gguf`, or `safetensors` for an MLX build.
    format: Option<String>,
}

/// The window Ollama loaded the configured model with: the `CONTEXT`
/// column of `ollama ps`. Built like `probe_models`: a fresh client under
/// `PROBE_TIMEOUT`, the bearer only when one is set.
///
/// `None` when the model is not loaded, and when the server could not
/// answer now (a network error, a 5xx): a proxy's 502 while Ollama
/// restarts is not "not reported". `Unavailable` when the server does not
/// serve the list: a 4xx, or a body that is not one.
async fn read_context_window(t: &ProbeTarget) -> Option<ContextWindow> {
    let url = format!("{}/api/ps", t.endpoint.trim_end_matches('/'));
    let client = crate::net::builder().timeout(PROBE_TIMEOUT).build().ok()?;
    let mut req = client.get(&url);
    if !t.key.is_empty() {
        req = req.bearer_auth(&t.key);
    }
    let resp = req.send().await.ok()?;
    let status = resp.status();
    if status.is_client_error() {
        return Some(ContextWindow::Unavailable {
            reason: format!("HTTP {} from /api/ps", status.as_u16()),
        });
    }
    if !status.is_success() {
        return None;
    }
    let body = crate::net::read_capped(resp, crate::net::WHOLE_ANSWER_MAX).await.ok()?;
    let Ok(answer) = serde_json::from_slice::<PsAnswer>(&body) else {
        return Some(ContextWindow::Unavailable {
            reason: "the answer from /api/ps is not a list of models".into(),
        });
    };
    let read = answer.models.iter().find(|m| m.name == t.model || m.model == t.model).map(|m| window_of(m, Utc::now()));
    // An MLX build: its window is the model's own maximum, which
    // `/api/show` names. The figure in `/api/ps` is not it (`window_of`).
    match read {
        Some(ContextWindow::ModelMaximum { tokens: None, seen_at }) => Some(ContextWindow::ModelMaximum { tokens: read_models_maximum(t).await, seen_at }),
        other => other,
    }
}

/// `POST /api/show`: the one field read. Ollama fills `model_info` from
/// the model's own metadata: a GGUF file's or, for an MLX build, its
/// `config.json` (`max_position_embeddings`, the text model's;
/// `server/show_safetensors.go`), before which a length the model's
/// manifest records stands (`server/routes.go`). The MLX runner refuses a
/// prompt at the model's own maximum (`mlxrunner/pipeline.go`), which it
/// reads from `config.json` alone: the same field for a Qwen4 model, and
/// for a Qwen3.5 model unless a YaRN rope extends it. So the figure can
/// stand under the runner's own limit, and no refusal then corrects it,
/// since none comes below that limit. Read in Ollama's source on
/// 2026-12-26, for those two families and no other.
#[derive(Deserialize)]
struct ShowAnswer {
    #[serde(default)]
    model_info: serde_json::Map<String, serde_json::Value>,
}

/// The model's own context length in what `/api/show` says of it:
/// `<architecture>.context_length`, the architecture being
/// `general.architecture`, as Ollama writes the two together
/// (`buildModelInfo`). `None` without both, or without a figure above
/// zero. A key of another name that ends the same way is another
/// component's and is never taken.
fn models_maximum(info: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    let architecture = info.get("general.architecture")?.as_str()?;
    info.get(&format!("{architecture}.context_length"))?.as_u64().filter(|tokens| *tokens > 0)
}

/// The window of a cloud model. Ollama's documentation says that cloud
/// models are set to their maximum context length by default ("Context
/// length", docs.ollama.com), and `/api/show` names that maximum. No
/// reading where the server does not say it.
async fn read_cloud_window(t: &ProbeTarget) -> Option<ContextWindow> {
    let tokens = read_models_maximum(t).await?;
    Some(ContextWindow::ModelMaximum { tokens: Some(tokens), seen_at: Utc::now() })
}

/// The maximum of an MLX build or a cloud model, asked of `/api/show` as a
/// loaded window is asked of `/api/ps`. `None` where the server does not
/// say it: an Ollama
/// that does not serve the route, a gateway in front that does not pass
/// it, an answer without the field, or one that did not come in time
/// (`carry_context_window` then keeps the maximum read before).
async fn read_models_maximum(t: &ProbeTarget) -> Option<u64> {
    let url = format!("{}/api/show", t.endpoint.trim_end_matches('/'));
    let client = crate::net::builder().timeout(PROBE_TIMEOUT).build().ok()?;
    let mut req = client.post(&url).json(&serde_json::json!({ "model": t.model }));
    if !t.key.is_empty() {
        req = req.bearer_auth(&t.key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = crate::net::read_capped(resp, crate::net::WHOLE_ANSWER_MAX).await.ok()?;
    models_maximum(&serde_json::from_slice::<ShowAnswer>(&body).ok()?.model_info)
}

/// One `/api/ps` entry → its reading. An MLX build's figure is only the
/// number `ollama ps` shows, the smaller of the `num_ctx` in force (the
/// model's own setting or the server's) and the model's maximum
/// (`mlxrunner/client.go`), and no chat request is held to it: the window
/// is the model's maximum, and Ollama never trims a chat request to fit it.
/// `runner` decides; on an Ollama too old to send it, the weight format
/// does (`safetensors` is MLX).
fn window_of(m: &PsModel, seen_at: DateTime<Utc>) -> ContextWindow {
    let format = m.details.as_ref().and_then(|d| d.format.as_deref());
    let mlx = match m.runner.as_deref() {
        Some(runner) => runner == "mlx",
        None => format == Some("safetensors"),
    };
    if mlx {
        return ContextWindow::ModelMaximum { tokens: None, seen_at };
    }
    match m.context_length {
        Some(tokens) if tokens > 0 => ContextWindow::Window {
            tokens,
            below_floor: tokens < CONTEXT_FLOOR_TOKENS,
            seen_at,
        },
        _ => ContextWindow::Unavailable {
            reason: "this Ollama does not report the context window".into(),
        },
    }
}

/// About how many tokens the tool list takes on the OpenAI-compatible
/// wire: its JSON bytes over four. Computed once. A translation that
/// fails sends no tools (`OpenAICompatProvider::build_tool_manifest`), so
/// it counts as 0.
fn tool_list_tokens() -> u64 {
    static TOKENS: OnceLock<u64> = OnceLock::new();
    *TOKENS.get_or_init(|| {
        let descriptors: Vec<&'static crate::tools::registry::ToolDescriptor> =
            crate::tools::registry::all_descriptors().collect();
        super::openai_compat::tool_schema::translate(&descriptors)
            .map(|manifest| manifest.to_string().len() as u64 / 4)
            .unwrap_or(0)
    })
}

/// The announcement of a window below [`CONTEXT_FLOOR_TOKENS`]. Critical
/// when it cannot hold even the tool list: then no session turn fits.
fn short_window_notice(model: &str, tokens: u64) -> Notification {
    let remedy = format!(
        "Set OLLAMA_CONTEXT_LENGTH to {CONTEXT_FLOOR_TOKENS} or more on the Ollama server and restart it."
    );
    if tokens < tool_list_tokens() {
        Notification::new(
            Priority::Critical,
            format!(
                "Ollama is running {model} with a context window of {tokens} tokens, too few for \
                 embraOS's tool list and system prompt, so no turn fits it. Ollama 0.40.25 refuses \
                 each one; an earlier Ollama may cut it with no error, and the model then works \
                 without its identity, most of its tools and its earlier turns. {remedy}"
            ),
        )
    } else {
        Notification::new(
            Priority::Normal,
            format!(
                "Ollama is running {model} with a context window of {tokens} tokens, below the \
                 {CONTEXT_FLOOR_TOKENS} embraOS needs. When a request outgrows it, Ollama drops \
                 the oldest messages with no error. Ollama 0.40.25 refuses what does not fit even \
                 then; an earlier Ollama may cut it with no error. {remedy}"
            ),
        )
    }
}

/// The two results are about the same provider, model and endpoint: the
/// comparison [`transition_events`] and [`carry_context_window`] make.
fn same_target(prev: &ProviderProbe, next: &ProviderProbe) -> bool {
    prev.configured && prev.kind == next.kind && prev.model == next.model && prev.endpoint == next.endpoint
}

/// Keep the last context-window reading while the model is unloaded.
/// Ollama lists loaded models only, and it unloads an idle one after
/// `OLLAMA_KEEP_ALIVE` (5 minutes by default); without the carry, every
/// reload would read as a first sighting and repeat the warning. Only for
/// the same target, and never over a fresh reading; an MLX build read
/// afresh without its maximum is given the maximum read before.
///
/// A native model's window is not kept: its server says it at every probe
/// that finds the model, and while it loads, the window it had is not the
/// one to show (the operator may have asked for another).
pub fn carry_context_window(prev: Option<&ProviderProbe>, next: &mut ProviderProbe) {
    // An MLX build this probe found loaded and could not ask for its
    // maximum (`/api/show` did not answer, or named none): the maximum
    // read before for the same target stands. It is the model's own, and
    // the next answer that names one replaces it.
    if matches!(next.context_window, Some(ContextWindow::ModelMaximum { tokens: None, .. })) {
        let known = prev.filter(|p| same_target(p, next)).and_then(|p| match &p.context_window {
            Some(ContextWindow::ModelMaximum { tokens, .. }) => *tokens,
            _ => None,
        });
        if let (Some(known), Some(ContextWindow::ModelMaximum { tokens, .. })) = (known, next.context_window.as_mut()) {
            *tokens = Some(known);
        }
        return;
    }
    if next.context_window.is_some() {
        return;
    }
    if let Some(p) = prev
        && same_target(p, next)
    {
        next.context_window = p.context_window.clone().filter(ContextWindow::stands_while_unloaded);
    }
}

/// What the operator can do about a provider that is not reachable. A
/// native model's server is embrad's to keep, and `/native` says what it is
/// doing; any other is a server of the operator's.
fn unreachable_remedy(kind: &str) -> &'static str {
    match ProviderKind::from_str(kind) {
        Some(ProviderKind::Native) => "/native shows what the model server is doing, or switch with /provider.",
        Some(
            ProviderKind::Anthropic
            | ProviderKind::Gemini
            | ProviderKind::OpenAi
            | ProviderKind::Ollama
            | ProviderKind::LmStudio,
        )
        | None => "Check the server, or switch with /provider.",
    }
}

/// Operator notifications for a probe result, given the previous one.
/// Pure — fires only on CHANGES of the same target, never for an
/// unconfigured provider, so a headless instance never floods the
/// bounded channel and a steady failure is announced once.
pub fn transition_events(prev: Option<&ProviderProbe>, next: &ProviderProbe) -> Vec<Notification> {
    let mut out = Vec::new();
    if !next.configured {
        return out;
    }
    let prev = prev.filter(|p| same_target(p, next));
    let prev_reachable = prev.map(|p| p.reachable);
    let prev_model_present = prev.and_then(|p| p.model_present);
    let prev_key_state = prev.and_then(|p| p.key_state.as_deref());

    if !next.reachable {
        if prev_reachable != Some(false) {
            let why = next
                .error
                .as_deref()
                .map(|e| format!(": {e}"))
                .unwrap_or_default();
            out.push(Notification::new(
                Priority::Critical,
                format!(
                    "LLM provider {} ({}) is unreachable{why} — turns will fail until it is \
                     back. {}",
                    next.kind,
                    next.endpoint,
                    unreachable_remedy(&next.kind)
                ),
            ));
        }
        return out; // nothing else is knowable while unreachable
    }
    if prev_reachable == Some(false) {
        out.push(Notification::new(
            Priority::Normal,
            format!("LLM provider {} ({}) is reachable again.", next.kind, next.endpoint),
        ));
    }
    if next.model_present == Some(false) && prev_model_present != Some(false) {
        // Every provider's model is chosen with `/model`.
        let remedy = "run /model to pick an available model";
        out.push(Notification::new(
            Priority::Critical,
            format!(
                "Configured model '{}' was not found on {} ({}) — {remedy}.",
                next.model, next.kind, next.endpoint
            ),
        ));
    }
    if let Some(k) = next.key_state.as_deref().filter(|k| *k != "valid")
        && prev_key_state != Some(k)
    {
        out.push(Notification::new(
            Priority::Critical,
            format!(
                "{} rejected the API key ({k}) — run /provider --setup {}.",
                next.kind, next.kind
            ),
        ));
    }
    // A short window once, and its fix once. An MLX build and an
    // unreported window never notify.
    let prev_short = prev
        .and_then(|p| p.context_window.as_ref())
        .is_some_and(ContextWindow::is_short);
    match &next.context_window {
        Some(ContextWindow::Window {
            tokens,
            below_floor: true,
            ..
        }) if !prev_short => out.push(short_window_notice(&next.model, *tokens)),
        Some(ContextWindow::Window {
            tokens,
            below_floor: false,
            ..
        }) if prev_short => out.push(Notification::new(
            Priority::Normal,
            format!(
                "Ollama now runs {} with a context window of {tokens} tokens.",
                next.model
            ),
        )),
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn target(kind: ProviderKind, model: &str, endpoint: &str) -> ProbeTarget {
        ProbeTarget {
            kind,
            model: model.into(),
            key: "sk-test".into(),
            endpoint: endpoint.into(),
        }
    }

    fn result(reachable: bool, model_present: Option<bool>, key_state: Option<&str>) -> ProviderProbe {
        let mut p = ProviderProbe::base(&target(ProviderKind::LmStudio, "m", "http://x:1234"), "http://x:1234".into());
        p.reachable = reachable;
        p.model_present = model_present;
        p.key_state = key_state.map(str::to_string);
        p
    }

    #[test]
    fn unconfigured_probe_never_notifies_and_reads_unknown() {
        let p = ProviderProbe::unconfigured();
        assert_eq!(p.state(), "unknown");
        assert!(transition_events(None, &p).is_empty());
        assert!(transition_events(Some(&result(true, Some(true), Some("valid"))), &p).is_empty());
        assert_eq!(p.summary_line(), "no LLM provider configured yet");
    }

    #[test]
    fn transition_table_fires_on_changes_only() {
        let ok = result(true, Some(true), Some("valid"));
        let down = result(false, None, None);
        let absent = result(true, Some(false), Some("valid"));
        let bad_key = result(true, None, Some("invalid"));

        // Boot: healthy → silent; unreachable → one Critical.
        assert!(transition_events(None, &ok).is_empty());
        let n = transition_events(None, &down);
        assert_eq!(n.len(), 1);
        assert!(matches!(n[0].priority, Priority::Critical));
        assert!(n[0].message.contains("unreachable"));
        // Still down → silent. Recovered → one Normal.
        assert!(transition_events(Some(&down), &down).is_empty());
        let n = transition_events(Some(&down), &ok);
        assert_eq!(n.len(), 1);
        assert!(matches!(n[0].priority, Priority::Normal));
        // Model missing: once, then silent while unchanged.
        let n = transition_events(Some(&ok), &absent);
        assert_eq!(n.len(), 1);
        assert!(n[0].message.contains("run /model to pick"));
        assert!(transition_events(Some(&absent), &absent).is_empty());
        // Key rejected: once.
        let n = transition_events(Some(&ok), &bad_key);
        assert_eq!(n.len(), 1);
        assert!(n[0].message.contains("rejected the API key (invalid)"));
        assert!(transition_events(Some(&bad_key), &bad_key).is_empty());
        // A different target resets the comparison: a first-seen failure
        // on the new provider is announced even if the old one was down.
        let mut other_down = down.clone();
        other_down.kind = "ollama".into();
        assert_eq!(transition_events(Some(&down), &other_down).len(), 1);
        assert_eq!(ok.state(), "up");
        assert_eq!(down.state(), "down");
        assert!(ok.healthy() && !down.healthy() && !absent.healthy() && !bad_key.healthy());
    }

    /// A model the API does not serve (a selectable id the key has no
    /// access to, or an env/config passthrough id) must point the operator
    /// at the command that changes it. For Anthropic that is `/model`.
    #[test]
    fn missing_model_hint_names_the_command_that_fixes_it() {
        let mut absent = ProviderProbe::base(
            &target(ProviderKind::Anthropic, "claude-opus-5-5", ""),
            "api.anthropic.com".into(),
        );
        absent.reachable = true;
        absent.model_present = Some(false);
        absent.key_state = Some("valid".into());
        let n = transition_events(None, &absent);
        assert_eq!(n.len(), 1);
        assert!(n[0].message.contains("'claude-opus-5-5' was not found"), "{}", n[0].message);
        assert!(n[0].message.contains("run /model to pick"), "{}", n[0].message);
        assert!(!n[0].message.contains("--setup"), "{}", n[0].message);

        // Gemini, OpenAI, Ollama, LM Studio and a native model pick their
        // model with `/model` too: every provider there is.
        let others: Vec<ProviderKind> = ProviderKind::ALL.into_iter().filter(|kind| *kind != ProviderKind::Anthropic).collect();
        assert!(others.contains(&ProviderKind::OpenAi) && others.len() == 5);
        for kind in others {
            let mut absent = ProviderProbe::base(&target(kind, "m", ""), "host".into());
            absent.reachable = true;
            absent.model_present = Some(false);
            absent.key_state = Some("valid".into());
            let n = transition_events(None, &absent);
            assert_eq!(n.len(), 1, "{kind:?}");
            assert!(n[0].message.contains("run /model to pick"), "{}", n[0].message);
            assert!(!n[0].message.contains("--setup"), "{}", n[0].message);
        }
    }

    #[test]
    fn classify_model_status_maps_presence_and_key_state() {
        let mut p = result(true, None, None);
        classify_model_status(&mut p, 200);
        assert_eq!((p.model_present, p.key_state.as_deref()), (Some(true), Some("valid")));
        let mut p = result(true, None, None);
        classify_model_status(&mut p, 404);
        assert_eq!((p.model_present, p.key_state.as_deref()), (Some(false), Some("valid")));
        assert!(p.error.as_deref().unwrap().contains("not found"));
        let mut p = result(true, None, None);
        classify_model_status(&mut p, 401);
        assert_eq!((p.model_present, p.key_state.as_deref()), (None, Some("invalid")));
        let mut p = result(true, None, None);
        classify_model_status(&mut p, 403);
        assert_eq!(p.key_state.as_deref(), Some("forbidden"));
        let mut p = result(true, None, None);
        classify_model_status(&mut p, 529);
        assert_eq!(p.error.as_deref(), Some("HTTP 529"));
        assert!(p.model_present.is_none() && p.key_state.is_none());
    }

    /// Through the provider gateway the target's base is the gateway's
    /// prefixed one: the probe's GET lands on the prefixed models path and
    /// the endpoint label names the gateway's host and port.
    #[tokio::test]
    async fn a_cloud_probe_through_the_gateway_hits_the_prefixed_models_path_and_names_the_gateway_host()
    {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/models/claude-opus-5"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/gemini/v1beta/models/gemini-4-carbon"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let gateway_host = server.uri().trim_start_matches("http://").to_string();
        let anthropic = target(
            ProviderKind::Anthropic,
            "claude-opus-5",
            &format!("{}/anthropic", server.uri()),
        );
        let p = probe(Some(&anthropic)).await;
        assert!(p.reachable && p.model_present == Some(true), "{p:?}");
        assert_eq!(p.endpoint, gateway_host);
        let gemini = target(
            ProviderKind::Gemini,
            "gemini-4-carbon",
            &format!("{}/gemini", server.uri()),
        );
        let p = probe(Some(&gemini)).await;
        assert!(p.reachable && p.model_present == Some(true), "{p:?}");
        assert_eq!(p.endpoint, gateway_host);
        // OpenAI's, under the gateway's prefix for it, with its key as a bearer.
        let astra = crate::provider::openai::DEFAULT_MODEL;
        Mock::given(method("GET"))
            .and(path(format!("/openai/v1/models/{astra}")))
            .and(wiremock::matchers::header("authorization", "Bearer sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let openai = target(ProviderKind::OpenAi, astra, &format!("{}/openai", server.uri()));
        let p = probe(Some(&openai)).await;
        assert!(p.reachable && p.model_present == Some(true), "{p:?}");
        assert_eq!((p.endpoint.as_str(), p.kind.as_str()), (gateway_host.as_str(), "openai"));
    }

    /// A gateway toggle changes the host reached, so the probe that follows
    /// is a first sighting of a new target: a standing failure is announced
    /// once more, a healthy flip says nothing.
    #[test]
    fn a_gateway_toggle_is_a_new_probe_target() {
        let direct = ProviderProbe::base(
            &target(ProviderKind::Anthropic, "claude-opus-5", "https://api.anthropic.com"),
            host_label("https://api.anthropic.com"),
        );
        let routed = ProviderProbe::base(
            &target(ProviderKind::Anthropic, "claude-opus-5", "http://gw:4000/anthropic"),
            host_label("http://gw:4000/anthropic"),
        );
        assert_eq!(direct.endpoint, "api.anthropic.com");
        assert_eq!(routed.endpoint, "gw:4000");
        assert!(same_target(&direct, &direct.clone()));
        assert!(!same_target(&direct, &routed));
        let mut healthy_routed = routed.clone();
        healthy_routed.reachable = true;
        healthy_routed.model_present = Some(true);
        healthy_routed.key_state = Some("valid".into());
        assert!(transition_events(Some(&direct), &healthy_routed).is_empty());
    }

    #[tokio::test]
    async fn cloud_probe_reports_present_absent_and_unreachable() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models/claude-opus-5"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models/claude-nope"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;
        let t = target(ProviderKind::Anthropic, "claude-opus-5", "");
        let p = probe_model_url(&t, &format!("{}/v1/models/claude-opus-5", server.uri()), "mock").await;
        assert!(p.reachable && p.model_present == Some(true) && p.latency_ms.is_some());
        assert_eq!(p.kind, "anthropic");
        let req = &server.received_requests().await.unwrap()[0];
        assert_eq!(req.headers.get("x-api-key").unwrap(), "sk-test");
        assert_eq!(req.headers.get("anthropic-version").unwrap(), ANTHROPIC_API_VERSION);
        assert_eq!(req.headers.get("user-agent").unwrap(), embra_tools_core::USER_AGENT, "the probe names the OS");

        let t = target(ProviderKind::Anthropic, "claude-nope", "");
        let p = probe_model_url(&t, &format!("{}/v1/models/claude-nope", server.uri()), "mock").await;
        assert!(p.reachable && p.model_present == Some(false));

        // Nothing listens on this port → unreachable, nothing else claimed.
        let p = probe_model_url(&t, "http://127.0.0.1:1/v1/models/x", "mock").await;
        assert!(!p.reachable && p.model_present.is_none() && p.key_state.is_none());
        assert!(p.error.is_some());
        assert_eq!(p.state(), "down");

        // OpenAI: the same three answers, its key as a bearer and in no
        // header of another provider's. Its arm was run by the live test
        // alone, which is ignored (the second look, 2026-12-17).
        let astra = crate::provider::openai::DEFAULT_MODEL;
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path(format!("/v1/models/{astra}"))).respond_with(ResponseTemplate::new(200).set_body_string("{}")).mount(&server).await;
        Mock::given(method("GET")).and(path("/v1/models/gpt-nope")).respond_with(ResponseTemplate::new(404).set_body_string("{}")).mount(&server).await;
        Mock::given(method("GET")).and(path("/v1/models/gpt-denied")).respond_with(ResponseTemplate::new(401).set_body_string("{}")).mount(&server).await;
        let t = target(ProviderKind::OpenAi, astra, &server.uri());
        let p = probe(Some(&t)).await;
        assert!(p.reachable && p.model_present == Some(true) && p.key_state.as_deref() == Some("valid"), "{p:?}");
        assert_eq!(p.kind, "openai");
        let req = &server.received_requests().await.unwrap()[0];
        assert_eq!(req.headers.get("authorization").unwrap(), "Bearer sk-test");
        assert!(req.headers.get("x-api-key").is_none() && req.headers.get("x-goog-api-key").is_none() && req.headers.get("anthropic-version").is_none());
        assert_eq!(req.headers.get("user-agent").unwrap(), embra_tools_core::USER_AGENT);
        let p = probe(Some(&target(ProviderKind::OpenAi, "gpt-nope", &server.uri()))).await;
        assert!(p.reachable && p.model_present == Some(false), "{p:?}");
        let p = probe(Some(&target(ProviderKind::OpenAi, "gpt-denied", &server.uri()))).await;
        assert!(p.reachable && p.key_state.as_deref() == Some("invalid"), "{p:?}");
        let p = probe(Some(&target(ProviderKind::OpenAi, astra, "http://127.0.0.1:1"))).await;
        assert!(!p.reachable && p.error.is_some() && p.state() == "down");
    }

    #[tokio::test]
    async fn openai_compat_probe_checks_exact_model_membership() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [{"id": "qwen/qwen3.8-27b"}, {"id": "openai/gpt-oss-20b"}]
            })))
            .mount(&server)
            .await;
        let p = probe(Some(&target(ProviderKind::LmStudio, "qwen/qwen3.8-27b", &server.uri()))).await;
        assert!(p.reachable && p.model_present == Some(true));
        assert_eq!(p.kind, "lm_studio");
        let p = probe(Some(&target(ProviderKind::LmStudio, "qwen/qwen3.8", &server.uri()))).await;
        assert!(p.reachable && p.model_present == Some(false), "prefix must not count as present");
        assert!(p.error.as_deref().unwrap().contains("2 models"));
        let p = probe(Some(&target(ProviderKind::Ollama, "x", "http://127.0.0.1:1"))).await;
        assert!(!p.reachable);
        assert!(probe(None).await.state() == "unknown");
    }

    /// A hosted model's context window is read from its entry in the
    /// provider's models API, the request the probe makes already:
    /// Anthropic's `max_input_tokens` and Gemini's `inputTokenLimit`.
    /// OpenAI's entry names none. An entry without the field, with a null
    /// or with another shape leaves the probe as it was: present, and no
    /// window. The reading is kept while a later probe cannot read it.
    #[tokio::test]
    async fn a_hosted_models_window_is_read_from_its_entry_in_the_providers_models_api() {
        let server = MockServer::start().await;
        let entry = |route: &str, body: serde_json::Value| Mock::given(method("GET")).and(path(route.to_string())).respond_with(ResponseTemplate::new(200).set_body_json(body));
        entry("/v1/models/claude-opus-5-6", serde_json::json!({"id": "claude-opus-5-6", "type": "model", "display_name": "Claude Opus 5.6", "max_input_tokens": 1_000_000, "max_tokens": 128_000})).mount(&server).await;
        entry("/v1/models/claude-without", serde_json::json!({"id": "claude-without", "type": "model"})).mount(&server).await;
        entry("/v1/models/claude-null", serde_json::json!({"id": "claude-null", "max_input_tokens": null})).mount(&server).await;
        entry("/v1/models/claude-words", serde_json::json!({"id": "claude-words", "max_input_tokens": "a million"})).mount(&server).await;
        Mock::given(method("GET")).and(path("/v1/models/claude-text")).respond_with(ResponseTemplate::new(200).set_body_string("not json")).mount(&server).await;
        Mock::given(method("GET")).and(path("/v1/models/claude-nope")).respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({"max_input_tokens": 1_000_000}))).mount(&server).await;
        entry("/v1beta/models/gemini-4-argon", serde_json::json!({"name": "models/gemini-4-argon", "inputTokenLimit": 1_048_576, "outputTokenLimit": 65_536})).mount(&server).await;
        entry("/v1/models/gpt-with-a-foreign-field", serde_json::json!({"id": "gpt-with-a-foreign-field", "object": "model", "max_input_tokens": 400_000, "inputTokenLimit": 400_000})).mount(&server).await;
        let asked = |kind: ProviderKind, route: &'static str, model: &'static str| {
            let url = format!("{}{route}/{model}", server.uri());
            async move { probe_model_url(&target(kind, model, ""), &url, "mock").await }
        };
        let window = |p: &ProviderProbe| p.context_window.as_ref().and_then(ContextWindow::tokens);

        let opus = asked(ProviderKind::Anthropic, "/v1/models", "claude-opus-5-6").await;
        assert!(matches!(opus.context_window, Some(ContextWindow::ModelsOwn { tokens: 1_000_000, .. })), "{:?}", opus.context_window);
        assert_eq!((opus.model_present, opus.state()), (Some(true), "up"));
        assert!(opus.summary_line().contains("context window 1000000 tokens"), "{}", opus.summary_line());
        assert_eq!(serde_json::to_value(&opus).unwrap()["context_window"]["state"], "models_own");
        for model in ["claude-without", "claude-null", "claude-words", "claude-text"] {
            let p = asked(ProviderKind::Anthropic, "/v1/models", model).await;
            assert_eq!((window(&p), p.model_present, p.state()), (None, Some(true), "up"), "{model}");
        }
        let nope = asked(ProviderKind::Anthropic, "/v1/models", "claude-nope").await;
        assert_eq!((window(&nope), nope.model_present), (None, Some(false)), "a model that is not there has no window");

        let argon = asked(ProviderKind::Gemini, "/v1beta/models", "gemini-4-argon").await;
        assert!(matches!(argon.context_window, Some(ContextWindow::ModelsOwn { tokens: 1_048_576, .. })), "{:?}", argon.context_window);
        // Each provider's own field and no other's: OpenAI's entry names no window.
        let astra = asked(ProviderKind::OpenAi, "/v1/models", "gpt-with-a-foreign-field").await;
        assert_eq!((window(&astra), astra.model_present), (None, Some(true)));
        assert_eq!(window(&asked(ProviderKind::Gemini, "/v1/models", "claude-opus-5-6").await), None, "Gemini's field is not Anthropic's");

        // The reading is kept while the provider cannot be asked, for the same model alone.
        let mut unreachable = ProviderProbe::base(&target(ProviderKind::Anthropic, "claude-opus-5-6", ""), "mock".into());
        carry_context_window(Some(&opus), &mut unreachable);
        assert_eq!(window(&unreachable), Some(1_000_000));
        let mut other = ProviderProbe::base(&target(ProviderKind::Anthropic, "claude-without", ""), "mock".into());
        carry_context_window(Some(&opus), &mut other);
        assert_eq!(window(&other), None);
        // It is no window Ollama trims to: nothing is announced for it.
        assert!(transition_events(None, &opus).is_empty() && transition_events(Some(&opus), &opus).is_empty());
    }

    /// A completed call asks for a probe where the last one read no window
    /// for its model, or one the call's request was larger than (the model
    /// was loaded again since): once for the state the window was left in.
    /// Never for another model than the probe's, before a provider is
    /// configured, for a window that is no figure (an MLX build's on
    /// Ollama where the server named no maximum, one that is not
    /// reported), or for a request the window holds.
    #[test]
    fn a_completed_call_asks_for_a_probe_while_its_models_window_is_unread_or_outgrown() {
        let unread = result(true, Some(true), Some("valid"));
        let with = |window: ContextWindow| {
            let mut probe = unread.clone();
            probe.context_window = Some(window);
            probe
        };
        let read = with(ContextWindow::Loaded { tokens: 8192, seen_at: Utc::now() });
        assert!(!wants_a_probe(None, "m", Some(100), false), "no probe yet: its own first round comes");
        assert!(!wants_a_probe(Some(&ProviderProbe::unconfigured()), "m", Some(100), false));
        assert!(!wants_a_probe(Some(&unread), "another", Some(100), false), "the probe is of another model");
        assert!(wants_a_probe(Some(&unread), "m", Some(100), false), "the first call of a model whose window is unread");
        assert!(wants_a_probe(Some(&unread), "m", None, false), "whether or not the server said the request's size");
        assert!(!wants_a_probe(Some(&unread), "m", Some(100), true), "asked once");
        assert!(!wants_a_probe(Some(&read), "m", Some(8192), false), "a request the window holds");
        assert!(wants_a_probe(Some(&read), "m", Some(20_000), false), "a request the server took that the window read does not hold: the model was loaded again");
        assert!(!wants_a_probe(Some(&read), "m", Some(20_000), true));
        assert!(!wants_a_probe(Some(&read), "m", None, false));
        for no_figure in [ContextWindow::ModelMaximum { tokens: None, seen_at: Utc::now() }, ContextWindow::Unavailable { reason: "HTTP 404 from /api/ps".into() }] {
            assert!(!wants_a_probe(Some(&with(no_figure)), "m", Some(1_000_000), false), "the server was asked and named no figure: a completed call does not ask again, the rounds do");
        }
        // The state a probe leaves the window in: its model and the figure it read.
        assert_eq!((window_state(&unread), window_state(&read)), (("m", None), ("m", Some(8192))));
    }

    /// On LM Studio the window is the one the model is loaded with, from
    /// the server's own list of models (`/api/v0/models`), as its server
    /// answered on 2026-12-25: none while the model is not loaded, and the
    /// model's own maximum is not taken for it.
    #[tokio::test]
    async fn lm_studios_window_is_the_one_the_model_is_loaded_with() {
        let listed = |state: &str, loaded: serde_json::Value| {
            serde_json::json!({"object": "list", "data": [
                {"id": "text-embedding-nomic-embed-text-v1.5", "object": "model", "type": "embeddings", "state": "not-loaded", "max_context_length": 2048},
                {"id": "qwen3.5-4b", "object": "model", "type": "llm", "state": state, "max_context_length": 262_144, "loaded_context_length": loaded},
            ]})
        };
        let now = Utc::now();
        let of = |body: serde_json::Value, model: &str| lm_studio_window_of(body.to_string().as_bytes(), model, now).and_then(|window| window.tokens());
        assert_eq!(of(listed("loaded", serde_json::json!(8192)), "qwen3.5-4b"), Some(8192));
        assert!(matches!(lm_studio_window_of(listed("loaded", serde_json::json!(8192)).to_string().as_bytes(), "qwen3.5-4b", now), Some(ContextWindow::Loaded { .. })));
        assert_eq!(of(listed("not-loaded", serde_json::Value::Null), "qwen3.5-4b"), None, "not loaded: the maximum is not the window");
        assert_eq!(of(listed("not-loaded", serde_json::json!(8192)), "qwen3.5-4b"), None);
        assert_eq!(of(listed("loaded", serde_json::Value::Null), "qwen3.5-4b"), None);
        assert_eq!(of(listed("loaded", serde_json::json!(0)), "qwen3.5-4b"), None);
        assert_eq!(of(listed("loaded", serde_json::json!(8192)), "qwen3.5"), None, "another model's entry is not this one's");
        assert_eq!(of(serde_json::json!({"data": "none"}), "qwen3.5-4b"), None);
        assert_eq!(lm_studio_window_of(b"not json", "qwen3.5-4b", now), None);

        // The probe asks for it once the model is listed, and a server without that list is none the worse.
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/v1/models")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"object": "list", "data": [{"id": "qwen3.5-4b"}]}))).mount(&server).await;
        let bare = probe(Some(&target(ProviderKind::LmStudio, "qwen3.5-4b", &server.uri()))).await;
        assert_eq!((bare.model_present, bare.context_window.clone(), bare.state()), (Some(true), None, "up"), "no list of loaded models: no window, and nothing else moves");
        Mock::given(method("GET")).and(path("/api/v0/models")).respond_with(ResponseTemplate::new(200).set_body_json(listed("loaded", serde_json::json!(8192)))).mount(&server).await;
        let loaded = probe(Some(&target(ProviderKind::LmStudio, "qwen3.5-4b", &server.uri()))).await;
        assert!(matches!(loaded.context_window, Some(ContextWindow::Loaded { tokens: 8192, .. })), "{:?}", loaded.context_window);
        assert!(loaded.summary_line().contains("context window 8192 tokens"), "{}", loaded.summary_line());
        // Unloaded since: the window it had is not kept for it.
        let mut idle = ProviderProbe::base(&target(ProviderKind::LmStudio, "qwen3.5-4b", &server.uri()), server.uri());
        carry_context_window(Some(&loaded), &mut idle);
        assert_eq!(idle.context_window, None);
    }

    /// What llama.cpp 1.0.0's server answers on every route while it reads
    /// the model's file (read from a run).
    const LOADING: &str = r#"{"error":{"message":"Loading model","type":"unavailable_error","code":503}}"#;

    /// A native model's server that lists `ids` and answers `/props` with
    /// `props`.
    async fn native_server(ids: &[&str], props: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        let data: Vec<_> = ids.iter().map(|id| serde_json::json!({ "id": id, "object": "model", "meta": {"n_ctx": 1, "n_ctx_train": 262144} })).collect();
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "object": "list", "data": data, "models": [] })))
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/props")).respond_with(props).mount(&server).await;
        server
    }

    async fn props_requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/props").count()
    }

    /// While the server reads the model's file every route answers 503. The
    /// provider is there: the result says so, says that the model is
    /// loading, and nothing is announced, whatever the result before it was.
    #[tokio::test]
    async fn a_native_model_that_is_loading_is_reachable_and_nothing_is_announced() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(503).set_body_string(LOADING)).mount(&server).await;
        let t = target(ProviderKind::Native, "qwen3.8-27b", &server.uri());
        let p = probe(Some(&t)).await;
        assert!(p.reachable && p.loading, "{p:?}");
        assert_eq!((p.model_present, p.key_state.as_deref(), p.error.as_deref(), &p.context_window), (None, None, None, &None));
        assert_eq!(p.state(), "up");
        assert!(p.healthy(), "nothing for the operator to do but wait");
        assert!(p.summary_line().contains(" · the model is loading · "), "{}", p.summary_line());
        assert_eq!(props_requests(&server).await, 0, "the window is asked of a server that lists the model");
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["loading"], true);

        // Nothing is said: at the first probe, after a ready one, and at the next one.
        let mut ready = ProviderProbe::base(&t, t.endpoint.clone());
        ready.reachable = true;
        ready.model_present = Some(true);
        ready.key_state = Some("valid".into());
        assert!(!serde_json::to_value(&ready).unwrap().as_object().unwrap().contains_key("loading"), "absent unless loading");
        for prev in [None, Some(&ready), Some(&p)] {
            assert!(transition_events(prev, &p).is_empty(), "{prev:?}");
        }
        assert!(transition_events(Some(&p), &ready).is_empty(), "loaded: nothing to announce either");
        // After a server that was not there, it is back.
        let mut down = ProviderProbe::base(&t, t.endpoint.clone());
        down.error = Some("connection refused".into());
        let back = transition_events(Some(&down), &p);
        assert_eq!(back.len(), 1);
        assert!(back[0].message.ends_with("is reachable again."), "{}", back[0].message);

        // The same answer from a server preset is an error like any 5xx,
        // and a 503 that is no load is one on a native model's server too.
        let studio = probe(Some(&target(ProviderKind::LmStudio, "m", &server.uri()))).await;
        assert!(studio.reachable && !studio.loading);
        assert_eq!(studio.error.as_deref(), Some("HTTP 503 from /v1/models"));
        let busy = MockServer::start().await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(503).set_body_string("no slot available")).mount(&busy).await;
        let p = probe(Some(&target(ProviderKind::Native, "qwen3.8-27b", &busy.uri()))).await;
        assert!(p.reachable && !p.loading);
        assert_eq!(p.error.as_deref(), Some("HTTP 503 from /v1/models"));
        // A native model's server has no bearer to reject.
        let closed = MockServer::start().await;
        Mock::given(method("GET")).respond_with(ResponseTemplate::new(401)).mount(&closed).await;
        let p = probe(Some(&target(ProviderKind::Native, "qwen3.8-27b", &closed.uri()))).await;
        assert_eq!((p.key_state.as_deref(), p.error.as_deref()), (None, Some("HTTP 401 from /v1/models")));
        assert!(transition_events(None, &p).is_empty(), "and nobody is sent to a setup it does not have");
    }

    /// The window is the one the server says it loaded the model with
    /// (`/props`, as llama.cpp 1.0.0 answers it), shown and never announced:
    /// a longer request is refused with its size.
    #[tokio::test]
    async fn a_native_models_probe_reads_the_window_the_model_was_loaded_with() {
        let props = |n_ctx: serde_json::Value| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "default_generation_settings": {"n_ctx": n_ctx, "params": {"n_predict": -1}},
                "total_slots": 1, "model_alias": "qwen3.8-27b", "model_path": "/embra/data/models/qwen3.8-27b/Qwen3.8-27B-Q4_K_M.gguf",
                "chat_template": "{{ messages }}", "is_sleeping": false
            }))
        };
        let server = native_server(&["qwen3.8-27b"], props(serde_json::json!(65536))).await;
        let t = target(ProviderKind::Native, "qwen3.8-27b", &server.uri());
        let p = probe(Some(&t)).await;
        assert!(p.reachable && !p.loading && p.model_present == Some(true), "{p:?}");
        assert_eq!(p.kind, "native");
        assert!(matches!(p.context_window, Some(ContextWindow::Loaded { tokens: 65536, .. })), "{:?}", p.context_window);
        assert!(p.summary_line().contains(" · model present · context window 65536 tokens · "), "{}", p.summary_line());
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!((json["context_window"]["state"].as_str(), json["context_window"]["tokens"].as_u64()), (Some("loaded"), Some(65536)));
        assert!(transition_events(None, &p).is_empty());

        // A window under the floor of a server that trims, and under the
        // tool list itself: shown, and nothing is announced.
        let small = native_server(&["qwen3.8-27b"], props(serde_json::json!(4096))).await;
        let p = probe(Some(&target(ProviderKind::Native, "qwen3.8-27b", &small.uri()))).await;
        assert!(matches!(p.context_window, Some(ContextWindow::Loaded { tokens: 4096, .. })));
        assert!(transition_events(None, &p).is_empty(), "the server refuses a longer request: no silent cut to warn of");

        // Another model than the one asked for: not found, and the window is not asked.
        let other = native_server(&["qwen4-35b-a3b"], props(serde_json::json!(65536))).await;
        let p = probe(Some(&target(ProviderKind::Native, "qwen3.8-27b", &other.uri()))).await;
        assert_eq!((p.model_present, &p.context_window), (Some(false), &None));
        assert_eq!(props_requests(&other).await, 0);

        // What `/props` can answer besides.
        for (answer, expected) in [
            (ResponseTemplate::new(404), Some("HTTP 404 from /props")),
            (props(serde_json::json!(0)), Some("the answer from /props names no context window")),
            (props(serde_json::json!("many")), Some("the answer from /props names no context window")),
            (ResponseTemplate::new(200).set_body_string("<html>a page</html>"), Some("the answer from /props names no context window")),
            // It began to load another model between the two requests: no reading now.
            (ResponseTemplate::new(503).set_body_string(LOADING), None),
        ] {
            let server = native_server(&["qwen3.8-27b"], answer).await;
            let p = probe(Some(&target(ProviderKind::Native, "qwen3.8-27b", &server.uri()))).await;
            assert!(p.reachable && p.model_present == Some(true) && p.error.is_none(), "the read changes nothing else: {p:?}");
            match (expected, &p.context_window) {
                (Some(reason), Some(ContextWindow::Unavailable { reason: said })) => assert_eq!(said, reason),
                (None, None) => {}
                (expected, got) => panic!("expected {expected:?}, got {got:?}"),
            }
        }

        // The server presets ask no `/props`.
        let studio = native_server(&["m"], props(serde_json::json!(65536))).await;
        let p = probe(Some(&target(ProviderKind::LmStudio, "m", &studio.uri()))).await;
        assert_eq!((p.model_present, &p.context_window), (Some(true), &None));
        assert_eq!(props_requests(&studio).await, 0);
    }

    /// The probe of an endpoint that was stored with a user and a password
    /// names neither: its result is in `/status`, in a notice and in what a
    /// tool returns.
    #[tokio::test]
    async fn a_stored_password_is_in_no_word_of_the_probe() {
        let t = target(ProviderKind::Ollama, "m", "http://user:opensesame@127.0.0.1:1");
        let p = probe_openai_compat(&t, OpenAiCompatPreset::Ollama, &crate::native_model::Env::in_force()).await;
        assert_eq!(p.endpoint, "http://127.0.0.1:1");
        assert_eq!(p.error.as_deref(), Some("network: connection refused: http://127.0.0.1:1/v1/models"));
    }

    /// A native model's server that does not answer. The two
    /// records say what that is: a server that is coming (embrad has not
    /// looked at the record yet, or the server does not listen yet) is
    /// loading and nothing is announced; one that will not come is
    /// unreachable, with embrad's reason.
    #[tokio::test]
    async fn a_native_models_server_that_does_not_answer_is_starting_or_said_in_embrads_words() {
        use crate::native_model::test_support::{machine, status};
        use embra_boot::native_model::{self as contract, ServiceState, Wanted};
        let (_root, env) = machine("probe-no-answer");
        let first = Wanted::new(contract::by_id("qwen3.8-27b").unwrap());
        // Nothing listens at its socket.
        let t = target(ProviderKind::Native, "qwen3.8-27b", contract::BASE_URL);
        let run = || probe_openai_compat(&t, OpenAiCompatPreset::Native, &env);

        // No record at all (no embrad on this machine): the transport's words.
        let p = run().await;
        assert!(!p.reachable && !p.loading);
        assert_eq!(p.error.as_deref(), Some("network: connection refused: http://model-server.localhost/v1/models"));

        // The record asks for the model and embrad has not looked yet; then
        // it has started the server, which does not listen yet.
        contract::write_settings(&env.settings, Some(&first)).unwrap();
        for said in [status(ServiceState::Off, None, ""), status(ServiceState::Loading, Some(first), "")] {
            contract::write_status(&env.status, &said).unwrap();
            let p = run().await;
            assert!(p.reachable && p.loading && p.error.is_none(), "{said:?}: {p:?}");
            assert!(transition_events(None, &p).is_empty(), "nothing to announce");
        }

        // No server will come: embrad's reason, and the notice names `/native` once.
        let halted = "the model server ended 3 times before it answered (signal 9: killed, by the kernel when memory ran out or by hand); nothing more is tried until the settings change";
        contract::write_status(&env.status, &status(ServiceState::Halted, Some(first), halted)).unwrap();
        let p = run().await;
        assert!(!p.reachable && !p.loading);
        assert_eq!(p.error.as_deref(), Some(format!("the native model is not loaded: {halted}").as_str()));
        let n = transition_events(None, &p);
        assert_eq!(n.len(), 1);
        assert_eq!(
            n[0].message,
            format!("LLM provider native (http://model-server.localhost) is unreachable: the native model is not loaded: {halted} — turns will fail until it is back. /native shows what the model server is doing, or switch with /provider.")
        );
        assert_eq!(n[0].message.matches("/native").count(), 1);

        // embrad says the server answers and it does not: the transport's words.
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(first), "")).unwrap();
        let p = run().await;
        assert!(!p.reachable && !p.loading);
        assert_eq!(p.error.as_deref(), Some("network: connection refused: http://model-server.localhost/v1/models"));

        // A server preset's port that does not answer is not a native model's.
        contract::write_status(&env.status, &status(ServiceState::Off, None, "")).unwrap();
        let p = probe_openai_compat(&target(ProviderKind::Ollama, "m", "http://127.0.0.1:1"), OpenAiCompatPreset::Ollama, &env).await;
        assert!(!p.reachable && !p.loading);
        assert_eq!(p.error.as_deref(), Some("network: connection refused: http://127.0.0.1:1/v1/models"));
    }

    /// A native model's server that still answers for the model before:
    /// the operator asked for another (`/native use`), and embrad starts it
    /// at its next look. The model is coming: loading, and nothing is
    /// announced. Once embrad says the server runs the model asked for, a
    /// list without it is the model missing, said once, as before.
    #[tokio::test]
    async fn a_native_server_still_serving_the_model_before_is_a_model_coming_and_nothing_is_announced() {
        use crate::native_model::test_support::{machine, status};
        use embra_boot::native_model::{self as contract, ServiceState, Wanted};
        let (_root, env) = machine("probe-model-before");
        let first = Wanted::new(contract::by_id("qwen3.8-27b").unwrap());
        let second = Wanted::new(contract::by_id("qwen4-35b-a3b").unwrap());
        let server = native_server(&["qwen3.8-27b"], ResponseTemplate::new(404)).await;
        let t = target(ProviderKind::Native, "qwen4-35b-a3b", &server.uri());
        contract::write_settings(&env.settings, Some(&second)).unwrap();

        // embrad still runs the 27B, and has not looked at the record yet; or
        // it has, and has not stopped the 27B's server yet.
        for said in [status(ServiceState::Ready, Some(first), ""), status(ServiceState::Off, None, "")] {
            contract::write_status(&env.status, &said).unwrap();
            let p = probe_openai_compat(&t, OpenAiCompatPreset::Native, &env).await;
            assert!(p.reachable && p.loading && p.model_present.is_none() && p.error.is_none(), "{said:?}: {p:?}");
            assert!(transition_events(None, &p).is_empty(), "nothing to announce while the model is coming");
        }

        // embrad says the server runs Qwen4 35B-A3B and the list lacks it: missing.
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(second), "")).unwrap();
        let p = probe_openai_compat(&t, OpenAiCompatPreset::Native, &env).await;
        assert!(p.reachable && !p.loading && p.model_present == Some(false), "{p:?}");
        let n = transition_events(None, &p);
        assert_eq!(n.len(), 1);
        assert!(n[0].message.starts_with("Configured model 'qwen4-35b-a3b' was not found on native ("), "{}", n[0].message);

        // A server preset's list without its model is the model missing, whatever the records say.
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(first), "")).unwrap();
        let p = probe_openai_compat(&target(ProviderKind::Ollama, "qwen4-35b-a3b", &server.uri()), OpenAiCompatPreset::Ollama, &env).await;
        assert!(p.reachable && !p.loading && p.model_present == Some(false), "{p:?}");
    }

    /// A native model's window is the server's to say at each probe: a
    /// reading is not kept while the model loads (the operator may have
    /// asked for another window), where Ollama's is kept while unloaded.
    #[test]
    fn a_native_models_window_is_not_kept_while_it_loads() {
        let t = target(ProviderKind::Native, "qwen3.8-27b", embra_boot::native_model::BASE_URL);
        let mut ready = ProviderProbe::base(&t, t.endpoint.clone());
        ready.reachable = true;
        ready.model_present = Some(true);
        ready.context_window = Some(ContextWindow::Loaded { tokens: 65536, seen_at: Utc::now() });
        let mut loading = ProviderProbe::base(&t, t.endpoint.clone());
        loading.reachable = true;
        loading.loading = true;
        carry_context_window(Some(&ready), &mut loading);
        assert_eq!(loading.context_window, None);
        // A fresh reading is never replaced, as before.
        let mut again = ready.clone();
        again.context_window = Some(ContextWindow::Loaded { tokens: 32768, seen_at: Utc::now() });
        carry_context_window(Some(&ready), &mut again);
        assert!(matches!(again.context_window, Some(ContextWindow::Loaded { tokens: 32768, .. })));
        // Ollama's reading is kept, as before.
        let prev = ollama("m:7b", window(4096));
        let mut next = ollama("m:7b", None);
        carry_context_window(Some(&prev), &mut next);
        assert!(matches!(next.context_window, Some(ContextWindow::Window { tokens: 4096, .. })));
    }

    /// A native model's server is embrad's to keep: the operator is pointed
    /// at `/native`, where every other provider's is a server to check.
    #[test]
    fn an_unreachable_provider_is_announced_with_what_the_operator_can_do() {
        let down = |kind: ProviderKind, endpoint: &str| {
            let mut p = ProviderProbe::base(&target(kind, "m", endpoint), endpoint.to_string());
            p.error = Some("connection refused".into());
            p
        };
        let n = transition_events(None, &down(ProviderKind::Native, embra_boot::native_model::BASE_URL));
        assert_eq!(n.len(), 1);
        assert_eq!(
            n[0].message,
            "LLM provider native (http://model-server.localhost) is unreachable: connection refused — turns will fail until it is back. /native shows what the model server is doing, or switch with /provider."
        );
        for kind in [ProviderKind::Anthropic, ProviderKind::Gemini, ProviderKind::Ollama, ProviderKind::LmStudio] {
            let n = transition_events(None, &down(kind, "host"));
            assert_eq!(
                n[0].message,
                format!("LLM provider {} (host) is unreachable: connection refused — turns will fail until it is back. Check the server, or switch with /provider.", kind.as_str()),
                "as it was"
            );
        }
        assert_eq!(unreachable_remedy("a name that is no provider"), "Check the server, or switch with /provider.");
    }

    #[tokio::test]
    async fn record_latest_and_request_probe_round_trip() {
        let p = result(true, Some(true), Some("valid"));
        record(p.clone());
        assert_eq!(latest().map(|l| l.model), Some("m".into()));
        request_probe();
        // The permit is kept, so this resolves without a waiter having
        // been parked first — the mid-probe request case.
        tokio::time::timeout(Duration::from_secs(1), probe_requested())
            .await
            .expect("request_probe must wake the loop");

        // What a recorded probe does to the window the model's server stated
        // when it refused a request: one that reads an MLX build's maximum
        // from the model's metadata leaves it, and one that reads a window a
        // server reported of the model it loaded retires it
        // (`retires_a_stated_window`).
        use crate::provider::context::{note_refusal, stated_window};
        note_refusal("", "m", r#"{"error":{"message":"input length (300000 tokens) exceeds the model's maximum context length (262144 tokens)"}}"#);
        assert_eq!(stated_window("m"), Some(262_144));
        let reading = |window: ContextWindow| {
            let mut read = p.clone();
            read.context_window = Some(window);
            read
        };
        record(reading(ContextWindow::ModelMaximum { tokens: Some(1_048_576), seen_at: Utc::now() }));
        assert_eq!(stated_window("m"), Some(262_144), "the server's own word stands before the metadata's figure");
        record(reading(ContextWindow::Loaded { tokens: 131_072, seen_at: Utc::now() }));
        assert_eq!(stated_window("m"), None, "a window a server reported is the word on it from here on");
    }

    /// A healthy Ollama probe of `model` holding `window`.
    fn ollama(model: &str, window: Option<ContextWindow>) -> ProviderProbe {
        let endpoint = "http://ollama:11434";
        let mut p = ProviderProbe::base(&target(ProviderKind::Ollama, model, endpoint), endpoint.into());
        p.reachable = true;
        p.model_present = Some(true);
        p.key_state = Some("valid".into());
        p.context_window = window;
        p
    }

    fn window(tokens: u64) -> Option<ContextWindow> {
        Some(ContextWindow::Window {
            tokens,
            below_floor: tokens < CONTEXT_FLOOR_TOKENS,
            seen_at: Utc::now(),
        })
    }

    async fn ps_requests(server: &MockServer) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == "/api/ps")
            .collect()
    }

    /// An Ollama that lists `ids` and answers `/api/ps` with `ps`.
    async fn ollama_server(ids: &[&str], ps: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        let data: Vec<_> = ids.iter().map(|id| serde_json::json!({ "id": id })).collect();
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "object": "list", "data": data })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/api/ps")).respond_with(ps).mount(&server).await;
        server
    }

    #[tokio::test]
    async fn ollama_probe_reads_the_window_of_the_loaded_model() {
        let ps = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "models": [
                {"name": "gemma4:12b", "model": "gemma4:12b", "context_length": 4096,
                 "runner": "llamacpp", "details": {"format": "gguf"}},
                {"name": "gemma4:12b-mlx", "model": "gemma4:12b-mlx", "context_length": 4096,
                 "runner": "mlx", "details": {"format": "safetensors"}},
                {"name": "qwen3.8:27b", "model": "qwen3.8:27b", "context_length": 65536,
                 "runner": "llamacpp", "details": {"format": "gguf"}}
            ]
        }));
        let ids = ["gemma4:12b", "gemma4:12b-mlx", "qwen3.8:27b", "qwen3.6:27b", "glm-5.4:cloud"];
        let server = ollama_server(&ids, ps).await;
        let uri = server.uri();

        let p = probe(Some(&target(ProviderKind::Ollama, "gemma4:12b", &uri))).await;
        assert!(
            matches!(
                p.context_window,
                Some(ContextWindow::Window { tokens: 4096, below_floor: true, .. })
            ),
            "{p:?}"
        );
        assert!(p.healthy() && p.error.is_none(), "a short window is not an endpoint failure: {p:?}");
        let asked = ps_requests(&server).await;
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].headers.get("authorization").unwrap(), "Bearer sk-test");

        // MLX: the figure is only what `ollama ps` shows, and this server
        // says nothing of the model's own maximum.
        let p = probe(Some(&target(ProviderKind::Ollama, "gemma4:12b-mlx", &uri))).await;
        assert!(matches!(p.context_window, Some(ContextWindow::ModelMaximum { tokens: None, .. })), "{p:?}");
        let p = probe(Some(&target(ProviderKind::Ollama, "qwen3.8:27b", &uri))).await;
        assert!(
            matches!(
                p.context_window,
                Some(ContextWindow::Window { tokens: 65536, below_floor: false, .. })
            ),
            "{p:?}"
        );
        // Listed by /v1/models but not loaded: nothing to read yet.
        let p = probe(Some(&target(ProviderKind::Ollama, "qwen3.6:27b", &uri))).await;
        assert!(p.model_present == Some(true) && p.context_window.is_none(), "{p:?}");

        // A cloud model and an LM Studio target never ask /api/ps.
        let before = ps_requests(&server).await.len();
        let p = probe(Some(&target(ProviderKind::Ollama, "glm-5.4:cloud", &uri))).await;
        assert!(p.model_present == Some(true) && p.context_window.is_none(), "{p:?}");
        let p = probe(Some(&target(ProviderKind::LmStudio, "gemma4:12b", &uri))).await;
        assert!(p.model_present == Some(true) && p.context_window.is_none(), "{p:?}");
        assert_eq!(ps_requests(&server).await.len(), before);
    }

    /// An MLX build's window is the model's own maximum, which `/api/ps`
    /// does not say (its figure there is the smaller of the `num_ctx` in
    /// force and that maximum) and `/api/show` does, in `model_info`. The probe asks it for an MLX
    /// build and for a cloud model, never for a GGUF build, with the model's
    /// tag and the endpoint's key.
    #[tokio::test]
    async fn an_mlx_builds_window_is_the_models_own_maximum_as_show_names_it() {
        use wiremock::matchers::body_json;
        let ps = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "models": [
                {"name": "gemma4:12b", "model": "gemma4:12b", "context_length": 65536, "runner": "llamacpp", "details": {"format": "gguf"}},
                {"name": "gemma4:12b-mlx", "model": "gemma4:12b-mlx", "context_length": 262144, "runner": "mlx", "details": {"format": "safetensors"}},
                {"name": "qwen4:35b-a3b-nvfp4", "model": "qwen4:35b-a3b-nvfp4", "context_length": 262144, "runner": "mlx", "details": {"format": "safetensors"}},
                {"name": "m:mlx-unsaid", "model": "m:mlx-unsaid", "context_length": 262144, "runner": "mlx", "details": {"format": "safetensors"}}
            ]
        }));
        let server = ollama_server(&["gemma4:12b", "gemma4:12b-mlx", "qwen4:35b-a3b-nvfp4", "m:mlx-unsaid"], ps).await;
        // The answer's other fields are a licence, a template and the like: none is read.
        let show = |architecture: &str, tokens: u64| {
            let mut info = serde_json::Map::new();
            info.insert("general.architecture".into(), serde_json::json!(architecture));
            info.insert("general.parameter_count".into(), serde_json::json!(1_000_000_000u64));
            info.insert(format!("{architecture}.block_count"), serde_json::json!(40));
            info.insert(format!("{architecture}.context_length"), serde_json::json!(tokens));
            info.insert(format!("{architecture}.embedding_length"), serde_json::json!(2560));
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"license": "a licence's text", "details": {"format": "safetensors", "runner": "mlx"}, "model_info": info}))
        };
        Mock::given(method("POST")).and(path("/api/show")).and(body_json(serde_json::json!({"model": "gemma4:12b-mlx"}))).respond_with(show("gemma4", 262_144)).mount(&server).await;
        Mock::given(method("POST")).and(path("/api/show")).and(body_json(serde_json::json!({"model": "qwen4:35b-a3b-nvfp4"}))).respond_with(show("qwen4_moe", 1_048_576)).mount(&server).await;
        let uri = server.uri();
        let shown = || async { server.received_requests().await.unwrap().into_iter().filter(|r| r.url.path() == "/api/show").collect::<Vec<_>>() };

        // `/api/ps` shows 262144 for either, the `num_ctx` in force: the window is the model's.
        let p = probe(Some(&target(ProviderKind::Ollama, "qwen4:35b-a3b-nvfp4", &uri))).await;
        assert!(matches!(p.context_window, Some(ContextWindow::ModelMaximum { tokens: Some(1_048_576), .. })), "{p:?}");
        assert_eq!(p.context_window.as_ref().and_then(ContextWindow::tokens), Some(1_048_576));
        assert_eq!(p.context_window.as_ref().map(ContextWindow::summary).as_deref(), Some("context window 1048576 tokens, the model's maximum"));
        let p = probe(Some(&target(ProviderKind::Ollama, "gemma4:12b-mlx", &uri))).await;
        assert!(matches!(p.context_window, Some(ContextWindow::ModelMaximum { tokens: Some(262_144), .. })), "{p:?}");
        let asked = shown().await;
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[0].headers.get("authorization").unwrap(), "Bearer sk-test");
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&asked[0].body).unwrap(), serde_json::json!({"model": "qwen4:35b-a3b-nvfp4"}));

        // A server that says nothing of the model (no such route here): the case without its figure, as before.
        let p = probe(Some(&target(ProviderKind::Ollama, "m:mlx-unsaid", &uri))).await;
        assert!(matches!(p.context_window, Some(ContextWindow::ModelMaximum { tokens: None, .. })), "{p:?}");
        assert_eq!(p.context_window.as_ref().map(ContextWindow::summary).as_deref(), Some("context window: the model's maximum"));
        assert!(p.healthy() && p.error.is_none(), "{p:?}");

        // A GGUF build is read from `/api/ps` alone.
        let before = shown().await.len();
        let p = probe(Some(&target(ProviderKind::Ollama, "gemma4:12b", &uri))).await;
        assert!(matches!(p.context_window, Some(ContextWindow::Window { tokens: 65536, .. })), "{p:?}");
        assert_eq!(shown().await.len(), before);
    }

    /// A cloud model through Ollama runs on ollama.com with its own maximum,
    /// which `/api/show` names and `/api/ps`, the list of what is loaded on
    /// the machine, never does: the probe asks the one and not the other. A
    /// server that does not say it leaves no reading, and the figure read
    /// before stands.
    #[tokio::test]
    async fn a_cloud_models_window_is_its_own_maximum_as_show_names_it() {
        use wiremock::matchers::body_json;
        let ids = ["glm-5.4:cloud", "deepseek-v4.1-flash:1214-cloud", "m:cloud"];
        let server = ollama_server(&ids, ResponseTemplate::new(200).set_body_json(serde_json::json!({"models": []}))).await;
        // As Ollama 0.40.25 answers for the two: an architecture's name, and an empty one.
        let show = |architecture: &str, tokens: u64| {
            let mut info = serde_json::Map::new();
            info.insert("general.architecture".into(), serde_json::json!(architecture));
            info.insert(format!("{architecture}.context_length"), serde_json::json!(tokens));
            info.insert(format!("{architecture}.embedding_length"), serde_json::json!(4096));
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"details": {"format": "", "family": architecture}, "model_info": info}))
        };
        for (model, answer) in [("glm-5.4:cloud", show("", 1_048_576)), ("deepseek-v4.1-flash:1214-cloud", show("deepseek_v41", 524_288))] {
            Mock::given(method("POST")).and(path("/api/show")).and(body_json(serde_json::json!({"model": model}))).respond_with(answer).mount(&server).await;
        }
        let uri = server.uri();
        for (model, tokens) in [("glm-5.4:cloud", 1_048_576), ("deepseek-v4.1-flash:1214-cloud", 524_288)] {
            let p = probe(Some(&target(ProviderKind::Ollama, model, &uri))).await;
            assert!(p.healthy() && p.error.is_none(), "{p:?}");
            assert_eq!(p.context_window.as_ref().and_then(ContextWindow::tokens), Some(tokens), "{model}: {p:?}");
            assert_eq!(p.context_window.as_ref().map(ContextWindow::summary), Some(format!("context window {tokens} tokens, the model's maximum")), "{model}");
        }
        // A server that says nothing of the model: no reading, and the one before is kept.
        let mut unsaid = probe(Some(&target(ProviderKind::Ollama, "m:cloud", &uri))).await;
        assert!(unsaid.healthy() && unsaid.context_window.is_none(), "{unsaid:?}");
        let mut before = unsaid.clone();
        before.context_window = Some(ContextWindow::ModelMaximum { tokens: Some(262_144), seen_at: Utc::now() });
        carry_context_window(Some(&before), &mut unsaid);
        assert_eq!(unsaid.context_window.as_ref().and_then(ContextWindow::tokens), Some(262_144));
        assert!(ps_requests(&server).await.is_empty(), "what is loaded on the machine says nothing of a cloud model");
    }

    /// What `/api/show` says of a model, read for its own context length.
    #[test]
    fn the_models_maximum_is_the_context_length_of_its_architecture() {
        let info = |pairs: serde_json::Value| pairs.as_object().unwrap().clone();
        // As an MLX build answers, and as a GGUF build does.
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "qwen4_moe", "general.parameter_count": 1, "qwen4_moe.block_count": 40, "qwen4_moe.context_length": 1_048_576, "qwen4_moe.embedding_length": 2560}))), Some(1_048_576));
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "qwen35", "qwen35.context_length": 262_144, "qwen35.embedding_length": 2560, "tokenizer.ggml.tokens": []}))), Some(262_144));
        // The architecture's own, where another key ends the same way.
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "a", "a.context_length": 8192, "vision.context_length": 577}))), Some(8192));
        // No architecture named, or another than the key's: another component's figure is not the model's.
        // A cloud model whose architecture Ollama leaves empty: the key's prefix is as empty.
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "", ".context_length": 1_048_576, "vision.context_length": 577}))), Some(1_048_576));
        assert_eq!(models_maximum(&info(serde_json::json!({"b.context_length": 4096}))), None);
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "a", "b.context_length": 4096}))), None);
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": 7, "7.context_length": 4096}))), None);
        // No such key, zero, or no number: no figure.
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "a"}))), None);
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "a", "a.context_length": 0}))), None);
        assert_eq!(models_maximum(&info(serde_json::json!({"general.architecture": "a", "a.context_length": "long"}))), None);
        assert_eq!(models_maximum(&serde_json::Map::new()), None);
        // An answer without the field reads as an empty one.
        assert!(serde_json::from_str::<ShowAnswer>(r#"{"details": {"format": "gguf"}}"#).unwrap().model_info.is_empty());
    }

    /// A probe that reads a window a server reported of a model it loaded,
    /// or a provider's API of its model, is the word on that model's window
    /// from there on. One that reads an MLX build's maximum from the
    /// model's metadata is not: what the server stated when it refused a
    /// request stands before it.
    #[test]
    fn a_window_read_from_a_models_metadata_retires_no_window_its_server_stated() {
        let now = Utc::now();
        for reported in [
            ContextWindow::Window { tokens: 65536, below_floor: false, seen_at: now },
            ContextWindow::Loaded { tokens: 8192, seen_at: now },
            ContextWindow::ModelsOwn { tokens: 1_000_000, seen_at: now },
        ] {
            assert!(retires_a_stated_window(&reported), "{reported:?}");
        }
        for not in [
            ContextWindow::ModelMaximum { tokens: Some(1_048_576), seen_at: now },
            ContextWindow::ModelMaximum { tokens: None, seen_at: now },
            ContextWindow::Unavailable { reason: "HTTP 404 from /api/ps".into() },
        ] {
            assert!(!retires_a_stated_window(&not), "{not:?}");
        }
    }

    #[tokio::test]
    async fn a_server_that_does_not_report_the_window_reads_as_unavailable() {
        let probe_of = |server: &MockServer| {
            let t = target(ProviderKind::Ollama, "m:7b", &server.uri());
            async move { probe(Some(&t)).await }
        };

        // No /api/ps (a server behind the preset that is not Ollama).
        let server = ollama_server(&["m:7b"], ResponseTemplate::new(404)).await;
        let p = probe_of(&server).await;
        match &p.context_window {
            Some(ContextWindow::Unavailable { reason }) => assert!(reason.contains("404"), "{reason}"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert!(p.healthy() && p.error.is_none(), "{p:?}");

        // An Ollama too old to send the window.
        let ps = ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"models": [{"name": "m:7b", "model": "m:7b"}]}));
        let p = probe_of(&ollama_server(&["m:7b"], ps).await).await;
        assert!(matches!(p.context_window, Some(ContextWindow::Unavailable { .. })), "{p:?}");

        // Too old to send the runner: the weight format decides.
        let ps = ResponseTemplate::new(200).set_body_json(serde_json::json!({"models": [
            {"name": "m:7b", "model": "m:7b", "context_length": 4096, "details": {"format": "safetensors"}}
        ]}));
        let p = probe_of(&ollama_server(&["m:7b"], ps).await).await;
        assert!(matches!(p.context_window, Some(ContextWindow::ModelMaximum { .. })), "{p:?}");
        let ps = ResponseTemplate::new(200).set_body_json(serde_json::json!({"models": [
            {"name": "m:7b", "model": "m:7b", "context_length": 8192, "details": {"format": "gguf"}}
        ]}));
        let p = probe_of(&ollama_server(&["m:7b"], ps).await).await;
        assert!(
            matches!(p.context_window, Some(ContextWindow::Window { tokens: 8192, .. })),
            "{p:?}"
        );

        // A 200 that is not the list is not "nothing loaded".
        let ps = ResponseTemplate::new(200).set_body_json(serde_json::json!({}));
        let p = probe_of(&ollama_server(&["m:7b"], ps).await).await;
        assert!(matches!(p.context_window, Some(ContextWindow::Unavailable { .. })), "{p:?}");

        // A server error is transient: no reading, so a held one is kept.
        let p = probe_of(&ollama_server(&["m:7b"], ResponseTemplate::new(500)).await).await;
        assert!(p.healthy() && p.context_window.is_none(), "{p:?}");
    }

    #[test]
    fn the_window_reading_is_kept_while_the_model_is_unloaded() {
        let seen = ollama("gemma4:12b", window(4096));

        let mut unloaded = ollama("gemma4:12b", None);
        carry_context_window(Some(&seen), &mut unloaded);
        assert_eq!(unloaded.context_window, seen.context_window);
        assert!(transition_events(Some(&seen), &unloaded).is_empty());

        // A fresh reading wins.
        let mut fresh = ollama("gemma4:12b", window(65536));
        carry_context_window(Some(&seen), &mut fresh);
        assert!(matches!(
            fresh.context_window,
            Some(ContextWindow::Window { tokens: 65536, .. })
        ));

        // An MLX build's maximum is kept while it is unloaded, and where a probe that finds it
        // loaded could not ask for it; an answer that names one replaces it, and another model's
        // is not taken.
        let mlx = |model: &str, tokens: Option<u64>| ollama(model, Some(ContextWindow::ModelMaximum { tokens, seen_at: Utc::now() }));
        let known = mlx("gemma4:12b-mlx", Some(262_144));
        let mut unloaded = ollama("gemma4:12b-mlx", None);
        carry_context_window(Some(&known), &mut unloaded);
        assert!(matches!(unloaded.context_window, Some(ContextWindow::ModelMaximum { tokens: Some(262_144), .. })), "{unloaded:?}");
        let mut unasked = mlx("gemma4:12b-mlx", None);
        carry_context_window(Some(&known), &mut unasked);
        assert!(matches!(unasked.context_window, Some(ContextWindow::ModelMaximum { tokens: Some(262_144), .. })), "{unasked:?}");
        assert!(transition_events(Some(&known), &unasked).is_empty());
        let mut named_again = mlx("gemma4:12b-mlx", Some(131_072));
        carry_context_window(Some(&known), &mut named_again);
        assert!(matches!(named_again.context_window, Some(ContextWindow::ModelMaximum { tokens: Some(131_072), .. })), "{named_again:?}");
        for before in [Some(mlx("qwen4:35b-a3b-nvfp4", Some(1_048_576))), Some(mlx("gemma4:12b-mlx", None)), Some(ollama("gemma4:12b-mlx", window(65536))), Some(ollama("gemma4:12b-mlx", None)), None] {
            let mut unasked = mlx("gemma4:12b-mlx", None);
            carry_context_window(before.as_ref(), &mut unasked);
            assert!(matches!(unasked.context_window, Some(ContextWindow::ModelMaximum { tokens: None, .. })), "{before:?}: {unasked:?}");
        }

        // Another model, or no configured provider before, carries nothing.
        let mut other = ollama("qwen3.8:27b", None);
        carry_context_window(Some(&seen), &mut other);
        assert!(other.context_window.is_none());
        let mut first = ollama("gemma4:12b", None);
        carry_context_window(Some(&ProviderProbe::unconfigured()), &mut first);
        assert!(first.context_window.is_none());
        carry_context_window(None, &mut first);
        assert!(first.context_window.is_none());
    }

    #[test]
    fn a_short_window_is_announced_once_and_its_fix_once() {
        let tools = tool_list_tokens();
        assert!(tools > 4096 && tools <= 60_000, "tool list ≈ {tools} tokens");
        let m = "gemma4:12b";

        // First sight of a window the tool list does not fit: Critical.
        for prev in [None, Some(ollama(m, None))] {
            let n = transition_events(prev.as_ref(), &ollama(m, window(4096)));
            assert_eq!(n.len(), 1);
            assert!(matches!(n[0].priority, Priority::Critical));
            for needle in ["gemma4:12b", "4096 tokens", "OLLAMA_CONTEXT_LENGTH", "64000", "so no turn fits it", "Ollama 0.40.25 refuses each one"] {
                assert!(n[0].message.contains(needle), "{needle}: {}", n[0].message);
            }
        }
        // Short, but it holds the tools: Normal.
        let n = transition_events(None, &ollama(m, window(60_000)));
        assert_eq!(n.len(), 1);
        assert!(matches!(n[0].priority, Priority::Normal));
        for needle in ["60000 tokens", "Ollama drops the oldest messages with no error", "refuses what does not fit even then"] {
            assert!(n[0].message.contains(needle), "{needle}: {}", n[0].message);
        }

        // Unchanged: silent. Fixed: one Normal.
        assert!(transition_events(Some(&ollama(m, window(4096))), &ollama(m, window(4096))).is_empty());
        let n = transition_events(Some(&ollama(m, window(4096))), &ollama(m, window(65536)));
        assert_eq!(n.len(), 1);
        assert!(matches!(n[0].priority, Priority::Normal));
        assert!(
            n[0].message.contains("now runs gemma4:12b with a context window of 65536 tokens"),
            "{}",
            n[0].message
        );

        // A window at the floor, an MLX build and an unreported window are silent.
        let mlx = Some(ContextWindow::ModelMaximum { tokens: None, seen_at: Utc::now() });
        let unreported = Some(ContextWindow::Unavailable { reason: "HTTP 404 from /api/ps".into() });
        for w in [window(65536), mlx.clone(), unreported.clone()] {
            assert!(transition_events(None, &ollama(m, w.clone())).is_empty(), "{w:?}");
            assert!(transition_events(Some(&ollama(m, None)), &ollama(m, w.clone())).is_empty(), "{w:?}");
        }
        // Another model resets the comparison.
        assert_eq!(
            transition_events(Some(&ollama("qwen3.8:27b", window(4096))), &ollama(m, window(4096))).len(),
            1
        );

        // The summary line says it; the endpoint state does not change.
        let short = ollama(m, window(4096));
        assert!(
            short
                .summary_line()
                .contains("context window 4096 tokens, under 64000: Ollama trims without an error, or refuses"),
            "{}",
            short.summary_line()
        );
        assert_eq!(short.state(), "up");
        assert!(short.healthy());
        let fine = ollama(m, window(65536)).summary_line();
        assert!(fine.contains("context window 65536 tokens") && !fine.contains("under"), "{fine}");
        assert!(ollama(m, mlx.clone()).summary_line().contains("context window: the model's maximum"));
        assert!(
            ollama(m, unreported)
                .summary_line()
                .contains("context window not reported (HTTP 404 from /api/ps)")
        );

        // `/status` and `system_status` carry it as `provider.context_window`.
        let status = |p: ProviderProbe| serde_json::to_value(crate::tools::ProviderStatus::from(p)).unwrap();
        let v = status(short);
        assert_eq!(v["context_window"]["state"], "window");
        assert_eq!(v["context_window"]["tokens"], 4096);
        assert_eq!(v["context_window"]["below_floor"], true);
        let v = status(ollama(m, mlx));
        assert_eq!(v["context_window"]["state"], "model_maximum");
        assert!(v["context_window"].get("tokens").is_none(), "no figure where the server named none: {v}");
        let v = status(ollama(m, Some(ContextWindow::ModelMaximum { tokens: Some(1_048_576), seen_at: Utc::now() })));
        assert_eq!((v["context_window"]["state"].as_str(), v["context_window"]["tokens"].as_u64()), (Some("model_maximum"), Some(1_048_576)));
        assert!(status(ollama(m, None)).get("context_window").is_none());
    }

    #[test]
    fn cloud_tags_are_recognized() {
        for cloud in ["glm-5.4:cloud", "gpt-oss:120b-cloud", "deepseek-v4-pro:cloud"] {
            assert!(is_cloud_model(cloud), "{cloud}");
        }
        for local in ["cloudy:7b", "gemma4:12b-mlx", "qwen3.8:27b", "cloud"] {
            assert!(!is_cloud_model(local), "{local}");
        }
    }
}
