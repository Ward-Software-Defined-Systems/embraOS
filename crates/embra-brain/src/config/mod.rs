use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tonic::Status;
use tracing::info;

use crate::db::WardsonDbClient;
use crate::provider::anthropic::AnthropicProvider;
use crate::provider::gemini::GeminiProvider;
use crate::provider::openai_compat::OpenAiCompatPreset;
use crate::provider::{LlmProvider, ProviderKind, ValidationResult, Wire};
use embra_common::proto::brain::*;

/// The phase the running build belongs to: the pre-release part of the
/// workspace version (`phase2` of `0.24.0-phase2`), which cargo hands the
/// compiler. It is what `SystemConfig::deployment_mode` says. A version
/// without that part would leave it empty; the guard
/// `the_deployment_mode_is_the_phase_the_build_is_versioned_with` is where
/// that gets decided.
pub(crate) const DEPLOYMENT_MODE: &str = env!("CARGO_PKG_VERSION_PRE");

/// No `Default`, on purpose: a new field is written at every place a
/// config is constructed, where the compiler asks for it. A field that old
/// stored configs lack is optional and carries a serde default; that needs
/// no schema version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemConfig {
    pub name: String,
    pub api_key: String,
    pub timezone: String,
    /// The phase of the build the config is running under
    /// (`DEPLOYMENT_MODE`). No code reads it; a reader of the stored
    /// document does (`get config.system config`). Kept on the running
    /// build the way `version` is, on load, on save and at every boot:
    /// it was a literal written at the first boot, and the document of
    /// every instance said `phase1` whatever build ran.
    pub deployment_mode: String,
    pub created_at: String,
    /// The embraOS build the config is running under
    /// (`CARGO_PKG_VERSION`, e.g. `0.19.0-phase1`). Refreshed to the running
    /// build on load and on save (F-7), so the stored doc never lags the
    /// binary. Not the build that first created the DATA: `created_at`
    /// carries the origin, and `system_status`/`GetSoulStatus` report the
    /// same live `env!` string.
    pub version: String,
    #[serde(default)]
    pub github_token: Option<String>,
    // Knowledge graph configuration (Sprint 2, schema v5)
    #[serde(default = "default_kg_temporal_window")]
    pub kg_temporal_window_secs: u64,
    #[serde(default = "default_kg_max_depth")]
    pub kg_max_traversal_depth: u32,
    #[serde(default = "default_kg_depth_ceiling")]
    pub kg_traversal_depth_ceiling: u32,
    #[serde(default = "default_kg_candidate_limit")]
    pub kg_edge_candidate_limit: u32,
    /// Per-hop edge fetch window for graph traversal (FIX-7, locked D3).
    /// Ranked `weight desc, created_at desc` so saturation prunes the
    /// weakest/oldest edges: at the defaults a dense node has more automatic
    /// edges than this window holds.
    #[serde(default = "default_kg_traversal_edge_limit")]
    pub kg_traversal_edge_limit: u32,
    /// BFS node budget for graph traversal (FIX-7, locked D3). Inert at
    /// current node counts; bounds dense-graph BFS cost below the depth
    /// ceiling. Budget hit → warn + `TraversalResult.truncated`.
    #[serde(default = "default_kg_traversal_node_budget")]
    pub kg_traversal_node_budget: u32,
    /// Active LLM provider — `"anthropic"` or `"gemini"` (Sprint 4
    /// schema v9). Missing on pre-v9 docs; defaults to anthropic for
    /// backward compatibility.
    #[serde(default = "default_api_provider")]
    pub api_provider: String,
    /// The Gemini chat model: the alias `/model` stores
    /// (`"gemini-3.1-pro"`, `"gemini-4-carbon"`), which the brain's
    /// resolver maps to the API id. `None` means the default,
    /// `gemini-3.1-pro-preview`. Any other value is sent as typed, such
    /// as `gemini-3.1-pro-preview-customtools` (spec D8) when the
    /// standard model ignores custom tools in favor of bash invocations.
    /// The brain also honors the `EMBRA_GEMINI_MODEL` env var, which
    /// takes precedence over this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_model: Option<String>,
    /// Active Anthropic model alias (`"opus-5.6"`, `"opus-5.5"`, `"opus-5"`, `"opus-4.8"`,
    /// `"fable-5.2"`, `"fable-5.1"`, `"fable-5"`; the legacy persisted `"opus-4.7"` keeps
    /// resolving). `None`
    /// (additive default) means the provider's
    /// `DEFAULT_MODEL` (`claude-opus-5`). The brain also honors the
    /// `EMBRA_ANTHROPIC_MODEL` env var, which takes precedence. Settable
    /// at runtime via `/model`; the request shape (adaptive thinking,
    /// tunable `effort`) is identical across supported models, so this
    /// only swaps the API `model` id. Serde-additive `Option` — no schema
    /// bump (same precedent as `gemini_model` / `max_tool_iterations` /
    /// `show_reasoning`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_model: Option<String>,
    /// Anthropic `output_config.effort` level (`"low"|"medium"|"high"|
    /// "xhigh"|"max"`). `None` (additive default) means `"max"`. The brain
    /// also honors the `EMBRA_ANTHROPIC_EFFORT` env var, which takes
    /// precedence. Settable at runtime via `/effort`; invalid values fall
    /// through to the default at the read site. Serde-additive `Option` —
    /// no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_effort: Option<String>,
    /// Gemini reasoning posture, stored on the canonical embraOS effort
    /// ladder (`"low"|"medium"|"high"|"xhigh"|"max"`) and mapped to
    /// `thinkingLevel` at send time (`xhigh`/`max` clamp to `high`, the
    /// ceiling of both Gemini models). `None` = `"high"`, byte-identical to before the
    /// knob existed. Env `EMBRA_GEMINI_EFFORT` takes precedence. Settable
    /// via `/effort` while Gemini is active. Serde-additive — no schema
    /// bump; one more field on every `SystemConfig` literal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_effort: Option<String>,
    /// The OpenAI model's API id (`"gpt-6.3-astra"`, the one OpenAI model
    /// offered). `None` means that default. The brain also honors the
    /// `EMBRA_OPENAI_MODEL` env var, which takes precedence. Serde-additive
    /// `Option`: no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_model: Option<String>,
    /// OpenAI `reasoning.effort` (`"low"|"medium"|"high"|"xhigh"|"max"`,
    /// every one of Astra's levels), sent as stored. `None` means `"max"`,
    /// the top of the model's levels. Env `EMBRA_OPENAI_EFFORT` takes
    /// precedence. Settable via `/effort` while OpenAI is active.
    /// Serde-additive: no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_effort: Option<String>,
    /// Image-generation backend for the `image_generate` tool (media wave
    /// part 2). `None` (additive default) = Gemini when a Gemini key is
    /// resolvable, else unconfigured. Only `"gemini"` is valid today —
    /// deliberately a string + a small enum in `provider::image`, NOT an
    /// arm on `ProviderKind` (that enum drives LLM construction and
    /// session-compat checks). Set via `/image-provider gemini`.
    /// Serde-additive `Option` — no schema bump.
    /// Local embedding kill switch (KG-02). `None` = enabled — a boot with
    /// the model present should just work. Serde-additive: no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_enabled: Option<bool>,

    /// Embedding model directory name under the model roots. `None` = the
    /// kind's default (`bge-small-en-v1.5`). Serde-additive: no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_provider: Option<String>,
    /// Image-generation model id. `None` = the backend's default
    /// (`provider::image::DEFAULT_GEMINI_IMAGE_MODEL`), so an instance that
    /// never picked one follows the default when it moves. Allowlisted in
    /// `provider::image`; set via `/image-provider model <id>`.
    /// Serde-additive `Option`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_model: Option<String>,
    /// Per-host git tokens (host → PAT) for self-hosted git servers
    /// (GitLab/Gitea over HTTPS). Injected by the git tools as
    /// `url.https://oauth2:<token>@<host>/.insteadOf` rewrites — the
    /// github.com flow stays on `github_token` above. Set via
    /// `/git-token <host> <token>`. WardSONDB-only (no STATE file /
    /// env fallback: resolution happens at tool time when the DB is
    /// always up). `BTreeMap` for deterministic injection order.
    /// Serde-additive `Option` — no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tokens: Option<std::collections::BTreeMap<String, String>>,
    /// Per-host credentials the Guardian request guard adds to an outbound
    /// `http_request` whose host matches: host → header name → value. Set
    /// via `/guardian secret <host> <header> <value>`. The model never
    /// carries one in a tool's input and no tool returns this document.
    /// WardSONDB-only, like `git_tokens`. Serde-additive — no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardian_secrets:
        Option<std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>>,
    /// Private hosts the Guardian egress guard may reach: the operator's
    /// allowlist, a name (with its subdomains) or an IPv4 address. Loopback
    /// is refused whatever stands here. Set via `/guardian egress allow`.
    /// Serde-additive — no schema bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardian_private_hosts: Option<Vec<String>>,
    /// Per-provider API keys (Sprint 4 schema v10, spec D2). The
    /// legacy `api_key` field above mirrors whichever of these is
    /// active so existing read paths keep working; new writes
    /// populate both. `/provider --setup <kind>` sets one of these
    /// without touching `api_provider`, letting an operator stash a
    /// key for later use without switching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_api_key: Option<String>,
    /// OpenAI's key. Unlike the two above it is never mirrored into the
    /// legacy `api_key`: a release from before OpenAI, booted after a
    /// rollback, reads that field as Anthropic's key and would send it
    /// there ([`legacy_mirror_of`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_api_key: Option<String>,
    /// Maximum tool-use iterations per user turn. Read fresh each turn
    /// at the loop driver's `loaded_config` site; falls back to
    /// `DEFAULT_MAX_TOOL_ITERATIONS` (100) when unset. Settable at
    /// runtime via `/iter-cap`. Clamped to 1..=1000 at the read site
    /// so a hand-edited bogus value can't break the loop driver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_iterations: Option<usize>,
    /// Whether to stream live reasoning / chain-of-thought to the
    /// expression panel. `None` (the additive default) and `Some(true)`
    /// both mean *show*; `Some(false)` suppresses panel reasoning and
    /// strips the request-body opt-ins (Anthropic `display: omitted`,
    /// Gemini `includeThoughts: false`) so providers don't spend
    /// tokens on summaries the operator won't see. Toggleable at
    /// runtime via `/show-reasoning`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_reasoning: Option<bool>,
    /// The provider gateway: WSDS Local AI Gateway's unified listener, set
    /// with `/local-ai-gateway`. While `enabled`, every provider request is built on
    /// `"{url}/<prefix>"` (`provider::gateway::base_for`); `/local-ai-gateway off`
    /// keeps the URL for `/local-ai-gateway on`. Serde-additive `Option` — no schema
    /// bump; one more field on every `SystemConfig` literal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_gateway: Option<ProviderGateway>,
    /// OpenAI-compat preset configuration (Sprint 5 schema v11).
    /// Holds endpoint URL and selected model id per preset; bearer
    /// tokens are NOT here (STATE-only per Locked Decision #8).
    /// Empty strings on individual fields signal unconfigured; the
    /// presence of either preset's pair is unrelated to which provider
    /// is active (`api_provider`).
    #[serde(default)]
    pub openai_compat: OpenAiCompatConfig,
    /// The swarm's settings of this instance (embraOS-Epoch-Swarm,
    /// experimental; `/swarm tools`, `/swarm judge`, `/swarm bound`): each
    /// is the operator's, and unset until set. Serde-additive `Option`: no
    /// schema bump; one more field on every `SystemConfig` literal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm: Option<crate::swarm::SwarmSettings>,
    /// The name of an identity graph that is being imported, from ahead of
    /// its seal until it is `name` (`identity_graph::project::note_the_name`):
    /// a start takes it where the console did not get to that behind its
    /// seal. Serde-additive `Option`, as the ones above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_with_the_seal: Option<String>,
}

impl SystemConfig {
    /// The defaults, with a key and a timezone: what a test builds a
    /// configuration from, and what the cron tick reads the timezone of
    /// when the stored one does not read. No turn runs on it: it names
    /// Anthropic whatever provider the key is of ([`stored_config`]). No
    /// `Default` is derived, so a new field is still named here and at
    /// every other construction (#38).
    pub fn boot_fallback(api_key: String, timezone: String) -> Self {
        SystemConfig {
            name: "Embra".to_string(),
            api_key,
            timezone,
            deployment_mode: DEPLOYMENT_MODE.into(),
            created_at: String::new(),
            version: env!("CARGO_PKG_VERSION").into(),
            github_token: None,
            kg_temporal_window_secs: 1800,
            kg_max_traversal_depth: 3,
            kg_traversal_depth_ceiling: 5,
            kg_edge_candidate_limit: 50,
            kg_traversal_edge_limit: 500,
            kg_traversal_node_budget: 1000,
            api_provider: "anthropic".to_string(),
            gemini_model: None,
            anthropic_model: None,
            anthropic_effort: None,
            gemini_effort: None,
            openai_model: None,
            openai_effort: None,
            embedding_enabled: None,
            embedding_model: None,
            image_provider: None,
            image_model: None,
            git_tokens: None,
            guardian_secrets: None,
            guardian_private_hosts: None,
            anthropic_api_key: None,
            gemini_api_key: None,
            openai_api_key: None,
            max_tool_iterations: None,
            show_reasoning: None,
            provider_gateway: None,
            openai_compat: OpenAiCompatConfig::default(),
            swarm: None,
            name_with_the_seal: None,
        }
    }

    /// The one way to name the instance, and the name it had: a name that
    /// waited for its seal (`name_with_the_seal`) is settled by it, or the
    /// next start would put it over this one.
    pub fn is_called(&mut self, name: String) -> String {
        self.name_with_the_seal = None;
        std::mem::replace(&mut self.name, name)
    }

    /// Effective `show_reasoning` decision: default-on when unset,
    /// otherwise honor the operator's explicit setting. Mirrors the
    /// `max_tool_iterations` precedent.
    pub fn show_reasoning(&self) -> bool {
        self.show_reasoning.unwrap_or(true)
    }
}

/// The provider gateway stored in [`SystemConfig::provider_gateway`]: the
/// URL of WSDS Local AI Gateway's unified listener and whether requests go
/// through it. `enabled` defaults to off, so a document that carries only
/// the URL reads as stored and off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderGateway {
    pub url: String,
    #[serde(default)]
    pub enabled: bool,
}

/// Per-preset OpenAI-compat config. Endpoint and model name only;
/// bearers live in STATE files at `/embra/state/bearer_<preset>` and
/// are sourced from env vars at brain startup (Stage 5).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenAiCompatConfig {
    #[serde(default)]
    pub ollama_endpoint: String,
    #[serde(default)]
    pub ollama_model: String,
    #[serde(default)]
    pub lm_studio_endpoint: String,
    #[serde(default)]
    pub lm_studio_model: String,
    /// Operator `reasoning_effort` override per preset (`/effort` while
    /// that preset is active), sent VERBATIM — the accepted set belongs
    /// to the model (Qwen3.8: low|medium|xhigh; gpt-oss: low|medium|high;
    /// the four Ollama Cloud models: low|high|max) and the server
    /// validates. `None` = the per-model auto-map
    /// (`reasoning_effort_for_model`). Serde-additive `Option`s — the four
    /// String fields above stay plain `default` so persisted docs keep
    /// their shape. Since levels are kept per model (below), these hold
    /// only a level stored before that, or before any model was chosen:
    /// it applies to the model in use until a switch files it under that
    /// model ([`Self::set_model`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lm_studio_effort: Option<String>,
    /// The `/effort` level per model, keyed by the model id as configured.
    /// A switch never carries a level to a model that may not list it, and
    /// switching back brings each model's own level back; a model without
    /// an entry gets the auto-map. Serde-additive, absent when empty.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub ollama_effort_by_model: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub lm_studio_effort_by_model: std::collections::BTreeMap<String, String>,
    /// The model wait the operator set (`/model-wait`), in minutes, for
    /// both presets: how long a call waits while the model server sends
    /// nothing. `None` is the default
    /// (`provider::openai_compat::DEFAULT_MODEL_WAIT_MINUTES`).
    /// Serde-additive, absent when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_wait_minutes: Option<u64>,
    /// The native model in use (experimental): an id of the catalogue
    /// (`embra_boot::native_model`), empty while none is chosen. It has no
    /// endpoint to store: its server is on this machine. Serde-additive,
    /// absent when empty, as the two maps below are.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub native_model: String,
    /// The `/effort` level per native model.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub native_effort_by_model: std::collections::BTreeMap<String, String>,
    /// The context window per native model (`/native context`); a model
    /// without an entry gets its default.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub native_context_by_model: std::collections::BTreeMap<String, u32>,
}

impl OpenAiCompatConfig {
    /// The model wait in force: the one the operator set, else the default.
    /// A stored 0 reads as unset: it would end every request before the
    /// server could answer, and `/model-wait` never writes one.
    pub fn model_wait(&self) -> std::time::Duration {
        let minutes = self
            .model_wait_minutes
            .filter(|minutes| *minutes > 0)
            .unwrap_or(crate::provider::openai_compat::DEFAULT_MODEL_WAIT_MINUTES);
        std::time::Duration::from_secs(minutes.saturating_mul(60))
    }

