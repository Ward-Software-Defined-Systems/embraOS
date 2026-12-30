//! Pluggable LLM provider abstraction.
//!
//! The Brain's outbound LLM surface is fronted by [`LlmProvider`]. Each
//! provider implementation owns its wire types, request body construction,
//! streaming parser, and tool schema translator. The loop driver in
//! `grpc_service.rs` consumes only the neutral IR (`provider::ir`) and
//! the trait below — it has no provider-specific code paths.
//!
//! Submodules land progressively:
//! - `ir` (this stage) — neutral IR types.
//! - `anthropic` (Stage 2) — refactored from `crate::brain`.
//! - `gemini` (Stages 3–6) — new.
//! - `openai` — OpenAI's Responses API (`gpt-6.3-astra`).

pub mod anthropic;
pub mod context;
pub mod gateway;
pub mod gemini;
pub mod health;
pub mod image;
pub mod ir;
pub mod openai;
pub mod openai_compat;
pub mod schema_util;
pub(crate) mod sse;

pub use ir::*;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::Value as JsonValue;

/// Identity of a provider. Persisted as a string in WardSONDB
/// (`config.system.api_provider`, `sessions.<name>.meta.provider`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    Gemini,
    /// OpenAI's own API (the Responses API), not an OpenAI-compatible server.
    OpenAi,
    Ollama,
    LmStudio,
    /// A model that runs on this machine (experimental): the model server
    /// embrad keeps on a socket of its own (`embra_boot::native_model`).
    Native,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::Gemini => "gemini",
            ProviderKind::OpenAi => "openai",
            ProviderKind::Ollama => "ollama",
            ProviderKind::LmStudio => "lm_studio",
            ProviderKind::Native => "native",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "anthropic" => Some(Self::Anthropic),
            "gemini" => Some(Self::Gemini),
            "openai" => Some(Self::OpenAi),
            "ollama" => Some(Self::Ollama),
            "lm_studio" => Some(Self::LmStudio),
            "native" => Some(Self::Native),
            _ => None,
        }
    }

    /// The name the operator reads.
    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "Anthropic",
            ProviderKind::Gemini => "Gemini",
            ProviderKind::OpenAi => "OpenAI",
            ProviderKind::Ollama => "Ollama",
            ProviderKind::LmStudio => "LM Studio",
            ProviderKind::Native => "Native (experimental)",
        }
    }

    /// Every provider, in the order the lists name them.
    pub const ALL: [ProviderKind; 6] = [
        ProviderKind::Anthropic,
        ProviderKind::Gemini,
        ProviderKind::OpenAi,
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
        ProviderKind::Native,
    ];

    /// The wire this provider speaks. Every place that treats the providers
    /// by family matches on this and on nothing else (no wildcard arm, no
    /// list of stored names), so a provider added to the enum has to be
    /// placed here before anything compiles. Guard
    /// `no_place_tells_the_providers_apart_by_a_wildcard_or_a_list_of_names`.
    pub fn wire(self) -> Wire {
        match self {
            ProviderKind::Anthropic => Wire::Anthropic,
            ProviderKind::Gemini => Wire::Gemini,
            ProviderKind::OpenAi => Wire::OpenAi,
            ProviderKind::Ollama => Wire::OpenAiCompat(openai_compat::OpenAiCompatPreset::Ollama),
            ProviderKind::LmStudio => Wire::OpenAiCompat(openai_compat::OpenAiCompatPreset::LmStudio),
            ProviderKind::Native => Wire::OpenAiCompat(openai_compat::OpenAiCompatPreset::Native),
        }
    }

    /// Whether the provider is reached with an API key of the operator's:
    /// Anthropic, Gemini and OpenAI. A server preset takes a bearer from its
    /// own setup, and a native model takes none.
    pub fn keyed(self) -> bool {
        match self.wire() {
            Wire::Anthropic | Wire::Gemini | Wire::OpenAi => true,
            Wire::OpenAiCompat(_) => false,
        }
    }

    /// The stored names as the end of a sentence: `'anthropic', 'gemini',
    /// 'openai', 'ollama', 'lm_studio', or 'native'`.
    pub fn named_list() -> String {
        let names: Vec<String> = Self::ALL.iter().map(|k| format!("'{}'", k.as_str())).collect();
        match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{}, or {last}", rest.join(", ")),
            Some((last, _)) => last.clone(),
            None => String::new(),
        }
    }
}

