//! embra-brain — Headless AI runtime service.
//!
//! - The providers: Anthropic, Gemini, and Ollama, LM Studio and the native
//!   models (experimental) over the OpenAI-compatible wire (`provider/`)
//! - The native models' record, gate and jobs (`native_model/`)
//! - The tool registry and its dispatcher (`tools/registry.rs`)
//! - Session manager
//! - Proactive engine
//! - WardSONDB client
//! - Schema migrations
//! - Learning Mode
//!
//! Exposes all functionality via gRPC on port 50002, over TLS to the
//! gateway alone (`CALLERS`).

mod activity;
mod tool_calls;
mod brain;
mod ca;
mod chat_markup;
mod tools;
mod db;
mod durable;
mod sessions;
mod proactive;
mod migrations;
mod config;
mod learning;
mod license;
mod login;
mod knowledge;
mod identity_graph;
mod grpc_service;
mod provider;
mod setup;
mod guardian;
mod media;
mod embedding;
mod native_model;
mod net;
mod network;
mod network_wifi;
mod qnm;
mod secrets;
mod swarm;
mod update_check;

use grpc_service::BrainGrpcService;

use embra_common::proto::brain::brain_service_server::BrainServiceServer;
use tonic::transport::Server;
use tracing::{info, warn, debug, error};

/// Log filtering via `EMBRA_LOG` (2026-07-31): env-filter-style Targets
/// specs — "info", "debug", "info,kg::traversal=debug". Parsed with
/// `filter::Targets` (in tracing-subscriber's DEFAULT features — do not
/// enable the env-filter crate feature for this; it drags in new deps and
/// rotates the lockfile). Absent/invalid → the historical INFO floor,
/// byte-identical default behavior. A spec with only per-target entries
/// gets an INFO default added so it never silences the rest of the crate.
/// Appliance surface: the `embra.loglevel=` kernel flag → embrad forwards
/// it as this env on the brain child; readable back via `system_logs`.
fn init_tracing() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    let spec = std::env::var("EMBRA_LOG").unwrap_or_default();
    let (targets, applied) = log_filter_from(&spec);
    // A layer's default leaves the subscriber's own eprintln! complaint off
    // (the builder's turns it on); said here so it stays off. No colour
    // codes: the log is a file, `system_logs` matches its raw lines, and a
    // code runs into the word behind it.
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_ansi(false).log_internal_errors(false).with_filter(targets))
        .init();
    // The one line that says which filter took and where it came from: the
    // operator's check after `embra.loglevel=` on the kernel line (embrad
    // forwards it as EMBRA_LOG) is `system_logs`, and this is what it finds.
    // A spec whose default is above INFO hides the line along with the rest.
    info!("Log filter: {applied}");
}

/// The filter for an `EMBRA_LOG` spec and the sentence the startup log
/// prints about it: the spec itself and its source, or the INFO default and
/// why it applies (no spec, or one that does not parse).
fn log_filter_from(spec: &str) -> (tracing_subscriber::filter::Targets, String) {
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::filter::Targets;

    let spec = spec.trim();
    if spec.is_empty() {
        return (
            Targets::new().with_default(LevelFilter::INFO),
            "info (the default; EMBRA_LOG is not set — embra.loglevel=<spec> on the kernel line sets it)".to_string(),
        );
    }
    match spec.parse::<Targets>() {
        Ok(mut targets) => {
            if targets.default_level().is_none() {
                targets = targets.with_default(LevelFilter::INFO);
            }
            (targets, format!("{spec} (EMBRA_LOG, from embra.loglevel on the kernel line)"))
        }
        Err(e) => {
            eprintln!("[embra-brain] invalid EMBRA_LOG '{spec}' ({e}); falling back to info");
            (
                Targets::new().with_default(LevelFilter::INFO),
                format!("info (the default; EMBRA_LOG '{spec}' does not parse: {e})"),
            )
        }
    }
}


/// Where the gRPC server listens. Loopback unless `--bind` names another
/// address: the one client is embra-apid beside it (`--brain-addr
/// http://127.0.0.1:50002`), and every RPC here, the conversation stream
/// among them, answers without authentication.
/// The callers the brain takes: the gateway alone, by its certificate, in
/// the handshake.
pub(crate) const CALLERS: &[&str] = &["embra-apid"];