    /// The native model kept loaded (experimental), when this release's
    /// catalogue knows it; `None` while none is, and for a stored id it
    /// does not know.
    pub fn chosen_native_model(&self) -> Option<&'static embra_boot::native_model::NativeModel> {
        embra_boot::native_model::by_id(&self.native_model)
    }

    /// The stored native model where this release's catalogue does not have
    /// it: the release that stored it had, one before this or the one in the
    /// other slot. Nothing is loaded for it, and nothing is said of it but
    /// that (`native_model::not_of_this_release`).
    pub fn native_model_of_another_release(&self) -> Option<&str> {
        (!self.native_model.is_empty() && self.chosen_native_model().is_none()).then_some(self.native_model.as_str())
    }

    /// The context window a native model is loaded with: the operator's
    /// for it (`/native context`), else the model's default. A stored one
    /// the model cannot be given is its default too.
    pub fn native_context(&self, model: &embra_boot::native_model::NativeModel) -> u32 {
        self.native_context_by_model
            .get(model.id)
            .and_then(|stored| model.context_ok(*stored).ok())
            .unwrap_or(model.default_context)
    }

    /// The stored endpoint and model of a preset as they are; either may be
    /// empty. [`Self::for_preset_routed`] is the rule for whether the preset
    /// can answer.
    pub fn fields(
        &self,
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
    ) -> (&str, &str) {
        use crate::provider::openai_compat::OpenAiCompatPreset;
        match preset {
            OpenAiCompatPreset::Ollama => (&self.ollama_endpoint, &self.ollama_model),
            OpenAiCompatPreset::LmStudio => (&self.lm_studio_endpoint, &self.lm_studio_model),
            OpenAiCompatPreset::Native => (embra_boot::native_model::BASE_URL, &self.native_model),
        }
    }

    /// Store a preset's endpoint. A native model has none to store.
    pub fn set_endpoint(&mut self, preset: crate::provider::openai_compat::OpenAiCompatPreset, endpoint: &str) {
        use crate::provider::openai_compat::OpenAiCompatPreset;
        match preset {
            OpenAiCompatPreset::Ollama => self.ollama_endpoint = endpoint.to_string(),
            OpenAiCompatPreset::LmStudio => self.lm_studio_endpoint = endpoint.to_string(),
            OpenAiCompatPreset::Native => {}
        }
    }

    /// Whether a preset can answer, and on what base. The model must be
    /// stored. The base is the provider gateway's prefixed URL while the
    /// gateway is on, else the stored endpoint, which is blank for a preset
    /// set up through the gateway with no direct path (`none` at the
    /// endpoint step): such a preset is refused while the gateway is off or
    /// gone, and the error names the ways out.
    pub fn for_preset_routed(
        &self,
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
        gateway: Option<&ProviderGateway>,
    ) -> Result<(String, &str), PresetNotReady> {
        let (endpoint, model) = self.fields(preset);
        if model.is_empty() {
            return Err(PresetNotReady::NoModel(preset));
        }
        let base = crate::provider::gateway::base_for(gateway, preset.as_kind(), endpoint);
        if base.trim().is_empty() {
            return Err(PresetNotReady::NoDirectEndpoint {
                preset,
                gateway_stored: gateway.is_some(),
            });
        }
        Ok((base, model))
    }

    /// The presets set up through the gateway with no direct endpoint: a
    /// model stored, the endpoint blank.
    pub fn gateway_only_presets(&self) -> Vec<crate::provider::openai_compat::OpenAiCompatPreset> {
        use crate::provider::openai_compat::OpenAiCompatPreset;
        OpenAiCompatPreset::ALL
            .into_iter()
            .filter(|p| {
                let (endpoint, model) = self.fields(*p);
                endpoint.is_empty() && !model.is_empty()
            })
            .collect()
    }

    /// The operator's stored effort override for the preset's active
    /// model, if any: its own entry, else a level stored the old way.
    pub fn effort_for_preset(
        &self,
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
    ) -> Option<&str> {
        use crate::provider::openai_compat::OpenAiCompatPreset;
        let (model, legacy, by_model) = match preset {
            OpenAiCompatPreset::Ollama => {
                (&self.ollama_model, self.ollama_effort.as_ref(), &self.ollama_effort_by_model)
            }
            OpenAiCompatPreset::LmStudio => {
                (&self.lm_studio_model, self.lm_studio_effort.as_ref(), &self.lm_studio_effort_by_model)
            }
            // A native model never had a level stored the old way.
            OpenAiCompatPreset::Native => (&self.native_model, None, &self.native_effort_by_model),
        };
        by_model.get(model).or(legacy).map(String::as_str)
    }

    /// Store (`Some`) or clear (`None`) the `/effort` level of the
    /// preset's active model. A level stored the old way belonged to that
    /// model and goes. With no model chosen yet the level is kept the old
    /// way, for the first model chosen.
    pub fn set_effort(
        &mut self,
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
        level: Option<String>,
    ) {
        let (model, legacy, by_model) = self.effort_parts(preset);
        if model.is_empty() {
            if let Some(legacy) = legacy {
                *legacy = level;
            }
            return;
        }
        if let Some(legacy) = legacy {
            *legacy = None;
        }
        match level {
            Some(level) => {
                by_model.insert(model.clone(), level);
            }
            None => {
                by_model.remove(model.as_str());
            }
        }
    }

    /// Point the preset at `new_model`. A level stored the old way belonged
    /// to the model in use until now and is filed under it, so the new
    /// model starts at its own level, or its auto-map.
    pub fn set_model(
        &mut self,
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
        new_model: &str,
    ) {
        let (model, legacy, by_model) = self.effort_parts(preset);
        if !model.is_empty()
            && let Some(level) = legacy.and_then(Option::take)
        {
            by_model.entry(model.clone()).or_insert(level);
        }
        *model = new_model.to_string();
    }

    /// The preset's model, its old single level (the two server presets
    /// have one) and its per-model levels.
    fn effort_parts(
        &mut self,
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
    ) -> (&mut String, Option<&mut Option<String>>, &mut std::collections::BTreeMap<String, String>) {
        use crate::provider::openai_compat::OpenAiCompatPreset;
        match preset {
            OpenAiCompatPreset::Ollama => {
                (&mut self.ollama_model, Some(&mut self.ollama_effort), &mut self.ollama_effort_by_model)
            }
            OpenAiCompatPreset::LmStudio => (
                &mut self.lm_studio_model,
                Some(&mut self.lm_studio_effort),
                &mut self.lm_studio_effort_by_model,
            ),
            OpenAiCompatPreset::Native => (&mut self.native_model, None, &mut self.native_effort_by_model),
        }
    }
}

/// Why a preset cannot answer now (`OpenAiCompatConfig::for_preset_routed`).
/// The `Display` names the way out: `/provider --setup <kind>` for a
/// missing model or a direct endpoint, `/local-ai-gateway on` or `<url>`
/// for a preset that answers through the gateway alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetNotReady {
    /// No model is stored.
    NoModel(crate::provider::openai_compat::OpenAiCompatPreset),
    /// A model is stored but no direct endpoint, and the gateway is off
    /// (`gateway_stored`) or no longer stored.
    NoDirectEndpoint {
        preset: crate::provider::openai_compat::OpenAiCompatPreset,
        gateway_stored: bool,
    },
}

impl std::fmt::Display for PresetNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PresetNotReady::NoModel(crate::provider::openai_compat::OpenAiCompatPreset::Native) => write!(
                f,
                "No native model is chosen. /native lists the models, and /native use <model> loads one (experimental)."
            ),
            PresetNotReady::NoModel(preset) => write!(
                f,
                "{} is not configured. /provider --setup {} sets its endpoint and model.",
                preset.label(),
                preset.as_kind().as_str()
            ),
            PresetNotReady::NoDirectEndpoint { preset, gateway_stored: true } => write!(
                f,
                "{} has no direct endpoint: it was set up through the provider gateway, which is \
                 off. /local-ai-gateway on routes it through the gateway again; /provider --setup {} \
                 stores a direct endpoint.",
                preset.label(),
                preset.as_kind().as_str()
            ),
            PresetNotReady::NoDirectEndpoint { preset, gateway_stored: false } => write!(
                f,
                "{} has no direct endpoint: it was set up through a provider gateway that is no \
                 longer stored. /local-ai-gateway <url> stores one again; /provider --setup {} \
                 stores a direct endpoint.",
                preset.label(),
                preset.as_kind().as_str()
            ),
        }
    }
}


/// Write a credential file to the STATE partition with mode `0600`
/// (read/write for owner only). Used for API keys and bearer tokens
/// per Locked Decision #8 — STATE files holding secrets must not be
/// world-readable, even on the otherwise-immutable embraOS rootfs.
///
/// Creates parent directories as needed. Writes content first, then
/// applies permissions. Returns the file's final mode on success for
/// caller-side telemetry / assertion in tests.
pub(crate) fn write_credential_state(path: &str, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = std::path::Path::new(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // A new file beside it, its owner's alone from the moment it is made,
    // renamed over the one before: no other user reads the secret at any
    // moment, and a descriptor another process opened on the file before,
    // while it had a wider mode, never sees it.
    let mut fresh = path.as_os_str().to_owned();
    fresh.push(".new");
    let fresh = std::path::PathBuf::from(fresh);
    let _ = std::fs::remove_file(&fresh);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&fresh)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&fresh, path)
}

/// A preset's bearer token as the operator set it, or none
/// ([`keep_credential`]; its error in words: [`bearer_not_kept`]).
pub(crate) fn keep_bearer(preset: crate::provider::openai_compat::OpenAiCompatPreset, token: Option<&str>) -> std::io::Result<()> {
    use crate::provider::openai_compat::{bearer_env_var, bearer_state_path};
    match bearer_state_path(preset).zip(bearer_env_var(preset)) {
        Some((path, name)) => keep_credential(path, name, token),
        // A native model's server takes the key embrad made for it.
        None => Ok(()),
    }
}

/// The GitHub token as the operator set it, or none. The stored
/// configuration has it too, and that one goes first
/// (`engineering::resolve_github_token`).
pub(crate) fn keep_github_token(token: Option<&str>) -> std::io::Result<()> {
    keep_credential("/embra/state/github_token", "GITHUB_TOKEN", token)
}

/// A credential that the brain is started with, as the operator set it, or
/// none: in its file on STATE, which embrad reads at each start of the brain,
/// and in the brain's own environment, which every call reads and the set of
/// stored secrets goes by. The environment follows whatever became of the
/// file, whose error this gives back.
fn keep_credential(path: &str, name: &str, token: Option<&str>) -> std::io::Result<()> {
    match token.filter(|token| !token.is_empty()) {
        Some(token) => {
            // SAFETY: other threads run by now. Rust's readers of the
            // environment take the lock this call holds. The C library's own
            // (the resolver's) reads beside it, and glibc frees no string and
            // no array of an environment once it was there. A token is one
            // word (`one_word`), so no NUL is in it.
            unsafe { std::env::set_var(name, token) };
            write_credential_state(path, token)
        }
        None => {
            // SAFETY: as above.
            unsafe { std::env::remove_var(name) };
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
}

/// What the operator is told when [`keep_bearer`] could not change the file.
pub(crate) fn bearer_not_kept(preset: crate::provider::openai_compat::OpenAiCompatPreset, set: bool, e: &std::io::Error) -> String {
    let again = format!("/provider --setup {}", preset.as_kind().as_str());
    if set {
        format!("The bearer token could not be written to STATE ({e}). It is used until the next restart, which goes by what STATE holds then; {again} stores it again.")
    } else {
        format!("The stored bearer token could not be removed from STATE ({e}). It is not used until the next restart, which reads it again; {again} removes it.")
    }
}

/// What the legacy `api_key` field (and its STATE file,
/// `/embra/state/api_key`) holds while `kind` leads: the provider's key for
/// Anthropic and Gemini, the two that field has always served, and nothing
/// for any other. A release from before a provider existed reads a stored
/// provider name it does not know as Anthropic, and takes that field (or,
/// through embrad, that file) as Anthropic's key: an OpenAI key there would
/// be sent to api.anthropic.com on every turn and probe of a machine rolled
/// back to such a release. Guard
/// `a_swap_to_openai_leaves_no_key_where_an_older_release_looks`.
pub(crate) fn legacy_mirror_of(kind: ProviderKind, key: &str) -> String {
    match kind {
        ProviderKind::Anthropic | ProviderKind::Gemini => key.to_string(),
        ProviderKind::OpenAi | ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => String::new(),
    }
}

impl SystemConfig {
    /// Look up the recorded key for the given provider. Per-provider
    /// fields are preferred; falls back to the legacy `api_key` field
    /// when the active provider matches `kind` (handles pre-v10 docs
    /// before migration runs).
    pub fn key_for(&self, kind: ProviderKind) -> Option<&str> {
        match kind {
            ProviderKind::Anthropic => self
                .anthropic_api_key
                .as_deref()
                .or_else(|| (self.api_provider == "anthropic").then_some(self.api_key.as_str()))
                .filter(|s| !s.is_empty()),
            ProviderKind::Gemini => self
                .gemini_api_key
                .as_deref()
                .or_else(|| (self.api_provider == "gemini").then_some(self.api_key.as_str()))
                .filter(|s| !s.is_empty()),
            // Its own field alone: the legacy `api_key` never holds it.
            ProviderKind::OpenAi => self.openai_api_key.as_deref().filter(|s| !s.is_empty()),
            // OpenAI-compat presets keep their bearer in STATE files only
            // (Stage 5 wiring); never in SystemConfig. `key_for` returns
            // None — callers fall through to env-var lookup. A native model
            // has neither a key nor a bearer.
            ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => None,
        }
    }
}

/// The configuration document as the `get` tool shows it: the fields that
/// hold a credential replaced by `"[redacted]"`, a preset's endpoint
/// without the user and the password it may carry, every other field as
/// stored. Guard `redact_replaces_the_credential_fields_and_keeps_the_rest`.
pub(crate) fn redact(mut doc: serde_json::Value) -> serde_json::Value {
    const REDACTED: &str = "[redacted]";
    if let Some(obj) = doc.as_object_mut() {
        for key in ["api_key", "anthropic_api_key", "gemini_api_key", "openai_api_key", "github_token"] {
            if let Some(v) = obj.get_mut(key)
                && v.as_str().is_some_and(|s| !s.is_empty())
            {
                *v = REDACTED.into();
            }
        }
        if let Some(tokens) = obj.get_mut("git_tokens").and_then(|v| v.as_object_mut()) {
            for v in tokens.values_mut() {
                *v = REDACTED.into();
            }
        }
        if let Some(presets) = obj.get_mut("openai_compat").and_then(|v| v.as_object_mut()) {
            for field in ["ollama_endpoint", "lm_studio_endpoint"] {
                if let Some(v) = presets.get_mut(field)
                    && let Some(endpoint) = v.as_str().map(crate::provider::gateway::without_credentials)
                {
                    *v = endpoint.into();
                }
            }
        }
        if let Some(hosts) = obj.get_mut("guardian_secrets").and_then(|v| v.as_object_mut()) {
            for headers in hosts.values_mut().filter_map(|h| h.as_object_mut()) {
                for v in headers.values_mut() {
                    *v = REDACTED.into();
                }
            }
        }
    }
    doc
}

/// A key as the setup wizard's summary shows it: its length and its last
/// four characters, by character, never a byte slice (a slice could cut a
/// character). Guard `the_key_summary_never_cuts_a_character`.
pub(crate) fn key_summary(key: &str) -> String {
    let n = key.chars().count();
    let tail: String = key.chars().skip(n.saturating_sub(4)).collect();
    format!("{n} characters, ending …{tail}")
}

fn default_kg_temporal_window() -> u64 { 1800 }
fn default_kg_max_depth() -> u32 { 3 }
fn default_kg_depth_ceiling() -> u32 { 5 }
fn default_kg_candidate_limit() -> u32 { 50 }
fn default_kg_traversal_edge_limit() -> u32 { 500 }
fn default_kg_traversal_node_budget() -> u32 { 1000 }
fn default_api_provider() -> String { "anthropic".to_string() }

const PROVIDER_ANTHROPIC_OPUS5_LABEL: &str = "Anthropic Claude Opus 5";
const PROVIDER_ANTHROPIC_OPUS56_LABEL: &str = "Anthropic Claude Opus 5.6";
const PROVIDER_ANTHROPIC_OPUS55_LABEL: &str = "Anthropic Claude Opus 5.5";
const PROVIDER_ANTHROPIC_OPUS48_LABEL: &str = "Anthropic Claude Opus 4.8";
const PROVIDER_ANTHROPIC_FABLE52_LABEL: &str = "Anthropic Claude Fable 5.2";
const PROVIDER_ANTHROPIC_FABLE51_LABEL: &str = "Anthropic Claude Fable 5.1";
const PROVIDER_ANTHROPIC_FABLE_LABEL: &str = "Anthropic Claude Fable 5";
const PROVIDER_GEMINI_LABEL: &str = "Google Gemini 3.1 Pro";
const PROVIDER_GEMINI_CARBON_LABEL: &str = "Google Gemini 4 Carbon";
const PROVIDER_OPENAI_ASTRA_LABEL: &str = "OpenAI GPT-6.3 Astra";
const PROVIDER_OLLAMA_LABEL: &str = "Ollama (OpenAI-compat)";
const PROVIDER_LM_STUDIO_LABEL: &str = "LM Studio (OpenAI-compat)";

/// The provider-selection labels, in display order. INDEX 0 IS THE
/// EFFECTIVE DEFAULT: the console builds its selector with the first
/// option pre-selected and does not read `default_value`
/// (`embra-console` `Selector::new`), so the label of the default model
/// must stay first.
pub(crate) const PROVIDER_WIZARD_LABELS: [&str; 12] = [
    PROVIDER_ANTHROPIC_OPUS5_LABEL,
    PROVIDER_ANTHROPIC_OPUS56_LABEL,
    PROVIDER_ANTHROPIC_OPUS55_LABEL,
    PROVIDER_ANTHROPIC_OPUS48_LABEL,
    PROVIDER_ANTHROPIC_FABLE52_LABEL,
    PROVIDER_ANTHROPIC_FABLE51_LABEL,
    PROVIDER_ANTHROPIC_FABLE_LABEL,
    PROVIDER_GEMINI_LABEL,
    PROVIDER_GEMINI_CARBON_LABEL,
    PROVIDER_OPENAI_ASTRA_LABEL,
    PROVIDER_OLLAMA_LABEL,
    PROVIDER_LM_STUDIO_LABEL,
];

/// The Anthropic, the Gemini and the OpenAI labels, in wizard order: the
/// options of the model step that ends
/// `/provider --setup <anthropic|gemini|openai>`. A test keeps them equal
/// to the wizard's own.
pub(crate) const ANTHROPIC_WIZARD_LABELS: [&str; 7] = [
    PROVIDER_ANTHROPIC_OPUS5_LABEL,
    PROVIDER_ANTHROPIC_OPUS56_LABEL,
    PROVIDER_ANTHROPIC_OPUS55_LABEL,
    PROVIDER_ANTHROPIC_OPUS48_LABEL,
    PROVIDER_ANTHROPIC_FABLE52_LABEL,
    PROVIDER_ANTHROPIC_FABLE51_LABEL,
    PROVIDER_ANTHROPIC_FABLE_LABEL,
];
pub(crate) const GEMINI_WIZARD_LABELS: [&str; 2] =
    [PROVIDER_GEMINI_LABEL, PROVIDER_GEMINI_CARBON_LABEL];
pub(crate) const OPENAI_WIZARD_LABELS: [&str; 1] = [PROVIDER_OPENAI_ASTRA_LABEL];

fn provider_from_label(label: &str) -> ProviderKind {
    match label {
        PROVIDER_GEMINI_LABEL | PROVIDER_GEMINI_CARBON_LABEL => ProviderKind::Gemini,
        PROVIDER_OPENAI_ASTRA_LABEL => ProviderKind::OpenAi,
        PROVIDER_OLLAMA_LABEL => ProviderKind::Ollama,
        PROVIDER_LM_STUDIO_LABEL => ProviderKind::LmStudio,
        // All Anthropic labels map here; the chosen model is captured
        // separately by `anthropic_model_from_label`.
        _ => ProviderKind::Anthropic,
    }
}

/// Which Anthropic model a provider-selection label implies, as the value
/// persisted to `SystemConfig.anthropic_model`. Every Anthropic label seeds
/// its model EXPLICITLY (never `None` = "ride the default") so a wizard
/// choice keeps meaning what the operator picked even if the provider's
/// `DEFAULT_MODEL` changes in a later build. Non-Anthropic labels yield
/// `None`. Later switchable at runtime via `/model`.
pub(crate) fn anthropic_model_from_label(label: &str) -> Option<String> {
    match label {
        PROVIDER_ANTHROPIC_OPUS5_LABEL => Some("opus-5".to_string()),
        PROVIDER_ANTHROPIC_OPUS56_LABEL => Some("opus-5.6".to_string()),
        PROVIDER_ANTHROPIC_OPUS55_LABEL => Some("opus-5.5".to_string()),
        PROVIDER_ANTHROPIC_OPUS48_LABEL => Some("opus-4.8".to_string()),
        PROVIDER_ANTHROPIC_FABLE52_LABEL => Some("fable-5.2".to_string()),
        PROVIDER_ANTHROPIC_FABLE51_LABEL => Some("fable-5.1".to_string()),
        PROVIDER_ANTHROPIC_FABLE_LABEL => Some("fable-5".to_string()),
        _ => None,
    }
}

/// Which Gemini model a label implies, as the alias persisted to
/// `SystemConfig.gemini_model` (the brain maps it to the API id). Like
/// the Anthropic labels, every Gemini label seeds its model explicitly,
/// so a wizard choice keeps meaning what the operator picked if the
/// default moves in a later build. Other labels yield `None`. Later
/// switchable via `/model`.
pub(crate) fn gemini_model_from_label(label: &str) -> Option<String> {
    match label {
        PROVIDER_GEMINI_LABEL => Some("gemini-3.1-pro".to_string()),
        PROVIDER_GEMINI_CARBON_LABEL => Some("gemini-4-carbon".to_string()),
        _ => None,
    }
}

/// Which OpenAI model a label implies, as the id persisted to
/// `SystemConfig.openai_model`. Like the others, the label seeds its model
/// explicitly. Other labels yield `None`.
pub(crate) fn openai_model_from_label(label: &str) -> Option<String> {
    match label {
        PROVIDER_OPENAI_ASTRA_LABEL => Some(crate::provider::openai::DEFAULT_MODEL.to_string()),
        _ => None,
    }
}

/// Why a change of the stored configuration was not made ([`update`]).
#[derive(Debug)]
pub enum UpdateError {
    /// What is stored could not be read, or nothing is.
    Read(anyhow::Error),
    /// The change was made and not stored.
    Write(anyhow::Error),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(e) => write!(f, "failed to load config: {e}"),
            Self::Write(e) => write!(f, "failed to save: {e}"),
        }
    }
}