/// The wire families: Anthropic's, Gemini's, OpenAI's Responses API, and
/// the OpenAI-compatible one with the preset that speaks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    Anthropic,
    Gemini,
    OpenAi,
    OpenAiCompat(openai_compat::OpenAiCompatPreset),
}

/// The operator's name for a provider stored as a string
/// (`sessions.<name>.meta.provider`); a string that is no provider is
/// shown as stored.
pub fn provider_label(kind: &str) -> &str {
    match ProviderKind::from_str(kind) {
        Some(known) => known.label(),
        None => kind,
    }
}

/// Per-provider tool manifest, built from the static registry where a
/// turn starts (`grpc_service.rs`). The input is the same on every turn, so
/// the bytes are. The `wire_json` is whatever shape the provider's API
/// expects in the request body.
pub struct ToolManifest {
    /// Pre-serialized JSON ready to splice into a request body. For
    /// Anthropic this is `[{name, description, input_schema}, ...]`; for
    /// Gemini it is `[{functionDeclarations: [...]}]`.
    pub wire_json: JsonValue,
}

/// The system prompt, and the session it is sent for. The text is stable
/// across turns (no per-turn state injection), which is what every
/// provider's prompt caching depends on.
pub struct SystemPromptBundle {
    pub text: String,
    /// Active session name: what the call's usage line and the session's
    /// context reading (`provider::context`) are filed under. It is not
    /// sent.
    pub session_name: String,
}

/// One event from a streaming turn. `Complete` carries the assembled
/// neutral-IR turn — the loop driver consumes that and ignores the
/// per-block deltas (which are forwarded to the TUI for live UX).
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// User-visible text delta (drives the TUI's typing feel).
    TextDelta(String),
    /// Reasoning / thinking delta. Routed to the live expression-panel
    /// surface for operator visibility; gated by `LlmRequestOptions::
    /// include_reasoning` per turn.
    ///
    /// Privacy contract — this variant MUST NOT be appended to text
    /// accumulators (`full_response` / `accum_text`), MUST NOT be
    /// persisted to session history, and MUST NOT be replayed to the
    /// model as Text blocks on subsequent turns. Provider signatures
    /// (Anthropic `signature_delta`, Gemini `thoughtSignature`) ride
    /// `Block::ProviderOpaque` for IR round-trip and are NOT carried
    /// here. See `grpc_service.rs::stream_brain_to_grpc` for the
    /// load-bearing privacy guard.
    ReasoningDelta(String),
    /// One block in the assistant turn finalized. Carries no payload
    /// here — the assembled blocks come back together in `Complete`.
    BlockComplete,
    /// Terminal event — turn assembled, ready for the loop driver.
    Complete(AssistantTurn),
    /// Provider-side error (4xx, 5xx, decode, network). Surfaced to
    /// the operator; non-fatal for the gRPC stream.
    Error(String),
}