fn brain_callers() -> embra_common::tls::Callers {
    embra_common::tls::Callers::Only(CALLERS.iter().map(|service| service.to_string()).collect())
}

fn listen_addr(bind: Option<&str>, port: u16) -> String {
    format!("{}:{}", bind.unwrap_or("127.0.0.1"), port)
}

/// The variable embrad hands the active provider's key in (`brain_secrets`
/// in embrad): never an argument, which any process reads in `/proc`.
const BOOT_KEY_ENV: &str = "EMBRA_API_KEY";

/// Takes a secret out of this process's environment: its value, and the
/// variable removed, so that no child the brain starts inherits it.
fn take_secret(name: &str) -> Option<String> {
    let value = std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    // SAFETY: called from `main` before the runtime is built, when this
    // process has one thread; the tests name a variable nothing else reads.
    unsafe { std::env::remove_var(name) };
    value
}

/// Where the database is: `--wardsondb-url`, else the OS's, its own name
/// under `localhost` over TLS (`embra_common::tls::DATABASE_URL`).
pub(crate) fn database_url(flag: Option<&str>) -> String {
    flag.unwrap_or(embra_common::tls::DATABASE_URL).to_string()
}

fn main() -> anyhow::Result<()> {
    // The brain's binary is also its own document reader, started as a
    // confined child (media/documents/child.rs): it answers before any part
    // of the service exists, with no tracing, no flags and no runtime.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == media::documents::child::ARG) {
        std::process::exit(media::documents::child::main(&args));
    }
    // The provider's key leaves the environment before any thread exists.
    let boot_key = take_secret(BOOT_KEY_ENV);
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve(boot_key))
}

