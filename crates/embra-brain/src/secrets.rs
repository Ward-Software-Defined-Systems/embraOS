//! The operator's stored secrets, collected by value for the outbound
//! guard. The dispatcher refuses the input of an outbound tool that carries
//! one (`tools/registry.rs::OUTBOUND_TOOLS`), and the Guardian broker
//! refuses a request that carries one (`Capabilities.outbound_secrets`),
//! both naming the kind and never the value. The set is collected per
//! dispatch — the configuration, a few small STATE files, the keys and tokens
//! embrad makes under `/run/embra`, and the environment — so a key stored a
//! moment ago is in it.
//!
//! A secret the operator pasted into the conversation and never stored is
//! not in the set; with the read jail (`tools/jail.rs::readable`) a stored
//! one cannot reach the model's hands in the first place. The provider sees
//! the conversation regardless; that boundary is documented, not closed.

use embra_tools_core::SecretSet;

use crate::config::SystemConfig;

/// Every stored secret the OS holds, in the forms it could take on the wire.
pub(crate) fn collect(cfg: Option<&SystemConfig>) -> SecretSet {
    let key_at = |path: &str| embra_common::tls::read_token(std::path::Path::new(path));
    let database_keys = [key_at(embra_common::tls::DATABASE_API_KEY), key_at(embra_common::tls::LEDGER_API_KEY)];
    let mut set = collect_with(cfg, crate::provider::image::stored_image_keys(), crate::native_model::Env::in_force().key(), database_keys, service_tokens(std::path::Path::new(embra_common::tls::TOKENS_DIR)));
    if let Ok(source) = std::fs::read_to_string(embra_boot::update_source::PATH) {
        add_password_of(&mut set, "the update source's password", source.trim());
    }
    set
}

/// The password a URL carries in front of its host, or the token in the
/// user's place: as the URL writes it, and as the client sends it.
fn add_password_of(set: &mut SecretSet, kind: &'static str, url: &str) {
    if let Ok(url) = reqwest::Url::parse(url) {
        let written = url.password().unwrap_or(url.username());
        set.add(kind, written);
        set.add(kind, &embra_tools_core::percent_decode(written));
    }
}

/// Every service's token for the trust service that is in `dir`, as embrad
/// wrote it at this boot (`embra_common::tls::token_holders`).
fn service_tokens(dir: &std::path::Path) -> Vec<String> {
    embra_common::tls::token_holders().into_iter().filter_map(|service| embra_common::tls::read_token(&embra_common::tls::token_path(dir, service))).collect()
}