/// Outcome of a key-validation probe. Drives wizard UX.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationResult {
    Valid,
    InvalidKey,
    /// 403 — key is shaped correctly but not authorized (often missing
    /// billing on the Gemini side).
    Forbidden,
    /// 5xx, network, timeout. Wizard re-prompts.
    NetworkError,
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    /// The server could not be reached: refused, unreachable, or not there
    /// within the connect bound. Nothing was sent, so a provider may try
    /// once more. The text is the whole sentence the operator reads.
    #[error("{0}")]
    Connect(String),
    /// The server was reached and sent nothing for the whole wait the
    /// provider allows. The request was dropped; it is never tried again,
    /// since a server that takes this long would take as long once more.
    /// The text is the whole sentence the operator reads.
    #[error("{0}")]
    Silent(String),
    /// The model was not there within the whole wait the provider allows:
    /// its server was still loading it, or was never started. No model read
    /// anything of the request, which was dropped and is not tried again.
    /// The text is the whole sentence the operator reads.
    #[error("{0}")]
    NotLoaded(String),
    #[error("network: {0}")]
    Network(String),
    #[error("decode: {0}")]
    Decode(String),
}

impl ProviderError {
    /// Whether the server answered that it does not take the token it was
    /// sent, or wants one.
    pub fn refuses_the_token(&self) -> bool {
        matches!(self, ProviderError::Http { status: 401 | 403, .. })
    }
}

/// Per-turn request-shaping knobs the brain reads from `SystemConfig`
/// and threads through `stream_turn`. Additive struct — new fields are
/// `Default`-derived so older provider impls compile through additions.
#[derive(Debug, Clone, Copy, Default)]
pub struct LlmRequestOptions {
    /// When `true`, the provider's request body opts in to reasoning /
    /// thought streaming where applicable (Anthropic `display: summarized`,
    /// Gemini `includeThoughts: true`). When `false`, providers omit
    /// those fields and suppress emission of `StreamEvent::ReasoningDelta`
    /// even if the model returns reasoning unsolicited (belt-and-
    /// suspenders).
    pub include_reasoning: bool,
}

/// Outbound LLM surface. One impl per provider.
///
/// `stream_turn` is the hot path — it consumes the full turn-history,
/// system prompt, and tool manifest, and returns a stream of
/// [`StreamEvent`]s ending in `Complete(AssistantTurn)`.
///
/// `build_tool_manifest` is called where a turn starts, with the
/// descriptors of the static registry. The returned manifest is reused
/// across every `stream_turn` call of that turn's tool loop.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Human-readable model identifier for the status bar.
    /// Anthropic: `"opus-5"`. Gemini: `"gemini-3.1-pro"` or `"gemini-4-carbon"`.
    fn display_name(&self) -> &str;

    /// Which provider this is. Test-only: the running brain always knows
    /// the kind from config (it picked the provider by it), while the
    /// tests of the provider factory need it to tell what was built —
    /// `display_name()` cannot tell Ollama from LM Studio.
    #[cfg(test)]
    fn kind(&self) -> ProviderKind;

    /// The base every URL of this provider is built on. Test-only: the
    /// tests of the provider factory read it to tell a direct provider from
    /// one routed through the provider gateway.
    #[cfg(test)]
    fn base_url(&self) -> &str;

    /// The model wait this provider's calls run under, for the providers
    /// that have one (the two local presets). Test-only: the tests of the
    /// provider factory read it to see the stored wait arrive.
    #[cfg(test)]
    fn model_wait(&self) -> Option<std::time::Duration> {
        None
    }

    /// Probe the provider's model-listing endpoint with the given key.
    /// Called by the config wizard; never on the hot path.
    async fn validate_key(&self, key: &str) -> ValidationResult;

    /// Stream one assistant turn. Returns a `BoxStream` whose terminal
    /// event is `StreamEvent::Complete(AssistantTurn)`.
    async fn stream_turn(
        &self,
        messages: &[ApiMessage],
        system: &SystemPromptBundle,
        tools: &ToolManifest,
        options: LlmRequestOptions,
    ) -> Result<BoxStream<'static, StreamEvent>, ProviderError>;

    /// Translate the registry's typed-args descriptors into the
    /// provider's request-body tool shape. Registry descriptors only: a
    /// dynamic Guardian tool is none and never reaches a manifest.
    fn build_tool_manifest(
        &self,
        descriptors: &[&'static crate::tools::registry::ToolDescriptor],
    ) -> ToolManifest;
}