/// The service: what `main` runs unless the binary was started as the
/// document reader. `boot_key` is the provider's key embrad handed it.
async fn serve(boot_key: Option<String>) -> anyhow::Result<()> {
    init_tracing();

    // Parse service args through the one flag parser of the services
    // (`embra_common::args`, #41); a flag without its value stops the brain.
    let flags = embra_common::args::Flags::parse(
        std::env::args().skip(1),
        &["--bind", "--port", "--wardsondb-url", "--api-provider", "--swarmd-addr", "--qnm-addr"],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let port: u16 = flags.value("--port").map_or(50002, |v| v.parse().expect("Invalid port"));
    let listen = listen_addr(flags.value("--bind"), port);
    let wardsondb_url = database_url(flags.value("--wardsondb-url"));
    if let Some(provider) = flags.value("--api-provider") {
        // Sprint 4: persist provider selection to a process
        // env var so handle_request / run_learning_loop can
        // read it without threading another parameter.
        // SAFETY: called once at startup before tokio runtime is multi-threaded
        unsafe { std::env::set_var("EMBRA_PROVIDER", provider); }
        info!("API provider configured: {}", provider);
    }
    // The GitHub token, when one is stored, is in the environment embrad
    // gave the brain (`GITHUB_TOKEN`), where its tools read it.

    // API key: embrad's EMBRA_API_KEY (taken out of the environment in
    // `main`) > ANTHROPIC_API_KEY (a development host's) > WardSONDB config.
    // OpenAI-compat presets (Ollama / LM Studio) don't use api_key — bearer
    // is plumbed via EMBRA_OLLAMA_BEARER / EMBRA_LM_STUDIO_BEARER env vars
    // embrad sets at each start. Skip the missing-key warning for those.
    let mut api_key = boot_key
        .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
        .unwrap_or_default();
    let active_provider = std::env::var("EMBRA_PROVIDER").unwrap_or_default();
    let preset = provider::ProviderKind::from_str(&active_provider)
        .and_then(provider::openai_compat::OpenAiCompatPreset::of);
    if api_key.is_empty() {
        if let Some(preset) = preset {
            let bearer_present = provider::openai_compat::bearer_for(preset).is_some();
            info!(
                "OpenAI-compat provider '{}' configured (bearer {})",
                active_provider,
                if bearer_present { "present" } else { "absent" }
            );
        } else {
            warn!("No API key provided (EMBRA_API_KEY or ANTHROPIC_API_KEY). Brain calls will fail until config wizard runs.");
        }
    } else {
        info!("API key configured ({} characters)", api_key.chars().count());
    }

    info!("embra-brain starting on port {}", port);

    // Initialize start time for uptime tracking
    tools::init_start_time();

    // The database's client: over TLS to its own name under `localhost`,
    // verified under the machine's CA, with its key, both where embrad
    // writes them; over plain HTTP to a development run's.
    let db = db::WardsonDbClient::for_url(&wardsondb_url, std::path::Path::new(embra_common::tls::CA_PATH), std::path::Path::new(embra_common::tls::DATABASE_API_KEY))
        .map_err(|e| anyhow::anyhow!("the database cannot be reached: {e}"))?;

    // Wait for WardSONDB to be ready
    info!("Waiting for WardSONDB...");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if db.health().await.unwrap_or(false) {
            break;
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!("WardSONDB did not become healthy within 30s");
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    info!("WardSONDB is ready");

    // Run schema migrations
    migrations::run_migrations(&db).await?;
    info!("Migrations complete");
    // The seal read once, so `is_soul_sealed`'s memory is warm before the
    // first client attaches (Embra #11).
    learning::prime_seal_memory(&db).await;

    // Write the native tool-use registry snapshot to tools.registry. Must
    // run after migrations (v7 stamps legacy session format_version) and
    // before the gRPC server accepts connections. Idempotent on every boot.
    match tools::registry::write_snapshot(&db).await {
        Ok(_) => info!(
            "Tools registry snapshot written ({} tools)",
            tools::registry::tool_count()
        ),
        Err(e) => error!("Failed to write tools.registry snapshot: {e}"),
    }

    // Media wave: the attachment/image store lives in the workspace
    // (bind-mounted from DATA). Created at boot so `/attach list` and the
    // store's usage line are meaningful before the first upload; every
    // write path also ensures it (dev runs without the mount).
    {
        let store = media::MediaStore::default_store();
        match store.ensure_dir() {
            Ok(()) => info!("Media store ready at {}", store.dir().display()),
            Err(e) => warn!("Media store directory unavailable ({e}); uploads will retry on first use"),
        }
    }

    // embra-guardian-v1: init the dynamic-tool runtime overlay and load
    // previously-built artifacts (DATA persists). Ready tools whose
    // toolchain matches are recompiled into the sandbox; missing/stale
    // ones are logged for re-define. Never blocks boot on a build.
    if let Err(e) = guardian::reconcile_on_boot(&db).await {
        error!("guardian reconcile failed (dynamic tools unavailable this boot): {e}");
    }

    // Set HOME to writable workspace so git/ssh config persists on DATA partition
    // SAFETY: called once at startup before multi-threaded work begins
    unsafe { std::env::set_var("HOME", "/embra/workspace"); }

    // Git's global configuration lives under STATE (`GIT_CONFIG_GLOBAL`),
    // out of the tools' reach: the directories, the defaults, and the
    // identity a legacy workspace `.gitconfig` holds, adopted once.
    tools::engineering::git::prepare_git_config().await;
    debug!("Git global config prepared under {}", tools::engineering::git::GIT_CONFIG_DIR);

    // Load config (or default for first run)
    // Also try to get API key from WardSONDB config if not provided via CLI/env
    let config_tz = match config::load_config(&db).await {
        Ok(cfg) => {
            if api_key.is_empty() && !cfg.api_key.is_empty() {
                info!("Loaded API key from WardSONDB config");
                api_key = cfg.api_key.clone();
            }
            // Native models (experimental): the record embrad follows says
            // what the stored configuration asks, at every start. Only a
            // configuration that was read decides; before the wizard has
            // stored one, the record is the wizard's.
            match native_model::follow(&native_model::Env::in_force(), &cfg.openai_compat) {
                Ok(native_model::Followed::AsItWas) => {}
                Ok(native_model::Followed::Written(Some(wanted))) => {
                    info!("native model: the record now asks for {} with a context window of {}", wanted.model.id, wanted.context)
                }
                Ok(native_model::Followed::Written(None)) => info!("native model: the record now asks for none"),
                Err(why) => warn!("native model: {why}"),
            }
            // Resolve abbreviations (PDT → America/Los_Angeles) so chrono-tz can parse
            tools::resolve_timezone(&cfg.timezone)
        }
        Err(_) => "Etc/UTC".to_string(),
    };

    // Set TZ env var so child processes (git, ssh) and libraries respect the timezone
    // SAFETY: called once at startup before multi-threaded work begins
    unsafe { std::env::set_var("TZ", &config_tz); }

    // Ensure /embra/state/timezone exists (migration: backups from before this was persisted)
    let tz_state_path = "/embra/state/timezone";
    if !std::path::Path::new(tz_state_path).exists() && config_tz != "Etc/UTC" {
        if let Err(e) = std::fs::write(tz_state_path, &config_tz) {
            warn!("Could not write timezone to STATE: {}", e);
        } else {
            info!("Migrated timezone to {}: {}", tz_state_path, config_tz);
        }
    }

    // The tools the image ships (`embra_guardian::shipped`): installed,
    // updated or adopted in the background, one build at a time. After
    // the set_var calls above, which assume a single thread; never blocks
    // boot.
    guardian::ensure_shipped_tools(db.clone());

    // Start proactive engine
    let proactive_rx = proactive::start_proactive_engine(&db, &config_tz, &api_key);

    // embraOS-Epoch-Swarm (experimental): the brain's hub, and the loop
    // that keeps its stream to the swarm service while embrad says the
    // service runs. `--swarmd-addr` names another service than this
    // machine's own (a development run).
    swarm::start(&db, flags.value("--swarmd-addr"));
    qnm::start(flags.value("--qnm-addr"));

    // Create the gRPC service
    let service = BrainGrpcService::new(db, config_tz, api_key, proactive_rx);
    service.follow_the_swarm();
    service.start_hourly_looks().await;

    let addr: std::net::SocketAddr = listen.parse()?;
    // Over TLS, with the certificate the trust service mints for this
    // service's name under `localhost`, and to the gateway alone: a caller
    // that shows another certificate, or none, is refused in the handshake.
    let trust = embra_common::tls::Trust::os();
    let identity = embra_common::tls::own_identity(&trust, "embra-brain", embra_common::proto::trust::CertRole::Server)
        .await
        .map_err(|e| anyhow::anyhow!("the brain has no certificate to serve with: {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let connections = embra_common::tls::serving(listener, &trust.authority()?, &identity, brain_callers())?;
    info!("embra-brain listening on {} over TLS, to {}", addr, CALLERS.join(" "));

    Server::builder()
        .add_service(
            // PutMedia requests carry raw image bytes (≤ MEDIA_UPLOAD_MAX).
            BrainServiceServer::new(service)
                .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES),
        )
        .serve_with_incoming(connections)
        .await?;

    Ok(())
}

#[cfg(test)]
mod test_log;

#[cfg(test)]
mod caller_tests {
    use embra_common::tls::test_support::{TestCa, Usage, caller_through, stand_in_service};
    use embra_common::tls::{self, Identity};

    /// The brain takes the gateway's certificate, and no other caller's:
    /// the web console's, the console's, the swarm service's, a brain's own,
    /// a client with none, or the gateway's under another CA. And the brain
    /// serves over TLS with these callers.
    #[tokio::test]
    async fn the_brain_answers_the_gateway_and_no_other_caller() {
        assert_eq!(super::CALLERS, ["embra-apid"]);
        let ca = TestCa::new();
        let brain = stand_in_service(&ca, "embra-brain", super::brain_callers()).await;
        let through = |identity: Option<Identity>| {
            let config = tls::client_config(&ca.authority(), identity.as_ref(), tls::ALPN_H2).unwrap();
            caller_through(tls::channel(config, brain, "embra-brain", Some(std::time::Duration::from_secs(10))))
        };
        assert_eq!(through(Some(ca.service("embra-apid", Usage::Client))).await.unwrap(), "embra-apid");
        for other in ["embra-web", "embra-console", "embra-swarmd", "embra-brain"] {
            assert!(through(Some(ca.service(other, Usage::Client))).await.is_err(), "{other}");
        }
        assert!(through(None).await.is_err(), "no certificate");
        assert!(through(Some(TestCa::new().service("embra-apid", Usage::Client))).await.is_err(), "another CA's");
        let code = include_str!("main.rs");
        let code = code.split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert!(code.contains("embra_common::tls::serving(listener, &trust.authority()?, &identity, brain_callers())?;") && code.contains(".serve_with_incoming(connections)"), "main serves over TLS with the list");
        assert!(code.contains("embra_common::tls::own_identity(&trust, \"embra-brain\", embra_common::proto::trust::CertRole::Server)"), "as itself, a server");
        assert!(!code.contains(".serve(addr)"), "never in plain text");
    }
}

#[cfg(test)]
mod listen_tests {
    use super::listen_addr;

    /// The brain answers the machine alone unless it is started with another
    /// address: on a bridged VM or on hardware `0.0.0.0` put every RPC on
    /// the network, with no authentication in front of it.
    #[test]
    fn the_brain_listens_on_loopback_unless_told_otherwise() {
        assert_eq!(listen_addr(None, 50002), "127.0.0.1:50002");
        assert!(listen_addr(None, 50002).parse::<std::net::SocketAddr>().expect("a socket address").ip().is_loopback());
        assert_eq!(listen_addr(Some("0.0.0.0"), 7), "0.0.0.0:7");
    }
}

#[cfg(test)]
mod boot_key_tests {
    use super::*;

    /// The provider's key embrad hands over leaves this process's
    /// environment before anything starts, so that no child inherits it:
    /// `main` takes it before the runtime is built, and with it any
    /// thread.
    #[test]
    fn the_boot_key_leaves_the_brains_environment_before_the_runtime_is_built() {
        const NAME: &str = "EMBRA_TEST_BOOT_KEY_TAKEN";
        // SAFETY: a variable no other test reads or writes.
        unsafe { std::env::set_var(NAME, "stand-in-key") };
        assert_eq!(take_secret(NAME).as_deref(), Some("stand-in-key"));
        assert!(std::env::var_os(NAME).is_none(), "taken out of the environment");
        assert_eq!(take_secret(NAME), None, "and gone");
        // SAFETY: as above.
        unsafe { std::env::set_var(NAME, "  ") };
        assert_eq!(take_secret(NAME), None, "a blank one is no key");
        assert!(std::env::var_os(NAME).is_none());
        let code = include_str!("main.rs");
        let main = code.split("\nfn main() -> anyhow::Result<()> {\n").nth(1).unwrap().split("\n}\n").next().unwrap();
        let (taken, built) = (main.find("take_secret(BOOT_KEY_ENV)").expect("main takes the key"), main.find("Builder::new_multi_thread").expect("the runtime"));
        assert!(taken < built, "before the runtime is built");
        assert_eq!(BOOT_KEY_ENV, "EMBRA_API_KEY");
        assert!(!code.split("#[cfg(test)]").next().unwrap().contains("\"--api-key\""), "no flag carries the key");
    }
}

#[cfg(test)]
mod log_filter_tests {
    use super::log_filter_from;
    use tracing::level_filters::LevelFilter;

    #[test]
    fn no_spec_is_the_info_default_and_the_line_says_so() {
        let (targets, line) = log_filter_from("");
        assert_eq!(targets.default_level(), Some(LevelFilter::INFO));
        assert!(line.starts_with("info (the default; EMBRA_LOG is not set"), "{line}");
    }

    #[test]
    fn a_spec_is_applied_and_named_with_its_source() {
        let (targets, line) = log_filter_from("info,kg::traversal=debug");
        assert_eq!(targets.default_level(), Some(LevelFilter::INFO));
        assert_eq!(line, "info,kg::traversal=debug (EMBRA_LOG, from embra.loglevel on the kernel line)");
    }

    #[test]
    fn a_spec_with_only_targets_keeps_the_info_floor() {
        let (targets, _) = log_filter_from("kg::traversal=debug");
        assert_eq!(targets.default_level(), Some(LevelFilter::INFO));
    }

    #[test]
    fn a_spec_that_does_not_parse_falls_back_to_info_and_the_line_names_it() {
        let (targets, line) = log_filter_from("info,kg::traversal=loud");
        assert_eq!(targets.default_level(), Some(LevelFilter::INFO));
        assert!(line.starts_with("info (the default; EMBRA_LOG 'info,kg::traversal=loud' does not parse"), "{line}");
    }
}