/// `collect` with the image keys given: every image key of either provider,
/// whichever is selected, and the secret half of a Higgsfield key on its
/// own (`provider::image::image_key_values`); the model server's key, which
/// embrad makes at every start of the server; the database's key and the
/// services' tokens for the trust service, which embrad makes at every
/// boot; the key of the ledger's database, which it makes at every start
/// of that database (`database_keys`: the knowledge graph's, the ledger's).
fn collect_with(cfg: Option<&SystemConfig>, image_keys: Vec<String>, model_server_key: Option<String>, database_keys: [Option<String>; 2], service_tokens: Vec<String>) -> SecretSet {
    let mut set = SecretSet::new();
    if let Some(key) = &model_server_key {
        set.add("the model server's key", key);
    }
    let [database_key, ledger_key] = &database_keys;
    if let Some(key) = database_key {
        set.add("the database's key", key);
    }
    if let Some(key) = ledger_key {
        set.add("the ledger database's key", key);
    }
    for token in &service_tokens {
        set.add("a service's token", token);
    }
    if let Some(cfg) = cfg {
        set.add("the provider API key", &cfg.api_key);
        for key in [&cfg.anthropic_api_key, &cfg.gemini_api_key, &cfg.openai_api_key].into_iter().flatten() {
            set.add("the provider API key", key);
        }
        if let Some(token) = &cfg.github_token {
            set.add("the GitHub token", token);
        }
        for token in cfg.git_tokens.iter().flat_map(|hosts| hosts.values()) {
            set.add("a git host token", token);
        }
        // An endpoint stored by an earlier release may carry a password.
        for endpoint in [&cfg.openai_compat.ollama_endpoint, &cfg.openai_compat.lm_studio_endpoint] {
            add_password_of(&mut set, "a provider bearer", endpoint);
        }
        for value in cfg
            .guardian_secrets
            .iter()
            .flat_map(|hosts| hosts.values())
            .flat_map(|headers| headers.values())
        {
            set.add("a /guardian secret", value);
        }
    }
    for key in image_keys {
        set.add("the image key", &key);
    }
    if let Some(key) = crate::guardian::read_brave_key() {
        set.add("the Brave key", &key);
    }
    for (var, kind) in [
        ("GITHUB_TOKEN", "the GitHub token"),
        ("ANTHROPIC_API_KEY", "the provider API key"),
        ("GEMINI_API_KEY", "the provider API key"),
        ("OPENAI_API_KEY", "the provider API key"),
        ("EMBRA_OLLAMA_BEARER", "a provider bearer"),
        ("EMBRA_LM_STUDIO_BEARER", "a provider bearer"),
    ] {
        if let Ok(value) = std::env::var(var) {
            set.add(kind, &value);
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::collect;
    use crate::config::SystemConfig;

    // Deserialized, not a struct literal: see `learning::phases` tests.
    fn config() -> SystemConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Embra",
            "api_key": "sk-ant-api03-0123456789abcdef",
            "anthropic_api_key": "sk-ant-second-0123456789",
            "gemini_api_key": "AIzaSy-gemini-0123456789",
            "github_token": "ghp_0123456789abcdefghij",
            "git_tokens": {"gitlab.ops.wsds": "glpat-0123456789abcdef"},
            "guardian_secrets": {"graph.microsoft.com": {"Authorization": "Bearer eyJ0eXAiOiJKV1Qi.body"}},
            "timezone": "UTC",
            "deployment_mode": "phase1",
            "created_at": "",
            "version": "test"
        }))
        .expect("config deserializes")
    }

    #[test]
    fn every_configured_secret_is_found_by_its_kind_and_never_by_its_value() {
        let set = collect(Some(&config()));
        for (text, kind) in [
            ("key sk-ant-api03-0123456789abcdef here", "the provider API key"),
            ("sk-ant-second-0123456789", "the provider API key"),
            ("AIzaSy-gemini-0123456789", "the provider API key"),
            ("token: ghp_0123456789abcdefghij", "the GitHub token"),
            ("glpat-0123456789abcdef", "a git host token"),
            ("Bearer eyJ0eXAiOiJKV1Qi.body", "a /guardian secret"),
            ("eyJ0eXAiOiJKV1Qi.body", "a /guardian secret"),
            // base64 of the GitHub token
            ("Z2hwXzAxMjM0NTY3ODlhYmNkZWZnaGlq", "the GitHub token"),
        ] {
            let found = set.found_in(text);
            assert_eq!(found, Some(kind), "{text}");
            assert!(!text.contains(found.unwrap()), "the kind is a phrase, not the value");
        }
        assert_eq!(set.found_in("an ordinary comment"), None);
    }

    /// The model server's key is in the set while there is one: a tool's
    /// input that carries it is refused.
    #[test]
    fn the_model_servers_key_is_a_secret_while_there_is_one() {
        let set = super::collect_with(None, Vec::new(), Some("stand-in-model-server-key".to_string()), [None, None], Vec::new());
        assert_eq!(set.found_in("Authorization: Bearer stand-in-model-server-key"), Some("the model server's key"));
        assert_eq!(super::collect_with(None, Vec::new(), None, [None, None], Vec::new()).found_in("stand-in-model-server-key"), None);
        // The code before its tests, which name the same words.
        let code = include_str!("secrets.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("crate::native_model::Env::in_force().key(), database_keys, "), "the machine's key is collected");
    }

    /// The database's key is in the set while embrad's file holds it: a
    /// tool's input that carries it is refused, though the read jail keeps
    /// the file from the tools in the first place.
    #[test]
    fn the_databases_key_is_a_secret_while_its_file_holds_it() {
        let key = "0123456789abcdef0123456789abcdef";
        let ledger = "ledger-key-0123456789abcdefghijklmnopqrstuv";
        let both = super::collect_with(None, Vec::new(), None, [Some(key.to_string()), Some(ledger.to_string())], Vec::new());
        assert_eq!(both.found_in(&format!("Authorization: Bearer {ledger}")), Some("the ledger database's key"));
        assert_eq!(super::collect_with(None, Vec::new(), None, [Some(key.to_string()), None], Vec::new()).found_in(ledger), None);
        let set = super::collect_with(None, Vec::new(), None, [Some(key.to_string()), None], Vec::new());
        assert_eq!(set.found_in(&format!("authorization: Bearer {key}")), Some("the database's key"));
        assert_eq!(super::collect_with(None, Vec::new(), None, [None, None], Vec::new()).found_in(key), None);
        let code = include_str!("secrets.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("let key_at = |path: &str| embra_common::tls::read_token(std::path::Path::new(path));"), "a key is read from embrad's file");
        assert!(code.contains("let database_keys = [key_at(embra_common::tls::DATABASE_API_KEY), key_at(embra_common::tls::LEDGER_API_KEY)];"), "the boot's key, and the ledger database's");
        assert!(code.contains(".key(), database_keys, service_tokens("), "and collected");
    }

    /// Every service's token for the trust service is in the set while
    /// embrad's file holds it: a tool's input that carries one is refused.
    #[test]
    fn the_services_tokens_are_secrets_while_their_files_hold_them() {
        let dir = std::env::temp_dir().join(format!("embra-brain-service-tokens-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let web = "0123456789abcdef0123456789abcdef";
        std::fs::write(embra_common::tls::token_path(&dir, "embra-web"), format!("{web}\n")).unwrap();
        std::fs::write(embra_common::tls::token_path(&dir, "embra-elsewhere"), "fedcba9876543210fedcba9876543210\n").unwrap();
        let tokens = super::service_tokens(&dir);
        assert_eq!(tokens, [web], "the services of the table alone, and only the ones that hold a token");
        let set = super::collect_with(None, Vec::new(), None, [None, None], tokens);
        assert_eq!(set.found_in(&format!("authorization: Bearer {web}")), Some("a service's token"));
        assert_eq!(super::collect_with(None, Vec::new(), None, [None, None], Vec::new()).found_in(web), None);
        let code = include_str!("secrets.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("service_tokens(std::path::Path::new(embra_common::tls::TOKENS_DIR)))"), "the boot's tokens are collected");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The password of an endpoint that carries one, as a release that took
    /// it stored it: as it stands in the URL and as the client sends it. A
    /// user without a password is a token in the user's place.
    #[test]
    fn a_password_in_a_stored_endpoint_is_a_secret() {
        let mut cfg = config();
        cfg.openai_compat.ollama_endpoint = "http://a-user-name:open!%40sesame-0123@ollama.example:11434".into();
        cfg.openai_compat.lm_studio_endpoint = "http://token-in-the-users-place@studio.example:1234".into();
        let set = collect(Some(&cfg));
        for leak in ["password=open!%40sesame-0123", "the password is open!@sesame-0123", "Authorization: Basic YS11c2VyLW5hbWU6b3BlbiFAc2VzYW1lLTAxMjM=", "token-in-the-users-place"] {
            assert_eq!(set.found_in(leak), Some("a provider bearer"), "{leak}");
        }
        for harmless in ["http://ollama.example:11434", "http://studio.example:1234", "a-user-name"] {
            assert_eq!(set.found_in(harmless), None, "{harmless}");
        }
    }

    /// So is the password of an update source of the operator's own, a
    /// mirror's.
    #[test]
    fn the_update_sources_password_is_a_secret() {
        let mut set = embra_tools_core::SecretSet::new();
        super::add_password_of(&mut set, "the update source's password", "https://deploy:open!%40sesame-0123@mirror.example/embraos");
        for leak in ["X-Mirror: open!@sesame-0123", "https://x.example/?t=open!%40sesame-0123"] {
            assert_eq!(set.found_in(leak), Some("the update source's password"), "{leak}");
        }
        assert_eq!(set.found_in("https://mirror.example/embraos"), None);
        let code = include_str!("secrets.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("std::fs::read_to_string(embra_boot::update_source::PATH)"), "the stored source is collected");
    }

    /// The image keys are in the set whichever provider is selected, and a
    /// Higgsfield key's secret half is found alone.
    #[test]
    fn every_image_key_and_a_higgsfield_secret_alone_are_found() {
        let read = |path: &str| (path == crate::provider::image::IMAGE_KEY_PATH_HIGGSFIELD).then(|| "hf-id-0123:hf-secret-0123456789".to_string());
        let keys = crate::provider::image::image_key_values(&read, &|_| None);
        let set = super::collect_with(None, keys, None, [None, None], Vec::new());
        assert_eq!(set.found_in("Key hf-id-0123:hf-secret-0123456789"), Some("the image key"));
        assert_eq!(set.found_in("secret=hf-secret-0123456789"), Some("the image key"), "the secret half alone");
        assert_eq!(super::collect_with(None, Vec::new(), None, [None, None], Vec::new()).found_in("hf-secret-0123456789"), None);
    }

    /// Every provider's stored key is hidden from the `get` tool and refused
    /// in an outbound tool's input. The match names every provider, so a
    /// provider added with a key of its own has to be placed here.
    #[test]
    fn every_providers_key_is_redacted_and_masked() {
        use crate::provider::ProviderKind;
        for kind in ProviderKind::ALL.into_iter().filter(|k| k.keyed()) {
            let mut cfg = config();
            cfg.api_key = String::new();
            let value = format!("stand-in-{}-key-0123456789", kind.as_str());
            match kind {
                ProviderKind::Anthropic => cfg.anthropic_api_key = Some(value.clone()),
                ProviderKind::Gemini => cfg.gemini_api_key = Some(value.clone()),
                ProviderKind::OpenAi => cfg.openai_api_key = Some(value.clone()),
                ProviderKind::Ollama | ProviderKind::LmStudio | ProviderKind::Native => unreachable!("{kind:?} takes no key"),
            }
            cfg.api_provider = kind.as_str().to_string();
            assert_eq!(cfg.key_for(kind), Some(value.as_str()), "{kind:?}");
            let shown = crate::config::redact(serde_json::to_value(&cfg).unwrap()).to_string();
            assert!(!shown.contains(&value), "{kind:?}'s key is shown by get: {shown}");
            assert_eq!(collect(Some(&cfg)).found_in(&format!("x {value} y")), Some("the provider API key"), "{kind:?}");
        }
    }

    #[test]
    fn a_test_config_with_a_one_letter_key_adds_nothing_and_no_config_is_an_empty_set() {
        let cfg: SystemConfig = serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase1",
            "created_at": "", "version": "test"
        }))
        .unwrap();
        // The environment may carry a real key on a developer host; the
        // assertion is on the configured value alone.
        assert_eq!(collect(Some(&cfg)).found_in("k"), None);
        assert_eq!(collect(None).found_in("sk-ant-api03-0123456789abcdef"), None);
    }
}