/// Changes the stored configuration, and gives back what is stored then,
/// with what `change` says of itself.
///
/// One document holds every setting, and each command changes one or two of
/// them. So a change is made in what is stored NOW, one change at a time,
/// and only here: a command that wrote back the copy it had read earlier
/// undid what another console had stored since, and some of them ask
/// another host in between (a gateway what it is, a server for its models,
/// a provider about a key), for as long as that host takes. Such a command
/// asks first and names its change here afterwards; what the answer was
/// about is looked at again in `change`, when it may have moved.
///
/// `change` decides and changes its fields, and asks no other host: the
/// others wait for it. Settings it leaves as they are are not written.
pub async fn update<T>(db: &WardsonDbClient, change: impl FnOnce(&mut SystemConfig) -> T) -> Result<(SystemConfig, T), UpdateError> {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE_AT_A_TIME.lock().await;
    let mut config = load_config(db).await.map_err(UpdateError::Read)?;
    let document = |config: &SystemConfig| serde_json::to_value(config).map_err(|e| UpdateError::Write(e.into()));
    let before = document(&config)?;
    let said = change(&mut config);
    if document(&config)? != before {
        save_config(db, &config).await.map_err(UpdateError::Write)?;
    }
    Ok((config, said))
}

/// Writes the whole document. The setup wizard's, whose document is the
/// first there is, and [`update`]'s.
async fn save_config(db: &WardsonDbClient, config: &SystemConfig) -> Result<()> {
    if !db.collection_exists("config.system").await? {
        db.create_collection("config.system").await?;
    }
    let mut doc = serde_json::to_value(config)?;
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("_id".into(), serde_json::json!("config"));
        // F-7: stamp the writing build, so the persisted doc self-heals an
        // older `version` string on the next save (see load_config), and
        // the phase that build belongs to with it.
        obj.insert("version".into(), serde_json::json!(env!("CARGO_PKG_VERSION")));
        obj.insert("deployment_mode".into(), serde_json::json!(DEPLOYMENT_MODE));
    }
    match db.write("config.system", &doc).await {
        Ok(_) => Ok(()),
        // 409: the document exists, so it is updated. Any other failure is
        // the failure it is (#61: a timeout is not a conflict).
        Err(e) if e.downcast_ref::<crate::db::WardsonDbError>().is_some_and(|w| w.is_conflict()) => {
            db.update("config.system", "config", &doc).await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Validate a proposed intelligence display name (the `set_name` tool
/// and the Phase-2 identity→config sync both route through this; the
/// wizard's Step-1 free-text answer predates it and stays permissive).
/// Returns the trimmed name. Bounds are display-driven: the name renders
/// in the status bar, the `[timestamp] Name:` message prefix, and the
/// `You are {name}` prompt line — single line, 1..=40 chars, no control
/// characters. It also rides the ModeTransition `"Name: X — "` token, so
/// the ` — ` separator sequence is rejected to keep that parse unambiguous.
pub fn validate_intelligence_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("name must not be empty".to_string());
    }
    if name.chars().count() > 40 {
        return Err("name must be at most 40 characters".to_string());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("name must be a single line without control characters".to_string());
    }
    if name.contains(" — ") {
        return Err("name must not contain the ' — ' separator sequence".to_string());
    }
    Ok(name.to_string())
}

/// What the database holds of the configuration.
#[derive(Debug)]
pub enum Stored {
    Config(Box<SystemConfig>),
    /// The database answers, and holds none: a first boot.
    Absent,
    /// It holds a document this build does not read, and why.
    Unread(String),
}

/// The stored configuration, as the database holds it. An error is a read
/// that failed, and says nothing of what is stored: it is no first boot,
/// and nothing runs on the boot's defaults in its place. A turn that did
/// went to Anthropic with the key embrad handed the brain, which is the
/// active provider's (OpenAI's on an instance OpenAI leads), and a console
/// that attached while the database did not answer was shown the first
/// boot's setup (the second look, 2026-12-17).
pub async fn stored_config(db: &WardsonDbClient) -> Result<Stored> {
    use crate::db::error::is_not_found;
    // Try direct GET by well-known ID first
    let doc = match db.read("config.system", "config").await {
        Ok(doc) => doc,
        Err(direct) => {
            // Fallback: query pattern (pre-migration data). It also tells
            // a collection that answers and is empty from a read that failed.
            match db.query("config.system", &crate::db::client::first_doc_query_body()).await {
                Ok(results) => match results.into_iter().next() {
                    Some(doc) => doc,
                    None => return Ok(Stored::Absent),
                },
                // No such collection: a database that was never configured.
                Err(e) if is_not_found(&e) && is_not_found(&direct) => return Ok(Stored::Absent),
                // The read by its id failed, and the collection says only
                // that it is not there: the first failure is the telling one.
                Err(e) if is_not_found(&e) => return Err(direct),
                Err(e) => return Err(e),
            }
        }
    };
    let mut config = match serde_json::from_value::<SystemConfig>(doc) {
        Ok(config) => config,
        Err(e) => return Ok(Stored::Unread(e.to_string())),
    };
    refresh_build_facts(&mut config);
    Ok(Stored::Config(Box::new(config)))
}

pub async fn load_config(db: &WardsonDbClient) -> Result<SystemConfig> {
    match stored_config(db).await? {
        Stored::Config(config) => Ok(*config),
        Stored::Absent => Err(anyhow::anyhow!("No system config found")),
        Stored::Unread(why) => Err(anyhow::anyhow!(why)),
    }
}

/// The stored configuration, or none on a machine that was never set up. A
/// read that fails is an error, and so is a document this build does not
/// read: what goes on without it knows none of the operator's stored
/// secrets, and would let them through, and none of the private hosts.
pub async fn config_if_set_up(db: &WardsonDbClient) -> Result<Option<SystemConfig>> {
    match stored_config(db).await? {
        Stored::Config(config) => Ok(Some(*config)),
        Stored::Absent => Ok(None),
        Stored::Unread(why) => Err(anyhow::anyhow!(why)),
    }
}

/// What a loaded configuration says of the build it runs under.
fn refresh_build_facts(config: &mut SystemConfig) {
    // Always resolve timezone abbreviations (PDT → America/Los_Angeles) so chrono-tz can parse
    config.timezone = crate::tools::resolve_timezone(&config.timezone);
    // F-7: `version` is the build the config runs under, not the build that
    // first created the DATA. A long-lived instance kept its creation-time
    // string (e.g. 0.5.0-phase1) across image rebuilds while the binary moved
    // on; refresh it so a reader of the stored doc never sees a version that
    // disagrees with the running binary.
    config.version = env!("CARGO_PKG_VERSION").into();
    // The phase is a fact of the build as well: every stored document said
    // `phase1`, the literal its first boot wrote.
    config.deployment_mode = DEPLOYMENT_MODE.into();
}

enum ApiKeyCheck {
    Valid,
    Invalid(String),
}

/// Public-to-crate adapter that returns `Result<(), String>`.
/// Used by `/provider --setup` (Sprint 4 D2) to share the wizard's
/// validation path without exposing the module-private `ApiKeyCheck`.
pub(crate) async fn check_api_key(
    provider: ProviderKind,
    key: &str,
    gateway: Option<&ProviderGateway>,
) -> Result<(), String> {
    match validate_api_key_for(provider, key, gateway).await {
        ApiKeyCheck::Valid => Ok(()),
        ApiKeyCheck::Invalid(msg) => Err(msg),
    }
}

/// Probe the chosen provider's model-listing endpoint with the given
/// key. Single source of truth — the providers' own `validate_key`
/// impls (constructed with an empty key for the probe) carry the
/// HTTP shape and status mapping. The probe goes where the next turn
/// would (`provider::gateway::base_for`): through the provider gateway
/// when `gateway` is stored and on, to the provider's own host otherwise.
async fn validate_api_key_for(
    provider: ProviderKind,
    key: &str,
    gateway: Option<&ProviderGateway>,
) -> ApiKeyCheck {
    if key.is_empty() {
        return ApiKeyCheck::Invalid("API key is empty.".into());
    }
    let result = match provider {
        ProviderKind::Anthropic => {
            // Anthropic-specific local check the provider impl also enforces.
            if !key.starts_with("sk-") {
                return ApiKeyCheck::Invalid(
                    "Anthropic API key must start with 'sk-'.".into(),
                );
            }
            AnthropicProvider::new(String::new())
                .with_base_url(crate::provider::gateway::base_for(
                    gateway,
                    ProviderKind::Anthropic,
                    crate::provider::anthropic::DIRECT_BASE,
                ))
                .validate_key(key)
                .await
        }
        ProviderKind::Gemini => {
            GeminiProvider::new(String::new())
                .with_base_url(crate::provider::gateway::base_for(
                    gateway,
                    ProviderKind::Gemini,
                    crate::provider::gemini::DIRECT_BASE,
                ))
                .validate_key(key)
                .await
        }
        ProviderKind::OpenAi => {
            // The provider refuses the same keys without a word; here the
            // operator is told which shape was expected.
            if !crate::provider::openai::key_shape_ok(key) {
                return ApiKeyCheck::Invalid(
                    "An OpenAI API key starts with 'sk-' (a key that starts with 'sk-ant-' is Anthropic's).".into(),
                );
            }
            crate::provider::openai::OpenAiProvider::new(String::new())
                .with_base_url(crate::provider::gateway::base_for(
                    gateway,
                    ProviderKind::OpenAi,
                    crate::provider::openai::DIRECT_BASE,
                ))
                .validate_key(key)
                .await
        }
        // OpenAI-compat presets validate via endpoint+bearer probe in the
        // wizard's Stage 4 flow, not via this api-key path. This arm is
        // unreachable from the current 2-way wizard but kept for
        // exhaustive-match completeness.
        ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => {
            return ApiKeyCheck::Invalid(
                "OpenAI-compat providers use the endpoint+bearer wizard flow.".into(),
            );
        }
    };
    match (result, provider) {
        (ValidationResult::Valid, _) => ApiKeyCheck::Valid,
        (ValidationResult::InvalidKey, ProviderKind::Anthropic) => ApiKeyCheck::Invalid(
            "Invalid Anthropic API key — check and try again.".into(),
        ),
        (ValidationResult::InvalidKey, ProviderKind::Gemini) => ApiKeyCheck::Invalid(
            "Invalid Gemini API key — check the key and try again.".into(),
        ),
        (ValidationResult::InvalidKey, ProviderKind::OpenAi) => ApiKeyCheck::Invalid(
            "Invalid OpenAI API key — check the key and try again.".into(),
        ),
        (ValidationResult::InvalidKey, ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native) => {
            ApiKeyCheck::Invalid("OpenAI-compat bearer rejected.".into())
        }
        (ValidationResult::Forbidden, ProviderKind::Anthropic) => ApiKeyCheck::Invalid(
            "Anthropic API rejected the key (403). Verify it's active and try again.".into(),
        ),
        (ValidationResult::Forbidden, ProviderKind::Gemini) => ApiKeyCheck::Invalid(
            "Forbidden — likely missing billing on the Gemini API. \
             Verify at aistudio.google.com — Gemini 3.1 Pro and Gemini 4 Carbon require a billed (paid-tier) account."
                .into(),
        ),
        (ValidationResult::Forbidden, ProviderKind::OpenAi) => ApiKeyCheck::Invalid(
            "OpenAI refused the key (403). Check that it is active and that its project may use the model, then try again."
                .into(),
        ),
        (ValidationResult::Forbidden, ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native) => {
            ApiKeyCheck::Invalid("OpenAI-compat endpoint refused the bearer (403).".into())
        }
        (ValidationResult::NetworkError, _) => ApiKeyCheck::Invalid(
            "Could not verify key — check network and try again.".into(),
        ),
        (ValidationResult::Unknown, _) => ApiKeyCheck::Invalid(
            "Could not verify key — provider returned an unexpected response.".into(),
        ),
    }
}

fn validate_timezone(input: &str) -> Result<String, String> {
    let resolved = crate::tools::resolve_timezone(input);
    resolved
        .parse::<chrono_tz::Tz>()
        .map(|_| resolved.clone())
        .map_err(|_| {
            format!(
                "Invalid timezone '{}' — expected an IANA name like 'America/Los_Angeles'.",
                input
            )
        })
}

/// Drive the config wizard over a gRPC Converse stream.
/// Sends SetupPrompt messages and waits for UserMessage responses.
pub async fn run_config_wizard_grpc(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    response_rx: &mut mpsc::Receiver<String>,
    db: &WardsonDbClient,
) -> Result<SystemConfig> {
    use crate::native_model::{Env, jobs::Jobs};
    run_config_wizard_with(tx, response_rx, db, &Env::in_force(), Jobs::shared(), &crate::license::License::machine(), &crate::login::Login::machine()).await
}

/// The wizard, with where a native model's records and updater are, the
/// brain's jobs, the licence's text and record, and the console login's
/// record: the machine's own in `run_config_wizard_grpc`, a test's in a
/// test.
pub(crate) async fn run_config_wizard_with(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    response_rx: &mut mpsc::Receiver<String>,
    db: &WardsonDbClient,
    native_env: &crate::native_model::Env,
    native_jobs: &crate::native_model::jobs::Jobs,
    license: &crate::license::License,
    login: &crate::login::Login,
) -> Result<SystemConfig> {
    // Welcome
    let _ = tx.send(Ok(ConversationResponse {
        response_type: Some(conversation_response::ResponseType::ModeChange(
            ModeTransition {
                from_mode: OperatingMode::Unspecified as i32,
                to_mode: OperatingMode::Setup as i32,
                message: "Welcome to embraOS — First Run Setup — TZ: Etc/UTC".to_string(),
            }
        )),
    })).await;

    // Step 0: the licence, before the name. The notice and the question,
    // whose first option accepts nothing. The setup waits here until the
    // text this release carries is accepted, and the acceptance is recorded
    // on STATE: the option that shows the text is followed by the question,
    // the refusing one leaves the console free for a command (`/reboot`,
    // `/backup`), and any other line brings the question again
    // (`take_answer`). A wizard that is restarted at its confirmation finds
    // the record and asks nothing, and so does an image that carries no
    // text to show.
    if crate::grpc_service::license::ask(tx, license).await {
        use crate::grpc_service::license::{Surface, Taken, take_answer};
        loop {
            let answer = response_rx.recv().await.ok_or_else(|| anyhow::anyhow!("setup channel closed during the license step"))?;
            if take_answer(&answer, tx, license, Surface::FirstBoot).await == Taken::Accepted {
                info!("Config wizard: the license is accepted");
                break;
            }
        }
    }

    // Step 0b: the console login, after the licence and before the name: a
    // passphrase every console asks for, or none on this machine. The
    // answers read the record again, so one settled at another console's
    // wizard meanwhile is kept; a wizard that starts again finds the record
    // and asks nothing, and nothing is asked where STATE is not.
    crate::grpc_service::login::first_boot(tx, response_rx, login).await?;

    // Step 1: Name
    let _ = tx.send(Ok(ConversationResponse {
        response_type: Some(conversation_response::ResponseType::Setup(
            SetupPrompt {
                field_type: SetupFieldType::Text as i32,
                prompt: "What would you like to name your intelligence?".to_string(),
                options: vec![],
                default_value: "Embra".to_string(),
            }
        )),
    })).await;

    let name = match response_rx.recv().await {
        Some(input) if !input.is_empty() => input,
        Some(_) => "Embra".to_string(),
        // #61: a closed channel is the client gone, not an empty answer.
        None => anyhow::bail!("setup channel closed during the name step"),
    };
    info!("Config wizard: name = {}", name);

    // Step 1b: the routing question, before the provider: the key check
    // and a preset's model list of this boot go through the gateway when
    // one is chosen, and the native answer (experimental) has no provider
    // and no key to ask for: it asks which model, and installs its file.
    // Its "back" asks the routing question again.
    use crate::setup::wizard::Routing;
    let (gateway, native_model) = loop {
        match crate::setup::wizard::run_gateway_subflow(tx, response_rx).await? {
            Routing::Direct => break (None, None),
            Routing::Gateway(g, version) => break (Some((g, version)), None),
            Routing::Native => {
                if let Some(model) = crate::setup::wizard::run_native_subflow(tx, response_rx, native_env, native_jobs).await? {
                    break (None, Some(model));
                }
            }
        }
    };
    if let Some((g, version)) = &gateway {
        info!("Config wizard: gateway = {} ({})", g.url, version);
    }
    // Another answer than the native one asks for no model: a record left
    // by a native pick earlier in this setup (the wizard restarted at its
    // confirmation) is put back, and embrad ends the model server.
    if native_model.is_none() && crate::native_model::ask_for_none(native_env) {
        info!("Config wizard: the native model's record asks for none");
    }

    // Step 2: Provider selection (Sprint 4 → Sprint 5 4-way, then the
    // Anthropic line-up, five models since 2026-09-27) —
    // Selector UI. The default is the first label (see
    // PROVIDER_WIZARD_LABELS) and tracks the provider's DEFAULT_MODEL.
    // Not asked on the native answer, which named its model already.
    let provider_choice = match native_model {
        Some(model) => format!("{}: {}", ProviderKind::Native.label(), model.id),
        None => {
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::Setup(
                    SetupPrompt {
                        field_type: SetupFieldType::Selector as i32,
                        prompt: "Which AI provider would you like to use?".to_string(),
                        options: PROVIDER_WIZARD_LABELS.iter().map(|l| l.to_string()).collect(),
                        default_value: PROVIDER_WIZARD_LABELS[0].to_string(),
                    }
                )),
            })).await;
            match response_rx.recv().await {
                Some(input) if !input.is_empty() => input,
                Some(_) => PROVIDER_WIZARD_LABELS[0].to_string(),
                None => anyhow::bail!("setup channel closed during the provider step"),
            }
        }
    };
    let provider_kind = match native_model {
        Some(_) => ProviderKind::Native,
        None => provider_from_label(&provider_choice),
    };
    // Whether the provider is reached with an API key: Anthropic, Gemini and
    // OpenAI. A server preset has its bearer from its sub-flow, a native
    // model none.
    let keyed = match provider_kind.wire() {
        Wire::Anthropic | Wire::Gemini | Wire::OpenAi => true,
        Wire::OpenAiCompat(_) => false,
    };
    // Capture the chosen Anthropic model for the Anthropic path; persisted
    // below as `SystemConfig.anthropic_model`.
    let anthropic_model = anthropic_model_from_label(&provider_choice);
    // And the Gemini model for the Gemini path (`SystemConfig.gemini_model`),
    // and the OpenAI model for OpenAI's (`SystemConfig.openai_model`).
    let gemini_model = gemini_model_from_label(&provider_choice);
    let openai_model = openai_model_from_label(&provider_choice);
    info!(
        "Config wizard: provider = {}{}",
        provider_kind.as_str(),
        anthropic_model
            .as_deref()
            .or(gemini_model.as_deref())
            .or(openai_model.as_deref())
            .map(|m| format!(" ({m})"))
            .unwrap_or_default()
    );

    // Sprint 5: OpenAI-compat presets dispatch into the new sub-flow
    // (Endpoint → Bearer → Probe-and-Select). Existing 2-way path
    // covers Anthropic/Gemini unchanged.
    let openai_compat_setup = match provider_kind.wire() {
        // A native model has no endpoint, no bearer and no server's list.
        Wire::OpenAiCompat(crate::provider::openai_compat::OpenAiCompatPreset::Native) => None,
        Wire::OpenAiCompat(preset) => Some(
            crate::setup::wizard::run_openai_compat_subflow(
                preset,
                gateway.as_ref().map(|(g, _)| g),
                tx,
                response_rx,
            )
            .await?,
        ),
        Wire::Anthropic | Wire::Gemini | Wire::OpenAi => None,
    };

    // Honor an env-var of the wrong shape with a clear info message
    // rather than silently accepting it.
    let env_var_name = match provider_kind {
        ProviderKind::Anthropic => "ANTHROPIC_API_KEY",
        ProviderKind::Gemini => "GEMINI_API_KEY",
        ProviderKind::OpenAi => "OPENAI_API_KEY",
        ProviderKind::Ollama => "EMBRA_OLLAMA_BEARER",
        ProviderKind::LmStudio => "EMBRA_LM_STUDIO_BEARER",
        // No key and no bearer; unused on this path, as the presets' are.
        ProviderKind::Native => "",
    };
    // The other keyed providers' variables: one set while this provider was
    // chosen is said to be ignored.
    let other_env_names: &[&str] = match provider_kind {
        ProviderKind::Anthropic => &["GEMINI_API_KEY", "OPENAI_API_KEY"],
        ProviderKind::Gemini => &["ANTHROPIC_API_KEY", "OPENAI_API_KEY"],
        ProviderKind::OpenAi => &["ANTHROPIC_API_KEY", "GEMINI_API_KEY"],
        // The presets gather their credential through prompts.
        ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => &[],
    };
    // Skip env-var "other" warning for OpenAI-compat — bearer flow
    // already gathered the relevant credential via prompts.
    for other_env_name in other_env_names {
        if !keyed || !std::env::var(other_env_name).map(|v| !v.is_empty()).unwrap_or(false) {
            continue;
        }
        let _ = tx.send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(
                SystemMessage {
                    content: format!(
                        "{other_env_name} detected in environment but provider is {} — ignored.",
                        provider_choice
                    ),
                    msg_type: SystemMessageType::Info as i32,
                }
            )),
        })).await;
    }
    let _ = env_var_name; // silence unused-variable warning for OpenAI-compat path

    // Step 3: API Key — re-prompts until provider's validate_key returns Valid.
    // Skipped entirely for OpenAI-compat presets (Sprint 5): bearer was
    // already collected in the sub-flow and is held in `openai_compat_setup`.
    // The legacy `api_key` field stays empty for OpenAI-compat configs.
    let api_key = if !keyed {
        String::new()
    } else {
        loop {
            let (candidate, from_env) = match std::env::var(env_var_name) {
                Ok(k) if !k.is_empty() => (k, true),
                _ => {
                    let prompt_text = match provider_kind {
                        ProviderKind::Anthropic => "Enter your Anthropic API key:",
                        ProviderKind::Gemini => "Enter your Gemini API key:",
                        ProviderKind::OpenAi => "Enter your OpenAI API key:",
                        // OpenAI-compat presets are handled via the
                        // sub-flow above and never reach this prompt.
                        // Arms exist for exhaustive-match completeness.
                        ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => {
                            unreachable!(
                                "openai_compat presets bypass api_key loop via openai_compat_setup branch"
                            )
                        }
                    };
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::Setup(
                            SetupPrompt {
                                field_type: SetupFieldType::Secret as i32,
                                prompt: prompt_text.to_string(),
                                options: vec![],
                                default_value: String::new(),
                            }
                        )),
                    })).await;
                    // A closed channel is the client gone, not an empty
                    // answer: the step ends instead of looping (#61).
                    (
                        response_rx
                            .recv()
                            .await
                            .ok_or_else(|| anyhow::anyhow!("setup channel closed during the API key step"))?,
                        false,
                    )
                }
            };
            if from_env {
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content: format!(
                                "{env_var_name} detected from environment."
                            ),
                            msg_type: SystemMessageType::Info as i32,
                        }
                    )),
                })).await;
            }
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage {
                        content: format!(
                            "Validating API key with {}{}…",
                            provider_choice,
                            if gateway.is_some() { " through the gateway" } else { "" }
                        ),
                        msg_type: SystemMessageType::Info as i32,
                    }
                )),
            })).await;
            // Through the gateway when one was chosen: where the next turn goes.
            match validate_api_key_for(provider_kind, &candidate, gateway.as_ref().map(|(g, _)| g)).await {
                ApiKeyCheck::Valid => break candidate,
                ApiKeyCheck::Invalid(msg) => {
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage {
                                content: msg,
                                msg_type: SystemMessageType::Error as i32,
                            }
                        )),
                    })).await;
                    if from_env {
                        // Stop trusting the env var; fall through to prompting next iteration.
                        // SAFETY: as in `keep_credential`.
                        unsafe { std::env::remove_var(env_var_name); }
                    }
                    continue;
                }
            }
        }
    };

    // Step 3: Timezone — re-prompts until chrono_tz can parse the resolved value.
    let timezone = loop {
        let tz_default = detect_timezone();
        let _ = tx.send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Setup(
                SetupPrompt {
                    field_type: SetupFieldType::Text as i32,
                    prompt: format!("What timezone are you in? (detected: {})", tz_default),
                    options: vec![],
                    default_value: tz_default.clone(),
                }
            )),
        })).await;
        let input = response_rx
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("setup channel closed during the timezone step"))?;
        let candidate = if input.is_empty() { tz_default } else { input };
        match validate_timezone(&candidate) {
            Ok(tz) => break tz,
            Err(msg) => {
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content: msg,
                            msg_type: SystemMessageType::Error as i32,
                        }
                    )),
                })).await;
                continue;
            }
        }
    };

    // Step 5: Confirmation
    let summary = format!(
        "Configuration summary:\n  Name: {}\n  Gateway: {}\n  Provider: {}\n  API Key: {}\n  Timezone: {}\n\nConfirm?",
        name,
        gateway.as_ref().map(|(g, _)| g.url.as_str()).unwrap_or("none"),
        provider_choice,
        if native_model.is_some() { "none (a native model has no key)".to_string() } else { key_summary(&api_key) },
        timezone,
    );
    let _ = tx.send(Ok(ConversationResponse {
        response_type: Some(conversation_response::ResponseType::Setup(
            SetupPrompt {
                field_type: SetupFieldType::Confirm as i32,
                prompt: summary,
                options: vec!["Yes, confirm".to_string(), "No, restart setup".to_string()],
                default_value: String::new(),
            }
        )),
    })).await;

    let confirm = response_rx
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("setup channel closed during the confirmation step"))?
        .to_lowercase();
    if confirm.contains("no") || confirm == "2" {
        // Restart — recursive call (simple approach for now)
        return Box::pin(run_config_wizard_with(tx, response_rx, db, native_env, native_jobs, license, login)).await;
    }

    // Save config — the matching per-provider field, and the legacy api_key
    // as `legacy_mirror_of` says (the key for Anthropic and Gemini, nothing
    // for OpenAI) so post-v10 reads resolve correctly and no older release
    // is handed OpenAI's key.
    let (anthropic_api_key, gemini_api_key, openai_api_key) = match provider_kind {
        ProviderKind::Anthropic => (Some(api_key.clone()), None, None),
        ProviderKind::Gemini => (None, Some(api_key.clone()), None),
        ProviderKind::OpenAi => (None, None, Some(api_key.clone())),
        // OpenAI-compat presets don't populate an api_key field; bearer
        // goes to STATE only (Stage 5 wiring).
        ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => (None, None, None),
    };
    // Populate OpenAI-compat fields per preset when the sub-flow ran.
    let mut openai_compat = OpenAiCompatConfig::default();
    if let Some(setup) = &openai_compat_setup {
        openai_compat.set_endpoint(setup.preset, &setup.endpoint);
        openai_compat.set_model(setup.preset, &setup.model_id);
    }
    // The native answer: the model kept loaded is the one it installed.
    if let Some(model) = native_model {
        openai_compat.set_model(crate::provider::openai_compat::OpenAiCompatPreset::Native, model.id);
    }
    let config = SystemConfig {
        name,
        api_key: legacy_mirror_of(provider_kind, &api_key),
        timezone,
        deployment_mode: DEPLOYMENT_MODE.into(),
        created_at: chrono::Utc::now().to_rfc3339(),
        version: env!("CARGO_PKG_VERSION").into(),
        github_token: None,
        kg_temporal_window_secs: default_kg_temporal_window(),
        kg_max_traversal_depth: default_kg_max_depth(),
        kg_traversal_depth_ceiling: default_kg_depth_ceiling(),
        kg_edge_candidate_limit: default_kg_candidate_limit(),
        kg_traversal_edge_limit: default_kg_traversal_edge_limit(),
        kg_traversal_node_budget: default_kg_traversal_node_budget(),
        api_provider: provider_kind.as_str().to_string(),
        gemini_model,
        anthropic_model,
        anthropic_effort: None,
        gemini_effort: None,
        openai_model,
        openai_effort: None,
        embedding_enabled: None,
        embedding_model: None,
        image_provider: None,
        image_model: None,
        git_tokens: None,
        guardian_secrets: None,
        guardian_private_hosts: None,
        anthropic_api_key,
        gemini_api_key,
        openai_api_key,
        max_tool_iterations: None,
        show_reasoning: None,
        provider_gateway: gateway.map(|(g, _)| g),
        openai_compat,
        swarm: None,
        name_with_the_seal: None,
    };
    save_config(db, &config).await?;
    info!("Config wizard complete, saved to WardSONDB");
    // The record embrad follows says what the saved configuration asks: the
    // native answer wrote it already, and a write that failed then is made
    // again here.
    if let Err(why) = crate::native_model::follow(native_env, &config.openai_compat) {
        tracing::warn!("Config wizard: {why}");
    }
    // A server preset's bearer, before the probe is asked for: the calls of
    // this run read it, Learning Mode's first among them.
    if let Some(setup) = &openai_compat_setup {
        let token = setup.bearer.as_deref();
        match keep_bearer(setup.preset, token) {
            Ok(()) => info!("Config wizard: the bearer token of {} is {}", setup.preset.label(), if token.is_some() { "stored" } else { "none" }),
            Err(e) => {
                tracing::warn!("Config wizard: the bearer token's file on STATE is as it was: {e}");
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                            content: bearer_not_kept(setup.preset, token.is_some(), &e),
                            msg_type: SystemMessageType::Error as i32,
                        })),
                    }))
                    .await;
            }
        }
    }
    // The probe found nothing to look at until now.
    crate::provider::health::request_probe();

    // Write timezone to STATE partition so embrad can set TZ on subsequent boots
    let tz_path = "/embra/state/timezone";
    if let Err(e) = std::fs::write(tz_path, &config.timezone) {
        tracing::warn!("Could not write timezone to STATE: {}", e);
    } else {
        info!("Timezone written to {} ({})", tz_path, &config.timezone);
    }

    // Also write the legacy key file on the STATE partition, which embrad
    // and older releases read — for a keyed provider only (OpenAI-compat
    // bearer has a file of its own, `keep_bearer`'s).
    // It holds what the legacy field holds: empty while OpenAI leads.
    // Mode 0600 per Locked Decision #8 (Sprint 5 retroactive fix to
    // existing api_key writes that previously used default umask).
    if keyed {
        let key_path = "/embra/state/api_key";
        if let Err(e) = write_credential_state(key_path, &config.api_key) {
            tracing::warn!("Could not write API key to STATE: {}", e);
        } else {
            info!("API key written to {} (mode 0600)", key_path);
        }
    }

    // Sprint 4: persist active provider to STATE so embrad picks the
    // right LlmProvider impl on subsequent boots.
    let provider_path = "/embra/state/api_provider";
    if let Err(e) = std::fs::write(provider_path, &config.api_provider) {
        tracing::warn!("Could not write api_provider to STATE: {}", e);
    } else {
        info!("Provider written to {} ({})", provider_path, &config.api_provider);
    }

    // D2 schema v10: also write the per-provider key STATE file so
    // /provider switches between reboots find a recorded key for the
    // alternate provider. Wizard only writes the key for the active
    // provider; the alternate is added later via /provider --setup.
    // Skipped for OpenAI-compat — bearer landed at
    // /embra/state/bearer_<preset> above (Sprint 5).
    if keyed {
        let per_provider_state_path = match provider_kind {
            ProviderKind::Anthropic => "/embra/state/api_key_anthropic",
            ProviderKind::Gemini => "/embra/state/api_key_gemini",
            ProviderKind::OpenAi => "/embra/state/api_key_openai",
            // Unreachable: gated by `openai_compat_setup.is_none()`.
            ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => unreachable!(
                "openai_compat presets bypass legacy per-provider api_key path"
            ),
        };
        if let Err(e) = write_credential_state(per_provider_state_path, config.key_for(provider_kind).unwrap_or("")) {
            tracing::warn!(
                "Could not write per-provider key to {}: {}",
                per_provider_state_path,
                e
            );
        } else {
            info!("Per-provider key written to {} (mode 0600)", per_provider_state_path);
        }
    }

    // Transition to next mode
    let soul_sealed = crate::learning::is_soul_sealed(db).await.unwrap_or(false);
    let next_mode = if soul_sealed {
        OperatingMode::Operational
    } else {
        OperatingMode::Learning
    };
    // Sprint 4: include the active model so the console status bar
    // refreshes from its first-paint default to whatever provider
    // the operator just selected: the stored model, as
    // `stored_model_display` reads it (a preset shows the model id the
    // sub-flow stored).
    let model: String = stored_model_display(&config.api_provider, &config);
    let _ = tx.send(Ok(ConversationResponse {
        response_type: Some(conversation_response::ResponseType::ModeChange(
            ModeTransition {
                from_mode: OperatingMode::Setup as i32,
                to_mode: next_mode as i32,
                message: format!(
                    "Setup complete — Name: {} — TZ: {} — Brain: {}",
                    config.name, config.timezone, model
                ),
            }
        )),
    })).await;

    Ok(config)
}