#[cfg(test)]
mod tests {
    use super::openai_compat::OpenAiCompatPreset;
    use super::*;

    /// One stored name, one label and one wire for each provider, and the
    /// preset a provider is read both ways.
    #[test]
    fn every_provider_has_one_stored_name_one_label_and_one_wire() {
        // A provider added to the enum stops this match from compiling: it
        // gets its place here, in `ALL` and in `wire`.
        let place = |kind: ProviderKind| match kind {
            ProviderKind::Anthropic => 0,
            ProviderKind::Gemini => 1,
            ProviderKind::OpenAi => 2,
            ProviderKind::Ollama => 3,
            ProviderKind::LmStudio => 4,
            ProviderKind::Native => 5,
        };
        assert_eq!(ProviderKind::ALL.len(), 6, "as many as the match above has arms");
        let (mut names, mut labels) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
        for (at, kind) in ProviderKind::ALL.into_iter().enumerate() {
            assert_eq!(place(kind), at, "{kind:?}");
            assert_eq!(ProviderKind::from_str(kind.as_str()), Some(kind), "{kind:?}");
            assert!(names.insert(kind.as_str()), "{kind:?} shares a stored name");
            assert!(labels.insert(kind.label()), "{kind:?} shares a label");
            assert_eq!(provider_label(kind.as_str()), kind.label());
            match kind.wire() {
                Wire::OpenAiCompat(preset) => {
                    assert_eq!(preset.as_kind(), kind);
                    assert_eq!(OpenAiCompatPreset::of(kind), Some(preset));
                    assert!(OpenAiCompatPreset::ALL.contains(&preset), "{preset:?}");
                }
                Wire::Anthropic | Wire::Gemini | Wire::OpenAi => assert_eq!(OpenAiCompatPreset::of(kind), None, "{kind:?}"),
            }
        }
        for preset in OpenAiCompatPreset::ALL {
            assert_eq!(preset.as_kind().wire(), Wire::OpenAiCompat(preset));
        }
        assert_eq!(ProviderKind::from_str("mistral"), None);
        assert_eq!(provider_label("mistral"), "mistral", "a name that is no provider is shown as stored");
        // OpenAI's own API is a provider of its own, not an OpenAI-compatible preset.
        assert_eq!(ProviderKind::from_str("openai"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::OpenAi.wire(), Wire::OpenAi);
        assert_eq!(ProviderKind::OpenAi.label(), "OpenAI");
    }

    /// The sentence a mistyped provider gets ends with this list.
    #[test]
    fn the_named_list_is_the_stored_names_in_order() {
        assert_eq!(ProviderKind::named_list(), "'anthropic', 'gemini', 'openai', 'ollama', 'lm_studio', or 'native'");
        // A native model is a preset, by its own stored name and label.
        assert_eq!(ProviderKind::from_str("native"), Some(ProviderKind::Native));
        assert_eq!(ProviderKind::Native.wire(), Wire::OpenAiCompat(OpenAiCompatPreset::Native));
        assert_eq!(ProviderKind::Native.label(), "Native (experimental)");
    }

    /// embrad starts the brain with the stored provider's key, and with
    /// none for a provider that has none: its list of those is the presets'
    /// stored names. A preset missing from it is started with Anthropic's
    /// key in its environment.
    #[test]
    fn embrads_keyless_providers_are_the_presets() {
        let supervisor = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../embrad/src/supervisor.rs");
        let supervisor = std::fs::read_to_string(supervisor).expect("embrad's supervisor");
        let line = supervisor.lines().find(|l| l.contains("const KEYLESS_PROVIDERS")).expect("embrad's list");
        let listed: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
        let presets: Vec<&str> = OpenAiCompatPreset::ALL.iter().map(|preset| preset.as_kind().as_str()).collect();
        assert_eq!(listed, presets, "{line}");
        assert_eq!(presets, ["ollama", "lm_studio", "native"]);
    }

    fn rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// Whether an arm's first words name a provider: a kind, a preset, a
    /// wire (behind `Some(` and a path, or bare) or a stored name.
    fn names_a_provider(arm: &str) -> bool {
        let arm = arm.strip_prefix("Some(").unwrap_or(arm);
        let bare = arm.trim_start_matches(|c: char| c.is_ascii_lowercase() || c == '_' || c == ':');
        ["ProviderKind::", "OpenAiCompatPreset::", "Wire::"].iter().any(|set| bare.starts_with(set))
            || ProviderKind::ALL.iter().any(|kind| arm.starts_with(&format!("\"{}\"", kind.as_str())))
    }

    /// The lines of `source` where an arm that names a provider has a
    /// wildcard or a bare binding for a sibling (`_ => ..`, `other => ..`):
    /// the arm a provider added later falls into without anyone deciding.
    /// Siblings are the arms at the same indentation in the same block.
    fn wildcards_beside_a_provider_arm(source: &str) -> Vec<usize> {
        let lines: Vec<&str> = source.lines().collect();
        let indent = |line: &str| line.len() - line.trim_start().len();
        let catches_the_rest = |line: &str| {
            line.trim().split_once("=>").is_some_and(|(pattern, _)| {
                let pattern = pattern.trim();
                pattern.starts_with("_ if ")
                    || (!pattern.is_empty()
                        && pattern.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            })
        };
        let mut found = std::collections::BTreeSet::new();
        for (at, line) in lines.iter().enumerate() {
            if !line.contains("=>") || !names_a_provider(line.trim()) {
                continue;
            }
            let depth = indent(line);
            let in_block = |other: &str| other.trim().is_empty() || indent(other) >= depth;
            let before = lines[..at].iter().rev().take_while(|other| in_block(other)).count();
            let after = lines[at + 1..].iter().take_while(|other| in_block(other)).count();
            for (sibling, other) in lines.iter().enumerate().take(at + after + 1).skip(at - before) {
                if indent(other) == depth && catches_the_rest(other) {
                    found.insert(sibling + 1);
                }
            }
        }
        found.into_iter().collect()
    }

    /// No place in the brain tells the providers apart by a wildcard arm or
    /// by a list of stored names: three wildcards once meant LM Studio for
    /// every preset that was not Ollama, and a provider added to the enum
    /// would have been LM Studio there without a compile error. A family
    /// decision matches on `ProviderKind::wire()`, a preset on its own
    /// variants, and every arm names what it is for.
    ///
    /// Not read: this file (the names, the labels and the wire are defined
    /// here), `provider/image/` (the image provider's own set), `migrations/`
    /// (a step reads what was stored when it was written), and tests.
    #[test]
    fn no_place_tells_the_providers_apart_by_a_wildcard_or_a_list_of_names() {
        // The scan finds the shapes it is for, and leaves a match alone that
        // names every arm.
        let preset_by_wildcard = "    let preset = match kind {\n        ProviderKind::Ollama => A,\n        _ => B,\n    };\n";
        assert_eq!(wildcards_beside_a_provider_arm(preset_by_wildcard), vec![3]);
        let name_by_wildcard = "match provider {\n    \"gemini\" => a(),\n\n    // the rest\n    _ => b(),\n}\n";
        assert_eq!(wildcards_beside_a_provider_arm(name_by_wildcard), vec![5]);
        let by_binding = "match active {\n    Some(crate::provider::Wire::Gemini) => a(),\n    cloud => b(cloud),\n}\n";
        assert_eq!(wildcards_beside_a_provider_arm(by_binding), vec![3]);
        let guarded = "match kind {\n    ProviderKind::Gemini => a(),\n    _ if x => b(),\n    ProviderKind::Anthropic => c(),\n}\n";
        assert_eq!(wildcards_beside_a_provider_arm(guarded), vec![3]);
        let named = "match kind.wire() {\n    Wire::Gemini => {\n        match other {\n            _ => a(),\n        }\n    }\n    Wire::Anthropic | Wire::OpenAiCompat(_) => b(),\n}\nmatch n {\n    _ => c(),\n}\n";
        assert_eq!(wildcards_beside_a_provider_arm(named), Vec::<usize>::new());

        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&src, &mut files);
        files.sort();
        // Two stored names offered as one pattern, in either order.
        let mut lists = Vec::new();
        for a in ProviderKind::ALL {
            for b in ProviderKind::ALL {
                if a != b {
                    lists.push(format!("\"{}\" | \"{}\"", a.as_str(), b.as_str()));
                }
            }
        }
        let (mut read, mut hits) = (0usize, Vec::new());
        for file in files {
            let name = file.strip_prefix(&src).unwrap().display().to_string();
            let test_file = name.ends_with("tests.rs");
            if name == "provider/mod.rs" || name.starts_with("provider/image/") || name.starts_with("migrations/") || test_file {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            // What stands above a file's first test module.
            let production = text.split("\n#[cfg(test)]\n").next().unwrap_or("");
            read += 1;
            for line in wildcards_beside_a_provider_arm(production) {
                hits.push(format!("src/{name}:{line}: a wildcard arm beside an arm that names a provider"));
            }
            for (n, line) in production.lines().enumerate() {
                if lists.iter().any(|list| line.contains(list.as_str())) {
                    hits.push(format!("src/{name}:{}: two stored names as one pattern", n + 1));
                }
            }
        }
        assert!(read > 100, "the brain's sources were read: {read} files");
        assert!(
            hits.is_empty(),
            "match on ProviderKind::wire() or on the preset, with every arm named:\n{}",
            hits.join("\n")
        );
    }

    /// A turn's request names the OS on each of the four chat wires:
    /// each takes a long-lived client that starts from the builder which
    /// sets the user agent (`net::builder_with`). The stand-in refuses
    /// every request at once; what is read is how each was asked.
    #[tokio::test]
    async fn a_turn_of_every_chat_provider_names_the_os() {
        use futures::StreamExt as _;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any()).respond_with(ResponseTemplate::new(400).set_body_string("{}")).mount(&server).await;
        let providers: Vec<Box<dyn LlmProvider>> = vec![
            Box::new(anthropic::AnthropicProvider::new("k".into()).with_base_url(server.uri())),
            Box::new(gemini::GeminiProvider::new("k".into()).with_base_url(server.uri())),
            Box::new(openai::OpenAiProvider::new("sk-k".into()).with_base_url(server.uri())),
            Box::new(openai_compat::OpenAICompatProvider::lm_studio(server.uri(), None, "m".into())),
        ];
        let system = SystemPromptBundle { text: "s".into(), session_name: "main".into() };
        let mut asked = 0;
        for provider in &providers {
            let tools = provider.build_tool_manifest(&[]);
            // A stream that ends in the refusal, or the refusal itself: the
            // request has been answered either way.
            if let Ok(mut stream) = provider.stream_turn(&[ApiMessage::user_text("hi")], &system, &tools, LlmRequestOptions::default()).await {
                while stream.next().await.is_some() {}
            }
            let requests = server.received_requests().await.unwrap();
            assert!(requests.len() > asked, "{} sent no request", provider.display_name());
            for request in &requests[asked..] {
                let named: Vec<&str> = request.headers.get_all("user-agent").iter().map(|v| v.to_str().unwrap()).collect();
                assert_eq!(named, vec![embra_tools_core::USER_AGENT], "{}: {} {}", provider.display_name(), request.method, request.url.path());
            }
            asked = requests.len();
        }
    }
}