/// The model a stored configuration names for `provider`, for display: the
/// stored values alone. The turn path's own name for it also takes the
/// environment's overrides (`grpc_service::display_model_for`).
pub(crate) fn stored_model_display(provider: &str, config: &SystemConfig) -> String {
    match ProviderKind::from_str(provider).map(ProviderKind::wire) {
        Some(Wire::Gemini) => crate::provider::gemini::display_name_for(
            config
                .gemini_model
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(crate::provider::gemini::DEFAULT_MODEL),
        ),
        Some(Wire::OpenAi) => config
            .openai_model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::provider::openai::DEFAULT_MODEL.to_string()),
        Some(Wire::OpenAiCompat(preset)) => preset_model_display(preset, &config.openai_compat),
        // Anthropic, and a stored name that is no provider, which reads as
        // Anthropic everywhere: the model the operator chose (every
        // Anthropic wizard label seeds it), else the default's name.
        Some(Wire::Anthropic) | None => config
            .anthropic_model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::provider::anthropic::DEFAULT_DISPLAY_NAME.to_string()),
    }
}

/// A preset's model for display: the stored id, or the preset's stored
/// name while no model is chosen (a first boot before the wizard ends).
pub(crate) fn preset_model_display(preset: OpenAiCompatPreset, presets: &OpenAiCompatConfig) -> String {
    let (_, model) = presets.fields(preset);
    if model.is_empty() {
        preset.as_kind().as_str().to_string()
    } else {
        model.to_string()
    }
}

#[cfg(test)]
mod stored_model_display_tests {
    use super::*;

    /// The model a status token names from the stored values: each
    /// provider's own, a preset's name while no model is chosen, and
    /// Anthropic's for a stored name that is no provider.
    #[test]
    fn the_stored_model_is_named_per_provider() {
        let mut config = SystemConfig::boot_fallback(String::new(), "UTC".to_string());
        let default_gemini = crate::provider::gemini::display_name_for(crate::provider::gemini::DEFAULT_MODEL);
        assert_eq!(stored_model_display("gemini", &config), default_gemini);
        config.gemini_model = Some(String::new());
        assert_eq!(stored_model_display("gemini", &config), default_gemini, "an empty value is no value");

        for (name, other) in [("anthropic", "nobody"), ("nobody", "anthropic")] {
            config.anthropic_model = None;
            assert_eq!(stored_model_display(name, &config), crate::provider::anthropic::DEFAULT_DISPLAY_NAME);
            config.anthropic_model = Some("fable-5".to_string());
            assert_eq!(stored_model_display(name, &config), "fable-5", "{name} reads as {other} does");
        }

        for preset in OpenAiCompatPreset::ALL {
            let name = preset.as_kind().as_str();
            assert_eq!(stored_model_display(name, &config), name, "no model chosen yet");
            assert_eq!(preset_model_display(preset, &config.openai_compat), name);
        }
        config.openai_compat.ollama_model = "qwen3.5:9b".to_string();
        config.openai_compat.lm_studio_model = "qwen/qwen3.5-9b".to_string();
        assert_eq!(stored_model_display("ollama", &config), "qwen3.5:9b");
        assert_eq!(stored_model_display("lm_studio", &config), "qwen/qwen3.5-9b");
        assert_eq!(stored_model_display("anthropic", &config), "fable-5", "a preset's model is its own");
    }
}

#[cfg(test)]
mod key_lookup_tests {
    use super::*;

    fn cfg(api_key: &str, provider: &str, anth: Option<&str>, gem: Option<&str>) -> SystemConfig {
        let mut c = super::tests_support::minimal_cfg();
        c.api_key = api_key.into();
        c.api_provider = provider.into();
        c.anthropic_api_key = anth.map(str::to_string);
        c.gemini_api_key = gem.map(str::to_string);
        c
    }

    #[test]
    fn key_for_returns_per_provider_field_when_set() {
        let c = cfg("active-key", "anthropic", Some("sk-anth"), Some("ai-gem"));
        assert_eq!(c.key_for(ProviderKind::Anthropic), Some("sk-anth"));
        assert_eq!(c.key_for(ProviderKind::Gemini), Some("ai-gem"));
    }

    #[test]
    fn key_for_falls_back_to_legacy_for_active_provider() {
        // Pre-v10 doc — only legacy api_key + api_provider populated.
        let c = cfg("sk-legacy", "anthropic", None, None);
        assert_eq!(c.key_for(ProviderKind::Anthropic), Some("sk-legacy"));
        // Other provider has no key recorded.
        assert_eq!(c.key_for(ProviderKind::Gemini), None);
    }

    #[test]
    fn key_for_returns_none_when_inactive_provider_has_no_per_provider_key() {
        // Active = anthropic, gemini key was never set; legacy
        // api_key is the anthropic key. Gemini lookup must NOT
        // return the anthropic key as a fallback.
        let c = cfg("sk-anth-active", "anthropic", None, None);
        assert_eq!(c.key_for(ProviderKind::Gemini), None);
    }

    #[test]
    fn key_for_per_provider_wins_over_legacy() {
        // Per-provider field set explicitly via /provider --setup;
        // legacy api_key is something else (active provider's key).
        let c = cfg("sk-active", "anthropic", None, Some("ai-stashed"));
        assert_eq!(c.key_for(ProviderKind::Gemini), Some("ai-stashed"));
        assert_eq!(c.key_for(ProviderKind::Anthropic), Some("sk-active"));
    }

    #[test]
    fn key_for_filters_empty_strings() {
        let c = cfg("", "anthropic", Some(""), None);
        assert!(c.key_for(ProviderKind::Anthropic).is_none());
    }
}

fn detect_timezone() -> String {
    // Try to read from system
    if let Ok(tz) = std::env::var("TZ")
        && !tz.is_empty()
    {
        return tz;
    }
    // Try reading /etc/timezone (Linux)
    if let Ok(tz) = std::fs::read_to_string("/etc/timezone") {
        let tz = tz.trim().to_string();
        if !tz.is_empty() {
            return tz;
        }
    }
    "UTC".into()
}

/// Test-only construction helper shared across the crate (every literal
/// must name every field — `SystemConfig` has no `Default`).
#[cfg(test)]
pub(crate) mod tests_support {
    use super::SystemConfig;

    pub(crate) fn minimal_cfg() -> SystemConfig {
        SystemConfig {
            name: "Embra".into(),
            api_key: "k".into(),
            timezone: "UTC".into(),
            deployment_mode: "phase1".into(),
            created_at: String::new(),
            version: "test".into(),
            github_token: None,
            kg_temporal_window_secs: 1800,
            kg_max_traversal_depth: 3,
            kg_traversal_depth_ceiling: 5,
            kg_edge_candidate_limit: 50,
            kg_traversal_edge_limit: 500,
            kg_traversal_node_budget: 1000,
            api_provider: "anthropic".into(),
            gemini_model: None,
            anthropic_model: None,
            anthropic_effort: None,
            gemini_effort: None,
            openai_model: None,
            openai_effort: None,
            embedding_enabled: None,
            embedding_model: None,
            image_provider: None,
            image_model: None,
            git_tokens: None,
            guardian_secrets: None,
            guardian_private_hosts: None,
            anthropic_api_key: None,
            gemini_api_key: None,
            openai_api_key: None,
            max_tool_iterations: None,
            show_reasoning: None,
            provider_gateway: None,
            openai_compat: crate::config::OpenAiCompatConfig::default(),
            swarm: None,
            name_with_the_seal: None,
        }
    }
}

#[cfg(test)]
mod max_tool_iterations_serde_tests {
    use super::SystemConfig;
    use serde_json::json;

    fn minimal_cfg() -> SystemConfig {
        super::tests_support::minimal_cfg()
    }

    #[test]
    fn none_serializes_without_field() {
        let cfg = minimal_cfg();
        let json = serde_json::to_value(&cfg).unwrap();
        assert!(
            json.get("max_tool_iterations").is_none(),
            "None should serialize as absent (skip_serializing_if): {json:?}"
        );
    }

    #[test]
    fn some_serializes_value() {
        let mut cfg = minimal_cfg();
        cfg.max_tool_iterations = Some(250);
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json.get("max_tool_iterations"), Some(&json!(250)));
    }

    #[test]
    fn missing_field_deserializes_as_none() {
        // Pre-existing config docs in production WardSONDB lack the field
        // entirely. Serde must accept that and yield None (no migration
        // needed). Round-trip a minimal doc shape:
        let doc = json!({
            "name": "Embra",
            "api_key": "k",
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test",
            "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3,
            "kg_traversal_depth_ceiling": 5,
            "kg_edge_candidate_limit": 50,
            "api_provider": "anthropic",
        });
        let cfg: SystemConfig = serde_json::from_value(doc).unwrap();
        assert!(cfg.max_tool_iterations.is_none());
    }

    #[test]
    fn image_config_fields_are_serde_additive() {
        // Media wave part 2: absent on the wire when None (pre-wave config
        // docs byte-identical), round-trip when set, absent → None.
        let cfg = minimal_cfg();
        let json = serde_json::to_value(&cfg).unwrap();
        assert!(json.get("image_provider").is_none());
        assert!(json.get("image_model").is_none());
        let mut cfg = minimal_cfg();
        cfg.image_provider = Some("gemini".into());
        cfg.image_model = Some("gemini-3-pro-image".into());
        let json = serde_json::to_value(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.image_provider.as_deref(), Some("gemini"));
        assert_eq!(back.image_model.as_deref(), Some("gemini-3-pro-image"));
    }

    #[test]
    fn provider_gateway_is_serde_additive_and_absent_when_none() {
        // Absent on the wire when None, so a stored document keeps its
        // bytes; a round trip keeps the URL and the switch; a document that
        // carries only the URL reads as stored and off.
        let json = serde_json::to_value(minimal_cfg()).unwrap();
        assert!(json.get("provider_gateway").is_none());
        let mut cfg = minimal_cfg();
        cfg.provider_gateway = Some(super::ProviderGateway {
            url: "http://gw:4000".into(),
            enabled: true,
        });
        let json = serde_json::to_value(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.provider_gateway, cfg.provider_gateway);
        let mut json = serde_json::to_value(minimal_cfg()).unwrap();
        json["provider_gateway"] = serde_json::json!({"url": "http://gw:4000"});
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            back.provider_gateway,
            Some(super::ProviderGateway {
                url: "http://gw:4000".into(),
                enabled: false,
            })
        );
    }

    #[test]
    fn explicit_value_round_trips() {
        let mut cfg = minimal_cfg();
        cfg.max_tool_iterations = Some(42);
        let json = serde_json::to_value(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.max_tool_iterations, Some(42));
    }
}

#[cfg(test)]
mod gateway_key_check_tests {
    //! The key check after boot goes where the next turn would.
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn check_api_key_asks_the_base_the_gateway_rule_gives() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/models"))
            .and(header("x-api-key", "sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/gemini/v1beta/models"))
            .and(header("x-goog-api-key", "g-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/openai/v1/models"))
            .and(header("authorization", "Bearer sk-o-test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let gateway = ProviderGateway {
            url: server.uri(),
            enabled: true,
        };
        assert!(check_api_key(ProviderKind::Anthropic, "sk-test", Some(&gateway)).await.is_ok());
        assert!(check_api_key(ProviderKind::Gemini, "g-test", Some(&gateway)).await.is_ok());
        assert!(check_api_key(ProviderKind::OpenAi, "sk-o-test", Some(&gateway)).await.is_ok());
        // A key of Anthropic's shape is refused for OpenAI before anything is sent.
        let refused = check_api_key(ProviderKind::OpenAi, "sk-ant-api03-x", Some(&gateway)).await.unwrap_err();
        assert!(refused.contains("Anthropic's"), "{refused}");
        // Off, the same check goes to the provider's own host: a key the
        // mock never saw is not reported valid by it.
        let off = ProviderGateway {
            url: server.uri(),
            enabled: false,
        };
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        assert!(check_api_key(ProviderKind::Anthropic, "", Some(&off)).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }
}

#[cfg(test)]
mod kg_traversal_config_tests {
    //! FIX-7 traversal knobs (locked D3): serde-additive concrete fields,
    //! same pattern as the existing kg_* block — pre-existing config docs
    //! lack them and must deserialize to the defaults (no schema bump).
    use super::*;
    use serde_json::json;

    fn minimal_doc() -> serde_json::Value {
        // Same minimal doc shape as production pre-fix config docs.
        json!({
            "name": "Embra",
            "api_key": "k",
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test",
            "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3,
            "kg_traversal_depth_ceiling": 5,
            "kg_edge_candidate_limit": 50,
            "api_provider": "anthropic",
        })
    }

    #[test]
    fn kg_traversal_fields_default_when_missing() {
        let cfg: SystemConfig = serde_json::from_value(minimal_doc()).unwrap();
        assert_eq!(cfg.kg_traversal_edge_limit, 500);
        assert_eq!(cfg.kg_traversal_node_budget, 1000);
    }

    #[test]
    fn kg_traversal_fields_round_trip() {
        let mut cfg: SystemConfig = serde_json::from_value(minimal_doc()).unwrap();
        cfg.kg_traversal_edge_limit = 750;
        cfg.kg_traversal_node_budget = 2500;
        let json = serde_json::to_value(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.kg_traversal_edge_limit, 750);
        assert_eq!(back.kg_traversal_node_budget, 2500);
    }
}

#[cfg(test)]
mod provider_label_tests {
    //! Wizard provider-selection labels → (ProviderKind, anthropic_model).
    //! All Anthropic entries resolve to the Anthropic provider and
    //! each seeds `anthropic_model` EXPLICITLY (a wizard choice must keep
    //! meaning what the operator picked even if `DEFAULT_MODEL` moves —
    //! it did, 4.7 → 4.8 → 5). The selector itself is server-driven, so
    //! the console and chat-mobile UIs render whichever labels appear here.
    use super::{
        anthropic_model_from_label, gemini_model_from_label, provider_from_label,
        ANTHROPIC_WIZARD_LABELS, GEMINI_WIZARD_LABELS,
        PROVIDER_ANTHROPIC_FABLE51_LABEL, PROVIDER_ANTHROPIC_FABLE52_LABEL, PROVIDER_ANTHROPIC_FABLE_LABEL,
        PROVIDER_ANTHROPIC_OPUS48_LABEL, PROVIDER_ANTHROPIC_OPUS55_LABEL, PROVIDER_ANTHROPIC_OPUS56_LABEL,
        PROVIDER_ANTHROPIC_OPUS5_LABEL, PROVIDER_GEMINI_CARBON_LABEL, PROVIDER_GEMINI_LABEL,
        PROVIDER_WIZARD_LABELS,
    };
    use crate::provider::ProviderKind;

    /// The console pre-selects index 0 and ignores `default_value`, so the
    /// first label is what an operator gets by pressing Enter. It must
    /// name the provider's default model.
    #[test]
    fn first_wizard_label_is_the_default_model() {
        let first = PROVIDER_WIZARD_LABELS[0];
        assert_eq!(provider_from_label(first), ProviderKind::Anthropic);
        assert_eq!(
            anthropic_model_from_label(first).as_deref(),
            Some(crate::provider::anthropic::DEFAULT_DISPLAY_NAME)
        );
    }

    /// `provider_from_label` has a catch-all, so an Anthropic label with
    /// no arm in `anthropic_model_from_label` would persist `None` and run
    /// the default model under another model's name.
    #[test]
    fn every_anthropic_wizard_label_seeds_a_model() {
        for label in PROVIDER_WIZARD_LABELS {
            match provider_from_label(label) {
                ProviderKind::Anthropic => assert!(
                    anthropic_model_from_label(label).is_some(),
                    "'{label}' seeds no model"
                ),
                _ => assert_eq!(anthropic_model_from_label(label), None, "{label}"),
            }
        }
    }

    /// Like the Anthropic labels: a Gemini label without a seeded model
    /// would persist `None` and run the default under another model's
    /// name.
    #[test]
    fn every_gemini_wizard_label_seeds_a_model() {
        for label in PROVIDER_WIZARD_LABELS {
            match provider_from_label(label) {
                ProviderKind::Gemini => assert!(
                    gemini_model_from_label(label).is_some(),
                    "'{label}' seeds no model"
                ),
                _ => assert_eq!(gemini_model_from_label(label), None, "{label}"),
            }
        }
    }

    #[test]
    fn gemini_labels_seed_expected_models() {
        assert_eq!(
            gemini_model_from_label(PROVIDER_GEMINI_LABEL).as_deref(),
            Some("gemini-3.1-pro")
        );
        assert_eq!(
            gemini_model_from_label(PROVIDER_GEMINI_CARBON_LABEL).as_deref(),
            Some("gemini-4-carbon")
        );
    }

    /// The setup flow's model step offers the per-provider lists; they
    /// must stay the wizard's cloud labels, in its order: Anthropic's,
    /// Gemini's and OpenAI's. OpenAI's list was held to the wizard's by
    /// nothing (the second look, 2026-12-17).
    #[test]
    fn every_wizard_label_is_in_its_providers_setup_list() {
        let cloud: Vec<&str> = PROVIDER_WIZARD_LABELS
            .iter()
            .copied()
            .filter(|l| matches!(provider_from_label(l), ProviderKind::Anthropic | ProviderKind::Gemini | ProviderKind::OpenAi))
            .collect();
        let lists: Vec<&str> = ANTHROPIC_WIZARD_LABELS
            .iter()
            .chain(GEMINI_WIZARD_LABELS.iter())
            .chain(super::OPENAI_WIZARD_LABELS.iter())
            .copied()
            .collect();
        assert_eq!(cloud, lists);
        for label in ANTHROPIC_WIZARD_LABELS {
            assert_eq!(provider_from_label(label), ProviderKind::Anthropic, "{label}");
        }
        for label in GEMINI_WIZARD_LABELS {
            assert_eq!(provider_from_label(label), ProviderKind::Gemini, "{label}");
        }
        for label in super::OPENAI_WIZARD_LABELS {
            assert_eq!(provider_from_label(label), ProviderKind::OpenAi, "{label}");
            assert!(super::openai_model_from_label(label).is_some(), "a label of the list names a model: {label}");
            assert!(super::anthropic_model_from_label(label).is_none() && super::gemini_model_from_label(label).is_none(), "and no other provider's: {label}");
        }
        // What is left of the wizard's list is the two presets, which take no key.
        let rest: Vec<ProviderKind> = PROVIDER_WIZARD_LABELS.iter().map(|l| provider_from_label(l)).filter(|kind| !cloud.iter().any(|l| provider_from_label(l) == *kind)).collect();
        assert_eq!(rest, [ProviderKind::Ollama, ProviderKind::LmStudio]);
    }

    #[test]
    fn all_anthropic_labels_map_to_anthropic() {
        for label in [
            PROVIDER_ANTHROPIC_OPUS5_LABEL,
            PROVIDER_ANTHROPIC_OPUS56_LABEL,
            PROVIDER_ANTHROPIC_OPUS55_LABEL,
            PROVIDER_ANTHROPIC_OPUS48_LABEL,
            PROVIDER_ANTHROPIC_FABLE52_LABEL,
            PROVIDER_ANTHROPIC_FABLE51_LABEL,
            PROVIDER_ANTHROPIC_FABLE_LABEL,
        ] {
            assert_eq!(provider_from_label(label), ProviderKind::Anthropic);
        }
    }

    #[test]
    fn anthropic_labels_seed_expected_models() {
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_OPUS5_LABEL),
            Some("opus-5".to_string())
        );
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_OPUS48_LABEL),
            Some("opus-4.8".to_string())
        );
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_FABLE_LABEL),
            Some("fable-5".to_string())
        );
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_OPUS56_LABEL),
            Some("opus-5.6".to_string())
        );
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_OPUS55_LABEL),
            Some("opus-5.5".to_string())
        );
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_FABLE51_LABEL),
            Some("fable-5.1".to_string())
        );
        assert_eq!(
            anthropic_model_from_label(PROVIDER_ANTHROPIC_FABLE52_LABEL),
            Some("fable-5.2".to_string())
        );
        assert_eq!(anthropic_model_from_label(PROVIDER_GEMINI_LABEL), None);
    }
}

#[cfg(test)]
mod intelligence_name_tests {
    //! Shared validator behind the `set_name` tool and the Phase-2
    //! identity→config sync. Display-driven bounds — see the fn doc.
    use super::validate_intelligence_name;

    #[test]
    fn accepts_and_trims_reasonable_names() {
        assert_eq!(validate_intelligence_name("Embra"), Ok("Embra".to_string()));
        assert_eq!(
            validate_intelligence_name("  Ada Lovelace  "),
            Ok("Ada Lovelace".to_string())
        );
        // Unicode is fine — the bound is char count, not bytes.
        assert_eq!(validate_intelligence_name("Émbra"), Ok("Émbra".to_string()));
    }

    #[test]
    fn rejects_empty_overlong_and_control() {
        assert!(validate_intelligence_name("").is_err());
        assert!(validate_intelligence_name("   ").is_err());
        assert!(validate_intelligence_name(&"x".repeat(41)).is_err());
        assert!(validate_intelligence_name("two\nlines").is_err());
        assert!(validate_intelligence_name("tab\there").is_err());
        // 40 chars exactly is allowed.
        assert!(validate_intelligence_name(&"x".repeat(40)).is_ok());
    }

    #[test]
    fn rejects_the_mode_transition_separator() {
        // "Name: X — Session: …" is parsed by splitting on " — "; a name
        // containing the sequence would truncate at the console parser.
        assert!(validate_intelligence_name("Embra — the second").is_err());
        // A plain em-dash without the padded sequence is fine.
        assert!(validate_intelligence_name("Embra—2").is_ok());
    }
}

#[cfg(test)]
mod anthropic_effort_serde_tests {
    //! `/effort` config field: serde-additive `Option<String>`, same
    //! pattern as `max_tool_iterations` — pre-existing config docs lack
    //! it and must deserialize to `None` (no schema bump).
    use super::{OpenAiCompatConfig, SystemConfig};
    use serde_json::json;

    #[test]
    fn anthropic_effort_absent_from_json_when_none() {
        let doc = json!({
            "name": "Embra",
            "api_key": "k",
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test",
            "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3,
            "kg_traversal_depth_ceiling": 5,
            "kg_edge_candidate_limit": 50,
            "api_provider": "anthropic",
        });
        let cfg: SystemConfig = serde_json::from_value(doc).unwrap();
        assert!(cfg.anthropic_effort.is_none());

        let json = serde_json::to_value(&cfg).unwrap();
        assert!(
            json.get("anthropic_effort").is_none(),
            "None should serialize as absent (skip_serializing_if): {json:?}"
        );

        let mut cfg = cfg;
        cfg.anthropic_effort = Some("high".into());
        let json = serde_json::to_value(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.anthropic_effort.as_deref(), Some("high"));
    }

    #[test]
    fn provider_effort_fields_absent_from_json_when_none() {
        // gemini_effort + the two OpenAiCompatConfig overrides follow the
        // same serde-additive contract: absent → None, None → absent.
        let doc = json!({
            "name": "Embra",
            "api_key": "k",
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test",
            "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3,
            "kg_traversal_depth_ceiling": 5,
            "kg_edge_candidate_limit": 50,
            "api_provider": "lm_studio",
            "openai_compat": {"lm_studio_endpoint": "http://localhost:1234", "lm_studio_model": "qwen/qwen3.8-27b"},
        });
        let cfg: SystemConfig = serde_json::from_value(doc).unwrap();
        assert!(cfg.gemini_effort.is_none());
        assert!(cfg.openai_compat.ollama_effort.is_none());
        assert!(cfg.openai_compat.lm_studio_effort.is_none());

        let json = serde_json::to_value(&cfg).unwrap();
        assert!(json.get("gemini_effort").is_none(), "{json:?}");
        let oc = json.get("openai_compat").unwrap();
        assert!(oc.get("ollama_effort").is_none(), "{oc:?}");
        assert!(oc.get("lm_studio_effort").is_none(), "{oc:?}");
        assert!(oc.get("ollama_effort_by_model").is_none(), "{oc:?}");
        assert!(oc.get("lm_studio_effort_by_model").is_none(), "{oc:?}");
        // The pre-existing String leaves keep serializing (shape stable).
        assert_eq!(oc.get("ollama_endpoint").and_then(|v| v.as_str()), Some(""));

        let mut cfg = cfg;
        cfg.gemini_effort = Some("low".into());
        cfg.openai_compat.lm_studio_effort = Some("xhigh".into());
        let back: SystemConfig = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(back.gemini_effort.as_deref(), Some("low"));
        assert_eq!(back.openai_compat.lm_studio_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            back.openai_compat.effort_for_preset(crate::provider::openai_compat::OpenAiCompatPreset::LmStudio),
            Some("xhigh")
        );
        assert!(back.openai_compat.ollama_effort.is_none());

        // A per-model level round-trips under its model.
        let mut cfg = back;
        cfg.openai_compat.ollama_effort_by_model.insert("gpt-oss:20b".into(), "low".into());
        let back: SystemConfig = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(
            back.openai_compat.ollama_effort_by_model.get("gpt-oss:20b").map(String::as_str),
            Some("low")
        );
    }

    #[test]
    fn a_level_is_kept_per_model_and_a_switch_brings_back_each_ones_own() {
        use crate::provider::openai_compat::OpenAiCompatPreset::{LmStudio, Ollama};
        let mut oc = OpenAiCompatConfig::default();
        oc.set_model(Ollama, "qwen3.8:27b-mxfp8");
        oc.set_effort(Ollama, Some("low".into()));
        assert_eq!(oc.effort_for_preset(Ollama), Some("low"));
        // The switch leaves Qwen3.8's level behind: V4 Pro gets its auto-map.
        oc.set_model(Ollama, "deepseek-v4-pro:cloud");
        assert_eq!(oc.effort_for_preset(Ollama), None);
        oc.set_effort(Ollama, Some("high".into()));
        oc.set_model(Ollama, "qwen3.8:27b-mxfp8");
        assert_eq!(oc.effort_for_preset(Ollama), Some("low"));
        oc.set_model(Ollama, "deepseek-v4-pro:cloud");
        assert_eq!(oc.effort_for_preset(Ollama), Some("high"));
        // LM Studio keeps its own.
        assert_eq!(oc.effort_for_preset(LmStudio), None);
    }

    #[test]
    fn a_level_stored_the_old_way_stays_with_the_model_it_was_set_for() {
        use crate::provider::openai_compat::OpenAiCompatPreset::Ollama;
        // An instance from before levels were kept per model.
        let mut oc = OpenAiCompatConfig {
            ollama_model: "qwen3.8:27b-mxfp8".into(),
            ollama_effort: Some("low".into()),
            ..Default::default()
        };
        assert_eq!(oc.effort_for_preset(Ollama), Some("low"));
        oc.set_model(Ollama, "deepseek-v4-pro:cloud");
        assert_eq!(oc.effort_for_preset(Ollama), None);
        assert!(oc.ollama_effort.is_none());
        oc.set_model(Ollama, "qwen3.8:27b-mxfp8");
        assert_eq!(oc.effort_for_preset(Ollama), Some("low"));
    }

    #[test]
    fn effort_reset_clears_the_active_models_level_only() {
        use crate::provider::openai_compat::OpenAiCompatPreset::Ollama;
        let mut oc = OpenAiCompatConfig::default();
        oc.set_model(Ollama, "a");
        oc.set_effort(Ollama, Some("low".into()));
        oc.set_model(Ollama, "b");
        oc.set_effort(Ollama, Some("high".into()));
        oc.set_effort(Ollama, None);
        assert_eq!(oc.effort_for_preset(Ollama), None);
        oc.set_model(Ollama, "a");
        assert_eq!(oc.effort_for_preset(Ollama), Some("low"));
    }

    #[test]
    fn a_level_set_before_any_model_applies_to_the_first_one_chosen() {
        use crate::provider::openai_compat::OpenAiCompatPreset::Ollama;
        let mut oc = OpenAiCompatConfig::default();
        oc.set_effort(Ollama, Some("medium".into()));
        oc.set_model(Ollama, "qwen3.8:27b-mxfp8");
        assert_eq!(oc.effort_for_preset(Ollama), Some("medium"));
        // The next switch files it under that model.
        oc.set_model(Ollama, "glm-5.4:cloud");
        assert_eq!(oc.effort_for_preset(Ollama), None);
        oc.set_model(Ollama, "qwen3.8:27b-mxfp8");
        assert_eq!(oc.effort_for_preset(Ollama), Some("medium"));
    }

    #[test]
    fn guardian_secrets_and_private_hosts_are_serde_additive() {
        // Absent on an old document; present and round-tripping when set.
        let old = json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test", "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3, "kg_traversal_depth_ceiling": 5, "kg_edge_candidate_limit": 50,
        });
        let cfg: SystemConfig = serde_json::from_value(old).unwrap();
        assert!(cfg.guardian_secrets.is_none() && cfg.guardian_private_hosts.is_none());
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("guardian_secrets") && !text.contains("guardian_private_hosts"));
        let mut cfg = cfg;
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("authorization".to_string(), "Bearer t".to_string());
        let mut secrets = std::collections::BTreeMap::new();
        secrets.insert("gitlab.ops.example".to_string(), headers);
        cfg.guardian_secrets = Some(secrets);
        cfg.guardian_private_hosts = Some(vec!["gitlab.ops.example".into()]);
        let back: SystemConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.guardian_secrets.unwrap()["gitlab.ops.example"]["authorization"], "Bearer t");
        assert_eq!(back.guardian_private_hosts.unwrap(), vec!["gitlab.ops.example".to_string()]);
    }

    #[test]
    fn git_tokens_serde_additive_round_trip() {
        // `/git-token` config field: same additive-Option pattern.
        let doc = json!({
            "name": "Embra",
            "api_key": "k",
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test",
            "kg_temporal_window_secs": 1800,
            "kg_max_traversal_depth": 3,
            "kg_traversal_depth_ceiling": 5,
            "kg_edge_candidate_limit": 50,
            "api_provider": "anthropic",
        });
        let cfg: SystemConfig = serde_json::from_value(doc).unwrap();
        assert!(cfg.git_tokens.is_none());

        let json = serde_json::to_value(&cfg).unwrap();
        assert!(
            json.get("git_tokens").is_none(),
            "None should serialize as absent (skip_serializing_if): {json:?}"
        );

        let mut cfg = cfg;
        let mut tokens = std::collections::BTreeMap::new();
        tokens.insert("gitlab.example.com".to_string(), "glpat-x".to_string());
        cfg.git_tokens = Some(tokens);
        let json = serde_json::to_value(&cfg).unwrap();
        let back: SystemConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            back.git_tokens.unwrap().get("gitlab.example.com").map(|s| s.as_str()),
            Some("glpat-x")
        );
    }
}

#[cfg(test)]
mod redact_tests {
    use super::{key_summary, legacy_mirror_of, redact};
    use crate::provider::ProviderKind;

    /// While OpenAI leads, the legacy key field and its file hold nothing: a
    /// release from before OpenAI reads them as Anthropic's key and would
    /// send OpenAI's to Anthropic. Anthropic and Gemini keep theirs there,
    /// and a preset, which takes no key, writes none. The two writers of
    /// the field, the swap and the wizard, go through `legacy_mirror_of`.
    #[test]
    fn a_swap_to_openai_leaves_no_key_where_an_older_release_looks() {
        for kind in ProviderKind::ALL {
            let mirrored = legacy_mirror_of(kind, "stand-in-key");
            match kind {
                ProviderKind::Anthropic | ProviderKind::Gemini => assert_eq!(mirrored, "stand-in-key", "{kind:?}"),
                ProviderKind::OpenAi | ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => {
                    assert_eq!(mirrored, "", "{kind:?}")
                }
            }
        }
        let swap = include_str!("../grpc_service/provider_setup.rs");
        assert!(swap.contains("cfg.api_key = config::legacy_mirror_of(target, &target_key);"), "the swap");
        assert!(
            swap.contains(r#"config::write_credential_state("/embra/state/api_key", &cfg.api_key);"#),
            "the swap's file holds what the field holds"
        );
        assert_eq!(swap.matches("cfg.api_key =").count(), 1, "one writer of the field in the swap's file");
        let wizard = include_str!("mod.rs");
        assert!(wizard.contains("api_key: legacy_mirror_of(provider_kind, &api_key),"), "the wizard");
        assert!(
            wizard.contains("write_credential_state(per_provider_state_path, config.key_for(provider_kind).unwrap_or(\"\"))"),
            "the wizard's own file holds the provider's key, not the mirror"
        );
        // OpenAI's key is read from its own field alone.
        let mut cfg = super::tests_support::minimal_cfg();
        cfg.api_provider = "openai".into();
        cfg.api_key = "sk-left-behind".into();
        assert_eq!(cfg.key_for(ProviderKind::OpenAi), None, "never the legacy field");
        cfg.openai_api_key = Some("sk-its-own".into());
        assert_eq!(cfg.key_for(ProviderKind::OpenAi), Some("sk-its-own"));
    }

    #[test]
    fn redact_replaces_the_credential_fields_and_keeps_the_rest() {
        let doc = serde_json::json!({
            "name": "Embra", "api_provider": "gemini", "api_key": "sk-0123456789",
            "anthropic_api_key": "", "gemini_api_key": "AIza0123456789", "openai_api_key": "sk-openai-0123",
            "github_token": "ghp_0123456789",
            "git_tokens": {"a.example": "glpat-1", "b.example": "glpat-2"},
            "guardian_secrets": {"h.example": {"Authorization": "Bearer t", "X-Key": "k"}},
            "kg_temporal_window_secs": 1800,
            "openai_compat": {"ollama_endpoint": "http://user:opensesame@ollama.example:11434", "lm_studio_endpoint": "http://studio.example:1234", "ollama_model": "m"},
        });
        let out = redact(doc);
        // An endpoint stays, less the user and the password it may carry.
        assert_eq!(out["openai_compat"], serde_json::json!({"ollama_endpoint": "http://ollama.example:11434", "lm_studio_endpoint": "http://studio.example:1234", "ollama_model": "m"}));
        assert_eq!(out["name"], "Embra");
        assert_eq!(out["api_provider"], "gemini");
        assert_eq!(out["kg_temporal_window_secs"], 1800);
        assert_eq!(out["api_key"], "[redacted]");
        assert_eq!(out["anthropic_api_key"], "", "an empty field hides nothing and stays empty");
        assert_eq!(out["gemini_api_key"], "[redacted]");
        assert_eq!(out["openai_api_key"], "[redacted]");
        assert_eq!(out["github_token"], "[redacted]");
        assert_eq!(out["git_tokens"]["a.example"], "[redacted]");
        assert_eq!(out["git_tokens"]["b.example"], "[redacted]");
        assert_eq!(out["guardian_secrets"]["h.example"]["Authorization"], "[redacted]");
        assert_eq!(out["guardian_secrets"]["h.example"]["X-Key"], "[redacted]");
        let text = out.to_string();
        for secret in ["sk-0123", "AIza0123", "sk-openai", "ghp_0123", "glpat-", "Bearer t", "\"k\""] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }

    #[test]
    fn the_key_summary_never_cuts_a_character() {
        assert_eq!(key_summary("sk-ant-api03-abcd"), "17 characters, ending …abcd");
        assert_eq!(key_summary("ключ"), "4 characters, ending …ключ");
        assert_eq!(key_summary("é"), "1 characters, ending …é");
        assert_eq!(key_summary(""), "0 characters, ending …");
    }
}

#[cfg(test)]
mod stored_config_tests {
    use super::{load_config, stored_config, Stored};
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const DOC: &str = "/config.system/docs/config";
    const QUERY: &str = "/config.system/query";

    fn stored() -> serde_json::Value {
        serde_json::json!({"name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "", "created_at": "", "version": "", "api_provider": "openai", "openai_api_key": "sk-made-up"})
    }

    async fn database(doc: ResponseTemplate, query: ResponseTemplate) -> (MockServer, WardsonDbClient) {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path(DOC)).respond_with(doc).mount(&server).await;
        Mock::given(method("POST")).and(path(QUERY)).respond_with(query).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        (server, db)
    }

    fn data(value: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": value, "meta": {}}))
    }

    /// The stored configuration is one of three things, and a read that
    /// failed is none of them. Any failure read as "no configuration": a
    /// console that attached while the database did not answer was shown
    /// the first boot's setup, and a turn ran on the boot's defaults, which
    /// name Anthropic whatever provider the boot's key is of (the second
    /// look, 2026-12-17).
    #[tokio::test]
    async fn a_read_that_failed_is_no_first_boot() {
        // It is there.
        let (_server, db) = database(data(stored()), ResponseTemplate::new(500)).await;
        let Stored::Config(config) = stored_config(&db).await.unwrap() else { panic!("the configuration") };
        assert_eq!((config.api_provider.as_str(), config.version.as_str()), ("openai", env!("CARGO_PKG_VERSION")), "read, with the build's own facts");
        // Under its older shape: no document of that id, and the collection's first.
        let (_server, db) = database(ResponseTemplate::new(404), data(serde_json::json!([stored()]))).await;
        assert!(matches!(stored_config(&db).await.unwrap(), Stored::Config(_)));
        // The database answers and holds none: its collection is empty, or is not there.
        let (_server, db) = database(ResponseTemplate::new(404), data(serde_json::json!([]))).await;
        assert!(matches!(stored_config(&db).await.unwrap(), Stored::Absent));
        let (_server, db) = database(ResponseTemplate::new(404), ResponseTemplate::new(404).set_body_string("COLLECTION_NOT_FOUND")).await;
        assert!(matches!(stored_config(&db).await.unwrap(), Stored::Absent));
        assert_eq!(load_config(&db).await.unwrap_err().to_string(), "No system config found");
        // A read that failed says nothing of what is stored.
        let (_server, db) = database(ResponseTemplate::new(503).set_body_string("busy"), ResponseTemplate::new(503).set_body_string("busy")).await;
        let failed = stored_config(&db).await.expect_err("the database did not answer");
        assert!(failed.to_string().contains("503"), "{failed}");
        let (_server, db) = database(ResponseTemplate::new(404), ResponseTemplate::new(500).set_body_string("broken")).await;
        assert!(stored_config(&db).await.is_err(), "no document of that id, and the collection could not be asked");
        let (_server, db) = database(ResponseTemplate::new(503).set_body_string("busy"), ResponseTemplate::new(404)).await;
        let failed = stored_config(&db).await.expect_err("the document could not be read, whatever the collection's answer");
        assert!(failed.to_string().contains("503") && failed.to_string().contains("busy"), "the read's own failure is the one said: {failed}");
        let nowhere = WardsonDbClient::from_url("http://127.0.0.1:9");
        assert!(stored_config(&nowhere).await.is_err(), "nothing answers at all");
        // A read that failed and then a collection that answers: what the collection says.
        let (_server, db) = database(ResponseTemplate::new(503), data(serde_json::json!([stored()]))).await;
        assert!(matches!(stored_config(&db).await.unwrap(), Stored::Config(_)));
        // A document this build does not read is neither absent nor a failed read.
        let (_server, db) = database(data(serde_json::json!({"name": 7})), ResponseTemplate::new(500)).await;
        let Stored::Unread(why) = stored_config(&db).await.unwrap() else { panic!("a document that does not read") };
        assert!(!why.is_empty());
        assert!(load_config(&db).await.is_err());
    }
}

#[cfg(test)]
mod save_config_tests {
    use super::{save_config, tests_support::minimal_cfg, SystemConfig, DEPLOYMENT_MODE};
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The fall-through to `update` is for a 409 alone; any other write
    /// failure is returned as itself, and no update is attempted (#61).
    #[tokio::test]
    async fn a_conflict_updates_and_any_other_write_failure_is_returned() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/config.system")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/config.system/docs"))
            .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/config.system/docs/config"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(0)
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        let err = save_config(&db, &minimal_cfg()).await.unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");
        server.verify().await;

        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/config.system")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/config.system/docs"))
            .respond_with(ResponseTemplate::new(409).set_body_string("DOCUMENT_CONFLICT"))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/config.system/docs/config"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        save_config(&db, &minimal_cfg()).await.unwrap();
        server.verify().await;
    }

    /// F-7: the document written carries the running build whatever the
    /// struct says (`minimal_cfg` says `"test"`), so no caller persists a
    /// stale string.
    #[tokio::test]
    async fn a_save_stamps_the_running_build_into_version() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/config.system")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/config.system/docs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": {"_id": "config"}, "meta": {}})))
            .mount(&server)
            .await;
        save_config(&WardsonDbClient::from_url(&server.uri()), &minimal_cfg()).await.unwrap();
        let written = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| !r.body.is_empty())
            .expect("one document was written");
        let body: serde_json::Value = serde_json::from_slice(&written.body).unwrap();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["_id"], "config");
    }

    /// The phase is stamped the same way: the document written carries the
    /// running build's whatever the struct says.
    #[tokio::test]
    async fn a_save_stamps_the_builds_phase_into_deployment_mode() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/config.system")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/config.system/docs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": {"_id": "config"}, "meta": {}})))
            .mount(&server)
            .await;
        let mut cfg = minimal_cfg();
        cfg.deployment_mode = "the phase of another build".into();
        save_config(&WardsonDbClient::from_url(&server.uri()), &cfg).await.unwrap();
        let written = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| !r.body.is_empty())
            .expect("one document was written");
        let body: serde_json::Value = serde_json::from_slice(&written.body).unwrap();
        assert_eq!(body["deployment_mode"], DEPLOYMENT_MODE);
    }

    /// The value is the pre-release part of the workspace version, the part
    /// a release is named with (`v0.24.0-phase2`), and a boot without a
    /// stored configuration carries it. A version without that part leaves
    /// the value empty, which no document should say: this is where a
    /// version of that form gets its answer.
    #[test]
    fn the_deployment_mode_is_the_phase_the_build_is_versioned_with() {
        let version = env!("CARGO_PKG_VERSION");
        assert!(!DEPLOYMENT_MODE.is_empty(), "the workspace version {version} has no pre-release part: decide what deployment_mode says");
        assert_eq!(version.split_once('-').map(|(_, phase)| phase), Some(DEPLOYMENT_MODE));
        let fallback = SystemConfig::boot_fallback("k".into(), "UTC".into());
        assert_eq!(fallback.deployment_mode, DEPLOYMENT_MODE);
        assert_eq!(fallback.version, version);
    }
}

#[cfg(test)]
mod update_tests {
    use super::{UpdateError, load_config, save_config, tests_support::minimal_cfg, update};
    use crate::db::mem::MemDb;

    /// The document holds every setting, and a command changes one of
    /// them. Two that had read it before either wrote it back undid one
    /// another: the second wrote what the first had changed as it was.
    #[tokio::test]
    async fn changes_made_at_the_same_time_all_stand() {
        let (_server, _mem, db) = MemDb::start().await;
        save_config(&db, &minimal_cfg()).await.unwrap();
        let (name, cap, zone, model, shown) = tokio::join!(
            update(&db, |cfg| cfg.name = "Aster".into()),
            update(&db, |cfg| cfg.max_tool_iterations = Some(40)),
            update(&db, |cfg| cfg.timezone = "Europe/Paris".into()),
            update(&db, |cfg| cfg.anthropic_model = Some("opus-5.6".into())),
            update(&db, |cfg| cfg.show_reasoning = Some(false)),
        );
        for made in [name, cap, zone, model, shown] {
            made.expect("the change is stored");
        }
        let stored = load_config(&db).await.unwrap();
        assert_eq!(
            (stored.name.as_str(), stored.max_tool_iterations, stored.timezone.as_str(), stored.anthropic_model.as_deref(), stored.show_reasoning),
            ("Aster", Some(40), "Europe/Paris", Some("opus-5.6"), Some(false))
        );
    }

    /// What is given back is what is stored, with what the change says of
    /// itself. A change that leaves the settings as they are is not
    /// written, so a command that only looks may ask this way too.
    #[tokio::test]
    async fn a_change_gives_back_what_is_stored_and_one_that_changes_nothing_is_not_written() {
        let (_server, mem, db) = MemDb::start().await;
        let nothing = update(&db, |cfg| cfg.name = "Aster".into()).await.expect_err("nothing is stored");
        assert!(matches!(nothing, UpdateError::Read(_)) && nothing.to_string().starts_with("failed to load config: "), "{nothing}");
        assert!(!mem.has("config.system"), "and nothing is made of it");

        save_config(&db, &minimal_cfg()).await.unwrap();
        let (stored, before) = update(&db, |cfg| std::mem::replace(&mut cfg.name, "Aster".into())).await.unwrap();
        assert_eq!((stored.name.as_str(), before.as_str()), ("Aster", "Embra"));
        assert_eq!(mem.docs("config.system")[0]["name"], "Aster");

        mem.fail_writes("config.system", true);
        let (stored, ()) = update(&db, |cfg| cfg.name = "Aster".into()).await.expect("nothing is written");
        assert_eq!(stored.name, "Aster");
        let refused = update(&db, |cfg| cfg.name = "Embra".into()).await.expect_err("the write is refused");
        assert!(matches!(refused, UpdateError::Write(_)) && refused.to_string().starts_with("failed to save: "), "{refused}");
        assert_eq!(mem.docs("config.system")[0]["name"], "Aster");
    }
}

#[cfg(test)]
mod load_config_tests {
    use super::{load_config, tests_support::minimal_cfg, DEPLOYMENT_MODE};
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// F-7: a stored config whose `version` predates the running build is
    /// refreshed to `CARGO_PKG_VERSION` on load, so no reader sees a version
    /// that disagrees with the binary it configures.
    #[tokio::test]
    async fn load_refreshes_a_stale_version_to_the_running_build() {
        let mut doc = serde_json::to_value(minimal_cfg()).unwrap();
        doc["version"] = serde_json::json!("0.5.0-phase1");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/config.system/docs/config"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": doc, "meta": {}})))
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        let cfg = load_config(&db).await.unwrap();
        assert_eq!(cfg.version, env!("CARGO_PKG_VERSION"));
    }

    /// The phase follows: a stored config that says `phase1`, as the
    /// document of every instance did, reads as the running build's.
    #[tokio::test]
    async fn load_refreshes_a_stale_deployment_mode_to_the_builds_phase() {
        let stale = "phase1";
        assert_ne!(DEPLOYMENT_MODE, stale, "the stored value has to differ from the build's for this to prove anything");
        let mut doc = serde_json::to_value(minimal_cfg()).unwrap();
        doc["deployment_mode"] = serde_json::json!(stale);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/config.system/docs/config"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "data": doc, "meta": {}})))
            .mount(&server)
            .await;
        let db = WardsonDbClient::from_url(&server.uri());
        let cfg = load_config(&db).await.unwrap();
        assert_eq!(cfg.deployment_mode, DEPLOYMENT_MODE);
    }
}

#[cfg(test)]
mod wizard_channel_tests {
    use super::run_config_wizard_grpc;
    use crate::db::WardsonDbClient;
    use embra_common::proto::brain::{
        conversation_response, ConversationResponse, SetupFieldType, SetupPrompt,
    };
    use tokio::sync::mpsc;

    /// #61: a client that disconnects during setup ends the wizard with an
    /// error naming the step it was on; it neither defaults its way through
    /// the steps nor spins on a closed channel. Nothing before the first
    /// answer reaches the database, so the address is never dialed.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_wizard_at_the_step_it_was_on() {
        let (tx, _prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        drop(answers);
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let err = run_config_wizard_grpc(&tx, &mut response_rx, &db).await.unwrap_err().to_string();
        assert!(err.contains("setup channel closed during the name step"), "{err}");
    }

    /// The same past the name, the gateway and the provider steps: a client
    /// gone at the API-key step ends the wizard naming that step (the
    /// verification of 2026-10-24 found the guard above exercised the name
    /// step alone).
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_wizard_at_the_api_key_step() {
        let (tx, _prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        answers.send("Embra".to_string()).await.unwrap();
        answers.send(crate::setup::wizard::GATEWAY_DIRECT.to_string()).await.unwrap();
        answers.send(super::PROVIDER_WIZARD_LABELS[0].to_string()).await.unwrap();
        drop(answers);
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let err = run_config_wizard_grpc(&tx, &mut response_rx, &db).await.unwrap_err().to_string();
        assert!(err.contains("setup channel closed during the API key step"), "{err}");
    }

    /// #20: the key is asked for with the `Secret` field type, so no client
    /// shows what the operator types or echoes it afterwards.
    #[tokio::test]
    async fn the_api_key_step_asks_with_a_secret_field() {
        let (tx, mut prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        answers.send("Embra".to_string()).await.unwrap();
        answers.send(crate::setup::wizard::GATEWAY_DIRECT.to_string()).await.unwrap();
        answers.send(super::PROVIDER_WIZARD_LABELS[0].to_string()).await.unwrap();
        drop(answers);
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let _ = run_config_wizard_grpc(&tx, &mut response_rx, &db).await;
        drop(tx);
        let mut last = None;
        while let Ok(Ok(r)) = prompts.try_recv() {
            if let Some(conversation_response::ResponseType::Setup(p)) = r.response_type {
                last = Some(p);
            }
        }
        let key_prompt = last.expect("the wizard asked for the key");
        assert!(key_prompt.prompt.contains("API key"), "{}", key_prompt.prompt);
        assert_eq!(key_prompt.field_type, SetupFieldType::Secret as i32);
    }

    /// No STATE: the console login asks nothing.
    fn no_login() -> crate::login::Login {
        crate::login::Login::at("/nonexistent/embra-console-login", "/nonexistent/embra-console-lock")
    }

    /// A machine whose image carries no licence text: the wizard asks
    /// nothing about it. The tests that are not about the licence run on
    /// one.
    fn no_license() -> crate::license::License {
        crate::license::License::at("/nonexistent/embra-license-text", "/nonexistent/embra-license-acceptance")
    }

    /// The setup ends with a provider. Nobody else asks for a look at it: the
    /// pill and `/status` would say "not configured" of it until the next
    /// check, five minutes later. Read in the source: a permit of the
    /// probe's belongs to the one test that takes it.
    #[test]
    fn the_end_of_the_setup_asks_for_a_probe() {
        let source = include_str!("mod.rs");
        let saved = source.find("info!(\"Config wizard complete, saved to WardSONDB\");").expect("where the setup is saved");
        let rest = &source[saved..];
        assert!(rest[..rest.find("\n}\n").expect("the function's end")].contains("crate::provider::health::request_probe();"));
    }

    /// The first boot asks for the console login after the licence and
    /// before the name: set a passphrase (asked twice, as secrets) or none on
    /// this machine; the record is on STATE and the passphrase checks
    /// against it. A wizard that starts again finds the record and asks
    /// nothing, and a machine without STATE is asked nothing at all.
    #[tokio::test]
    async fn the_first_boot_sets_the_passphrase_after_the_license_and_before_the_name() {
        use crate::grpc_service::login::{AGAIN_PROMPT, NEW_PROMPT, NO_LOGIN, QUESTION, SET_ONE};
        use embra_boot::console_login::{Idle, Standing};
        let (_root, the_license) = crate::license::test_support::machine("config-wizard-login", true);
        let (_native_root, env) = crate::native_model::test_support::machine("config-wizard-login");
        let jobs = crate::native_model::jobs::Jobs::default();
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let (login, _login_root) = crate::login::test_support::scratch("wizard");
        let run = |answers: Vec<&'static str>, login: crate::login::Login| {
            let (env, jobs, db, the_license) = (env.clone(), jobs.clone(), &db, &the_license);
            async move {
                let (tx, mut prompts) = mpsc::channel(256);
                let (answer_tx, mut response_rx) = mpsc::channel::<String>(64);
                for answer in answers {
                    answer_tx.send(answer.to_string()).await.unwrap();
                }
                drop(answer_tx);
                let err = super::run_config_wizard_with(&tx, &mut response_rx, db, &env, &jobs, the_license, &login).await.unwrap_err().to_string();
                drop(tx);
                let mut frames = Vec::new();
                while let Some(Ok(f)) = prompts.recv().await {
                    frames.push(f);
                }
                (err, frames)
            }
        };
        let accept = "I accept the license";
        // Accepted; the login's question, then nobody answers.
        let (err, frames) = run(vec![accept], login.clone()).await;
        assert!(err.contains("setup channel closed during the console login step"), "{err}");
        let asked = setup_prompts(&frames);
        assert_eq!(asked.len(), 2, "the licence's question, then the login's");
        assert_eq!(asked[1].field_type, SetupFieldType::Selector as i32);
        assert_eq!(asked[1].prompt, QUESTION);
        assert_eq!(asked[1].options, [SET_ONE, NO_LOGIN], "no later at a first boot");
        // A passphrase, twice: secrets, then the name.
        let (err, frames) = run(vec![SET_ONE, "  open sesame now ", "open sesame now"], login.clone()).await;
        assert!(err.contains("setup channel closed during the name step"), "{err}");
        let asked = setup_prompts(&frames);
        let shape: Vec<(i32, &str)> = asked.iter().map(|p| (p.field_type, p.prompt.as_str())).collect();
        assert_eq!(
            shape,
            [
                (SetupFieldType::Selector as i32, QUESTION),
                (SetupFieldType::Secret as i32, NEW_PROMPT),
                (SetupFieldType::Secret as i32, AGAIN_PROMPT),
                (SetupFieldType::Text as i32, "What would you like to name your intelligence?"),
            ],
            "the licence is settled already, so the login comes first, then the name"
        );
        let Standing::Set { idle, .. } = login.standing() else { panic!("a passphrase is set: {:?}", login.standing()) };
        assert_eq!(idle, Idle::After(30));
        assert_eq!(login.check("open sesame now").await, crate::login::Checked::Right);
        // A wizard that starts again asks nothing of the login.
        let (_, frames) = run(vec![], login.clone()).await;
        assert!(setup_prompts(&frames).iter().all(|p| p.prompt != QUESTION));
        // No login on this machine: the record says off.
        let (off, _off_root) = crate::login::test_support::scratch("wizard-off");
        let (err, _) = run(vec![NO_LOGIN], off.clone()).await;
        assert!(err.contains("setup channel closed during the name step"), "{err}");
        assert!(matches!(off.standing(), Standing::Off { .. }));
        // A machine without STATE is asked nothing: the name follows the licence.
        let (fresh_root, fresh_license) = crate::license::test_support::machine("config-wizard-login-nostate", true);
        let _ = fresh_root;
        let (tx, mut prompts) = mpsc::channel(256);
        let (answer_tx, mut response_rx) = mpsc::channel::<String>(64);
        answer_tx.send(accept.to_string()).await.unwrap();
        drop(answer_tx);
        let err = super::run_config_wizard_with(&tx, &mut response_rx, &db, &env, &jobs, &fresh_license, &no_login()).await.unwrap_err().to_string();
        drop(tx);
        let mut frames = Vec::new();
        while let Some(Ok(f)) = prompts.recv().await {
            frames.push(f);
        }
        assert!(err.contains("setup channel closed during the name step"), "{err}");
        assert!(setup_prompts(&frames).iter().all(|p| p.prompt != QUESTION), "no STATE, no question");
    }

    /// The first boot asks about the licence before the name: the notice
    /// and a question whose first answer accepts nothing, no default. The
    /// setup waits at the question: the refusing answer leaves the console
    /// free for a command, any other line brings the question again, the
    /// showing answer shows the whole text and asks, and the accepting
    /// answer is recorded on STATE as given at the first boot; then comes
    /// the name. A wizard that starts again finds the record and asks
    /// nothing.
    #[tokio::test]
    async fn the_first_boot_asks_about_the_license_before_the_name() {
        use crate::license::{self, Standing};
        let (root, the_license) = license::test_support::machine("config-wizard", true);
        let (_native_root, env) = crate::native_model::test_support::machine("config-wizard-license");
        let jobs = crate::native_model::jobs::Jobs::default();
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let run = |answers: Vec<&'static str>| {
            let (env, jobs, db, the_license) = (env.clone(), jobs.clone(), &db, &the_license);
            async move {
                let (tx, mut prompts) = mpsc::channel(256);
                let (answer_tx, mut response_rx) = mpsc::channel::<String>(64);
                for answer in answers {
                    answer_tx.send(answer.to_string()).await.unwrap();
                }
                drop(answer_tx);
                let err = super::run_config_wizard_with(&tx, &mut response_rx, db, &env, &jobs, the_license, &no_login()).await.unwrap_err().to_string();
                drop(tx);
                let mut frames = Vec::new();
                while let Some(Ok(f)) = prompts.recv().await {
                    frames.push(f);
                }
                (err, frames)
            }
        };

        // Nobody answers: the setup is at the licence's question, its first.
        let (err, frames) = run(vec![]).await;
        assert!(err.contains("setup channel closed during the license step"), "{err}");
        let asked = setup_prompts(&frames);
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].field_type, SetupFieldType::Selector as i32);
        assert_eq!(asked[0].options, ["I do not accept", "Show the full text", "I accept the license"], "the refusing answer first: Enter alone accepts nothing");
        assert_eq!(asked[0].default_value, "", "no default");
        assert!(asked[0].prompt.starts_with("embraOS is licensed, not sold, under the embraOS Proprietary License,\nVersion "), "{}", asked[0].prompt);
        assert!(asked[0].prompt.ends_with("/license shows the full text.\n\nDo you accept the embraOS Proprietary License?"), "{}", asked[0].prompt);

        // Declined: told so, with no list of choices after it, and the setup waits.
        let (err, frames) = run(vec!["I do not accept"]).await;
        assert!(err.contains("setup channel closed during the license step"), "{err}");
        assert_eq!(setup_prompts(&frames).len(), 1, "the console is free for a command");
        assert_eq!(system_texts(&frames).last().map(String::as_str), Some(license::NOT_ACCEPTED_AT_FIRST_BOOT));

        // Declined, a line that is no answer, the text asked for: still at the question, nothing recorded.
        let (err, frames) = run(vec!["I do not accept", "", "Embra", "Show the full text"]).await;
        assert!(err.contains("setup channel closed during the license step"), "{err}");
        assert_eq!(setup_prompts(&frames).len(), 4, "the question, and again after each line but the refusing one");
        assert!(setup_prompts(&frames).iter().all(|p| p.prompt.ends_with("Do you accept the embraOS Proprietary License?")), "the name is not asked");
        let said = system_texts(&frames);
        assert_eq!(said.iter().filter(|t| t.as_str() == license::NOT_ACCEPTED_AT_FIRST_BOOT).count(), 1);
        assert!(said.iter().any(|t| t.starts_with("embraOS PROPRIETARY LICENSE\n")), "the whole text was shown");
        assert!(matches!(the_license.standing(), Standing::Open(_)));
        assert!(!root.join("state").exists(), "nothing was recorded");

        // Accepted: recorded, and the name is asked next.
        let (err, frames) = run(vec!["I accept the license", "Embra"]).await;
        assert!(err.contains("setup channel closed"), "{err}");
        let asked = setup_prompts(&frames);
        assert!(asked[0].prompt.ends_with("Do you accept the embraOS Proprietary License?"));
        assert_eq!(asked[1].prompt, "What would you like to name your intelligence?");
        assert!(system_texts(&frames).iter().any(|t| t.starts_with("Accepted on this machine and recorded: the embraOS Proprietary License, Version ")));
        let Standing::Accepted(accepted) = the_license.standing() else { panic!("the acceptance was recorded") };
        assert_eq!(accepted.by, "wizard");

        // A wizard that starts again (a console that came back, a restart at the confirmation): nothing is asked of it.
        let (_, frames) = run(vec!["Embra"]).await;
        assert_eq!(setup_prompts(&frames)[0].prompt, "What would you like to name your intelligence?");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A bearer token is in effect once it is stored, for the calls of this
    /// run and not from the next start on: with the file on STATE alone,
    /// every call of Learning Mode was refused until a restart, and the token
    /// was in no set of stored secrets. A file that cannot be written or
    /// removed is said, and the environment follows all the same.
    #[test]
    fn a_bearer_token_is_in_effect_once_it_is_stored() {
        use super::{bearer_not_kept, keep_credential};
        let root = std::env::temp_dir().join(format!("embra-bearer-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let (file, name) = (root.join("bearer_stand_in"), "EMBRA_A_BEARER_OF_THIS_TEST");
        let path = file.to_str().unwrap();
        keep_credential(path, name, Some("a-made-up-token")).unwrap();
        assert_eq!((std::fs::read_to_string(&file).unwrap().as_str(), std::env::var(name).as_deref()), ("a-made-up-token", Ok("a-made-up-token")));
        for none in [None, Some("")] {
            keep_credential(path, name, none).unwrap();
            assert!(!file.exists() && std::env::var(name).is_err(), "and none is stored twice without a complaint");
        }
        // STATE does not take it: a directory of its name.
        std::fs::create_dir(&file).unwrap();
        std::fs::write(file.join("something"), "x").unwrap();
        assert!(keep_credential(path, name, Some("a-made-up-token")).is_err());
        assert_eq!(std::env::var(name).as_deref(), Ok("a-made-up-token"), "this run uses it");
        assert!(keep_credential(path, name, None).is_err());
        assert!(std::env::var(name).is_err());
        std::fs::remove_dir_all(&root).unwrap();

        let (ollama, e) = (crate::provider::openai_compat::OpenAiCompatPreset::Ollama, std::io::Error::other("it is full"));
        assert_eq!(bearer_not_kept(ollama, true, &e), "The bearer token could not be written to STATE (it is full). It is used until the next restart, which goes by what STATE holds then; /provider --setup ollama stores it again.");
        assert_eq!(
            bearer_not_kept(ollama, false, &e),
            "The stored bearer token could not be removed from STATE (it is full). It is not used until the next restart, which reads it again; /provider --setup ollama removes it."
        );

        // The wizard stores it before it asks for the probe, and both ways
        // to set one go through the one function.
        let wizard = include_str!("mod.rs").split("#[cfg(test)]").next().unwrap();
        let at = |what: &str| wizard.find(what).unwrap_or_else(|| panic!("{what}"));
        assert!(at("match keep_bearer(setup.preset, token) {") < at("    // The probe found nothing to look at until now.\n"));
        assert!(include_str!("../grpc_service/provider_setup.rs").contains("config::keep_bearer(state.preset, bearer.as_deref())"));
    }

    /// The native answer (experimental) asks neither a provider nor a key:
    /// after the routing question come the model, the timezone and the
    /// confirmation, whose summary names the model. The record embrad
    /// follows asks for the model by then. Another answer after a restart
    /// asks for none again, and the way back at the model question asks the
    /// routing question again.
    #[tokio::test]
    async fn the_native_answer_asks_no_provider_and_no_key_and_another_answer_takes_the_model_back() {
        use crate::native_model::test_support::{install, machine};
        use crate::setup::wizard::{GATEWAY_DIRECT, NATIVE_BACK, ROUTING_NATIVE};
        use embra_boot::native_model::{self as native, Wanted};
        let (_root, env) = machine("config-wizard-native");
        let first = native::by_id("qwen3.8-27b").unwrap();
        install(first, &env);
        let jobs = crate::native_model::jobs::Jobs::default();
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let run = |answers: Vec<&'static str>| {
            let (env, jobs, db) = (env.clone(), jobs.clone(), &db);
            async move {
                let (tx, mut prompts) = mpsc::channel(64);
                let (answer_tx, mut response_rx) = mpsc::channel::<String>(64);
                for answer in answers {
                    answer_tx.send(answer.to_string()).await.unwrap();
                }
                drop(answer_tx);
                let err = super::run_config_wizard_with(&tx, &mut response_rx, db, &env, &jobs, &no_license(), &no_login()).await.unwrap_err().to_string();
                drop(tx);
                let mut frames = Vec::new();
                while let Some(Ok(f)) = prompts.recv().await {
                    frames.push(f);
                }
                (err, frames)
            }
        };

        // The console leaves at the confirmation, which keeps the save and
        // the STATE writes out of the test.
        let (err, frames) = run(vec!["Embra", ROUTING_NATIVE, "qwen3.8-27b", "UTC"]).await;
        assert!(err.contains("setup channel closed during the confirmation step"), "{err}");
        let asked: Vec<&str> = setup_prompts(&frames).iter().map(|p| p.prompt.split(['.', '?', '(']).next().unwrap_or_default().trim()).collect();
        assert_eq!(
            asked,
            ["What would you like to name your intelligence", "Reach the AI providers directly, through WSDS Local AI Gateway, or run a model natively on this machine", "Select a native model", "What timezone are you in", "Configuration summary:\n  Name: Embra\n  Gateway: none\n  Provider: Native"],
            "no provider question and no key question"
        );
        let confirm = setup_prompts(&frames).into_iter().last().expect("the confirmation");
        assert_eq!(confirm.field_type, SetupFieldType::Confirm as i32);
        assert!(
            confirm.prompt.contains("\n  Gateway: none\n  Provider: Native (experimental): qwen3.8-27b\n  API Key: none (a native model has no key)\n  Timezone: Etc/UTC\n"),
            "{}",
            confirm.prompt
        );
        assert!(system_texts(&frames).iter().any(|t| t == &crate::setup::wizard::native_notice()), "the notice was said");
        assert_eq!(native::read_settings(&env.settings), Ok(Some(Wanted::new(first))), "embrad loads the model while the setup goes on");

        // Restarted at the confirmation, and answered directly this time:
        // the record asks for none, and the provider is asked as ever.
        let (err, frames) = run(vec!["Embra", ROUTING_NATIVE, "qwen3.8-27b", "UTC", "No, restart setup", "Embra", GATEWAY_DIRECT]).await;
        assert!(err.contains("setup channel closed during the provider step"), "{err}");
        assert_eq!(setup_prompts(&frames).last().unwrap().prompt, "Which AI provider would you like to use?");
        assert_eq!(native::read_settings(&env.settings), Ok(None), "another answer takes the model back");

        // The way back at the model question: the routing question again.
        let (err, frames) = run(vec!["Embra", ROUTING_NATIVE, NATIVE_BACK, GATEWAY_DIRECT]).await;
        assert!(err.contains("setup channel closed during the provider step"), "{err}");
        let routing = setup_prompts(&frames).iter().filter(|p| p.prompt.starts_with("Reach the AI providers directly")).count();
        assert_eq!(routing, 2, "asked again after the way back");
        assert_eq!(native::read_settings(&env.settings), Ok(None));

        // A console that leaves at the native model question ends the wizard by that step's name.
        let (err, _) = run(vec!["Embra", ROUTING_NATIVE]).await;
        assert!(err.contains("setup channel closed during the native model step"), "{err}");
    }

    /// The gateway step and its endpoint step name themselves the same way.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_wizard_at_the_gateway_steps() {
        let (tx, _prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        answers.send("Embra".to_string()).await.unwrap();
        drop(answers);
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let err = run_config_wizard_grpc(&tx, &mut response_rx, &db).await.unwrap_err().to_string();
        assert!(err.contains("setup channel closed during the gateway step"), "{err}");

        let (tx, _prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        answers.send("Embra".to_string()).await.unwrap();
        answers.send(crate::setup::wizard::GATEWAY_THROUGH.to_string()).await.unwrap();
        drop(answers);
        let err = run_config_wizard_grpc(&tx, &mut response_rx, &db).await.unwrap_err().to_string();
        assert!(err.contains("setup channel closed during the gateway endpoint step"), "{err}");
    }

    fn setup_prompts(frames: &[ConversationResponse]) -> Vec<&SetupPrompt> {
        frames
            .iter()
            .filter_map(|f| match &f.response_type {
                Some(conversation_response::ResponseType::Setup(p)) => Some(p),
                _ => None,
            })
            .collect()
    }

    fn system_texts(frames: &[ConversationResponse]) -> Vec<String> {
        frames
            .iter()
            .filter_map(|f| match &f.response_type {
                Some(conversation_response::ResponseType::System(m)) => Some(m.content.clone()),
                _ => None,
            })
            .collect()
    }

    /// A refused gateway URL is asked again with `direct` as the default,
    /// and `direct` goes on to the provider step with no gateway.
    #[tokio::test]
    async fn a_refused_gateway_url_is_asked_again_and_direct_falls_back() {
        let (tx, mut prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        answers.send("Embra".to_string()).await.unwrap();
        answers.send(crate::setup::wizard::GATEWAY_THROUGH.to_string()).await.unwrap();
        answers.send("localhost".to_string()).await.unwrap();
        answers.send("direct".to_string()).await.unwrap();
        drop(answers);
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let err = run_config_wizard_grpc(&tx, &mut response_rx, &db).await.unwrap_err().to_string();
        assert!(err.contains("setup channel closed during the provider step"), "{err}");
        drop(tx);
        let mut frames = Vec::new();
        while let Some(Ok(f)) = prompts.recv().await {
            frames.push(f);
        }
        let texts = system_texts(&frames);
        assert!(texts.iter().any(|t| t.starts_with("Not a gateway URL:") && t.contains("beside the OS")), "{texts:?}");
        let ps = setup_prompts(&frames);
        let re_ask = ps.iter().find(|p| p.prompt.starts_with("Re-enter the gateway endpoint")).expect("the re-ask");
        assert_eq!(re_ask.default_value, "direct");
        assert_eq!(ps.last().unwrap().prompt, "Which AI provider would you like to use?");
    }

    /// An identified gateway carries the key check (`/anthropic/v1/models`
    /// at the gateway) and shows in the summary. The client drops at the
    /// confirmation step, which keeps the save and the STATE writes out of
    /// the test. `ANTHROPIC_API_KEY` must be unset, as the key-step guard
    /// above assumes.
    #[tokio::test]
    async fn an_identified_gateway_carries_the_key_check_and_the_summary() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};
        // On the host's own address: the gateway step refuses a loopback URL.
        let (server, uri) = crate::setup::wizard::test_support::reachable_mock_server().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).insert_header(crate::provider::gateway::GATEWAY_HEADER, "0.1.0"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/anthropic/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;
        let (tx, mut prompts) = mpsc::channel(64);
        let (answers, mut response_rx) = mpsc::channel::<String>(64);
        for answer in [
            "Embra",
            crate::setup::wizard::GATEWAY_THROUGH,
            uri.as_str(),
            super::PROVIDER_WIZARD_LABELS[0],
            "sk-test-key",
            "UTC",
        ] {
            answers.send(answer.to_string()).await.unwrap();
        }
        drop(answers);
        let db = WardsonDbClient::from_url("http://127.0.0.1:9");
        let err = run_config_wizard_grpc(&tx, &mut response_rx, &db).await.unwrap_err().to_string();
        assert!(err.contains("setup channel closed during the confirmation step"), "{err}");
        drop(tx);
        let mut frames = Vec::new();
        while let Some(Ok(f)) = prompts.recv().await {
            frames.push(f);
        }
        let texts = system_texts(&frames);
        assert!(texts.iter().any(|t| t.starts_with(&format!("WSDS Local AI Gateway 0.1.0 at {uri}."))), "{texts:?}");
        assert!(texts.iter().any(|t| t.ends_with("through the gateway…")), "{texts:?}");
        let confirm = setup_prompts(&frames).into_iter().last().expect("the confirmation");
        assert_eq!(confirm.field_type, SetupFieldType::Confirm as i32);
        assert!(confirm.prompt.contains(&format!("\n  Gateway: {uri}\n")), "{}", confirm.prompt);
        assert!(server.received_requests().await.unwrap().iter().any(|r| r.url.path() == "/anthropic/v1/models"));
    }
}

#[cfg(test)]
mod openai_compat_route_tests {
    use super::{OpenAiCompatConfig, PresetNotReady, ProviderGateway};
    use crate::provider::openai_compat::OpenAiCompatPreset::{LmStudio, Native, Ollama};

    fn gw(enabled: bool) -> ProviderGateway {
        ProviderGateway { url: "http://gw:4000".into(), enabled }
    }

    /// A model stored and no direct endpoint: routed through the gateway
    /// while it is on, refused with the way back while it is off, refused
    /// with the URL way when none is stored.
    #[test]
    fn a_model_alone_is_routed_while_the_gateway_is_on_and_refused_off() {
        let oc = OpenAiCompatConfig { ollama_model: "m".into(), ..Default::default() };
        assert_eq!(oc.for_preset_routed(Ollama, Some(&gw(true))), Ok(("http://gw:4000/ollama".to_string(), "m")));
        let off = oc.for_preset_routed(Ollama, Some(&gw(false))).unwrap_err();
        assert_eq!(off, PresetNotReady::NoDirectEndpoint { preset: Ollama, gateway_stored: true });
        assert_eq!(
            off.to_string(),
            "Ollama has no direct endpoint: it was set up through the provider gateway, which is off. \
             /local-ai-gateway on routes it through the gateway again; /provider --setup ollama stores a direct endpoint."
        );
        let gone = oc.for_preset_routed(Ollama, None).unwrap_err();
        assert_eq!(gone, PresetNotReady::NoDirectEndpoint { preset: Ollama, gateway_stored: false });
        assert!(gone.to_string().contains("no longer stored. /local-ai-gateway <url> stores one again;"), "{gone}");
        assert_eq!(oc.gateway_only_presets(), vec![Ollama]);
        assert_eq!(OpenAiCompatConfig::default().gateway_only_presets(), vec![]);
    }

    #[test]
    fn both_fields_give_the_endpoint_off_and_the_prefix_on() {
        let oc = OpenAiCompatConfig {
            lm_studio_endpoint: "http://mac:1234".into(),
            lm_studio_model: "qwen/qwen3.8-27b".into(),
            ..Default::default()
        };
        assert_eq!(oc.for_preset_routed(LmStudio, None), Ok(("http://mac:1234".to_string(), "qwen/qwen3.8-27b")));
        assert_eq!(oc.for_preset_routed(LmStudio, Some(&gw(false))), Ok(("http://mac:1234".to_string(), "qwen/qwen3.8-27b")));
        assert_eq!(oc.for_preset_routed(LmStudio, Some(&gw(true))), Ok(("http://gw:4000/lmstudio".to_string(), "qwen/qwen3.8-27b")));
        assert_eq!(oc.fields(LmStudio), ("http://mac:1234", "qwen/qwen3.8-27b"));
        assert!(oc.gateway_only_presets().is_empty());
    }

    #[test]
    fn a_native_model_keeps_its_own_base_whatever_the_gateway_is() {
        let base = embra_boot::native_model::BASE_URL;
        let none = OpenAiCompatConfig::default();
        assert_eq!(none.fields(Native), (base, ""));
        let unset = none.for_preset_routed(Native, Some(&gw(true))).unwrap_err();
        assert_eq!(unset, PresetNotReady::NoModel(Native));
        assert_eq!(
            unset.to_string(),
            "No native model is chosen. /native lists the models, and /native use <model> loads one (experimental)."
        );
        let oc = OpenAiCompatConfig { native_model: "qwen3.8-27b".into(), ..Default::default() };
        for gateway in [None, Some(gw(false)), Some(gw(true))] {
            assert_eq!(oc.for_preset_routed(Native, gateway.as_ref()), Ok((base.to_string(), "qwen3.8-27b")), "{gateway:?}");
        }
        assert!(oc.gateway_only_presets().is_empty(), "a native model is never the gateway's alone");
    }

    #[test]
    fn a_native_models_fields_are_absent_until_they_are_set() {
        let json = serde_json::to_value(OpenAiCompatConfig::default()).unwrap();
        for field in ["native_model", "native_effort_by_model", "native_context_by_model"] {
            assert!(json.get(field).is_none(), "{field}: {json}");
        }
        // A document from before these fields reads as none chosen.
        let old: OpenAiCompatConfig =
            serde_json::from_value(serde_json::json!({"ollama_endpoint": "http://o:11434", "ollama_model": "m"})).unwrap();
        assert_eq!((old.native_model.as_str(), old.native_effort_by_model.len(), old.native_context_by_model.len()), ("", 0, 0));

        let mut oc = OpenAiCompatConfig::default();
        oc.set_endpoint(Native, "http://elsewhere:1");
        assert_eq!(oc.fields(Native).0, embra_boot::native_model::BASE_URL, "a native model has no endpoint to store");
        oc.set_effort(Native, Some("low".into()));
        assert_eq!(oc.effort_for_preset(Native), None, "no model chosen: nothing to file a level under");
        oc.set_model(Native, "qwen3.8-27b");
        oc.set_effort(Native, Some("low".into()));
        oc.native_context_by_model.insert("qwen3.8-27b".into(), 32_768);
        assert_eq!(oc.effort_for_preset(Native), Some("low"));
        // Another model has its own level, and the first keeps its.
        oc.set_model(Native, "qwen4-35b-a3b");
        assert_eq!(oc.effort_for_preset(Native), None);
        oc.set_model(Native, "qwen3.8-27b");
        assert_eq!(oc.effort_for_preset(Native), Some("low"));
        // The server presets are untouched by any of it.
        assert_eq!((oc.fields(Ollama), oc.fields(LmStudio)), (("", ""), ("", "")));
        assert_eq!((oc.effort_for_preset(Ollama), oc.effort_for_preset(LmStudio)), (None, None));

        let json = serde_json::to_value(&oc).unwrap();
        assert_eq!(json["native_model"], "qwen3.8-27b");
        assert_eq!(json["native_effort_by_model"]["qwen3.8-27b"], "low");
        assert_eq!(json["native_context_by_model"]["qwen3.8-27b"], 32_768);
        let back: OpenAiCompatConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back.native_context_by_model.get("qwen3.8-27b"), Some(&32_768));
        assert_eq!(back.effort_for_preset(Native), Some("low"));
    }

    #[test]
    fn no_model_is_never_routed() {
        let oc = OpenAiCompatConfig { ollama_endpoint: "http://mac:11434".into(), ..Default::default() };
        for gateway in [None, Some(gw(true)), Some(gw(false))] {
            let err = oc.for_preset_routed(Ollama, gateway.as_ref()).unwrap_err();
            assert_eq!(err, PresetNotReady::NoModel(Ollama));
            assert_eq!(err.to_string(), "Ollama is not configured. /provider --setup ollama sets its endpoint and model.");
        }
        assert!(oc.gateway_only_presets().is_empty(), "no model, so not a gateway-only preset");
    }
}
