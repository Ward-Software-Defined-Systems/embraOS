//! Service supervisor for embrad.
//!
//! Manages the lifecycle of all embraOS services:
//! - Start in dependency order
//! - Health check polling
//! - Restart on failure with exponential backoff
//! - Graceful shutdown in reverse order

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tracing::{info, warn, error};

use crate::display::{Gl, GPU_TRIAL, Profile, Software};
use embra_boot::{Cmdline, KioskMode, KioskPaint};

/// WardSONDB's data directory on DATA: the `--data-dir` the database is
/// started with, and where its engine marker lives (`boot::remove_empty_engine_marker`).
pub(crate) const DATABASE_DIR: &str = "/embra/data/wardsondb";

/// What the OS's two databases are both told beside their places. No scan
/// accelerator: no query here is made for one, and it is off until it is
/// given fields. And how much of DATA has to be free for a write that adds
/// to it: the one with the fjall engine answers yes to a document that it
/// loses where its disk is full.
pub(crate) fn database_options() -> [String; 3] {
    ["--no-bitmap".to_string(), "--min-free-mb".to_string(), embra_boot::layout::DATABASE_FLOOR_MIB.to_string()]
}

/// Service definition. There is no dependency list: `register_services`
/// registers each service after everything it needs, and registration
/// order is the start order (and, reversed, the stop order).
#[derive(Clone)]
pub struct ServiceDef {
    pub name: String,
    pub binary: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub health_check: HealthCheck,
    pub restart_policy: RestartPolicy,
    /// An essential service that fails to start halts the boot (`start_all`
    /// returns the error). The display console and its udevd are not
    /// essential: a start that fails is logged and the boot goes on, the
    /// web console at its URLs.
    pub essential: bool,
}

#[derive(Clone)]
pub enum HealthCheck {
    /// The database over TLS, under its own name: its health answered, and
    /// a request without its key refused (`wait_for_health`).
    Database { address: std::net::SocketAddr, timeout: Duration },
    /// gRPC health check on a port
    Grpc { port: u16, timeout: Duration },
    /// The web console at its door. embrad itself listens on the port
    /// (`doors`), so a connection to it says nothing: one is made, its
    /// side ended with nothing said, and the web console is up once it
    /// ends that connection ([`taken_up`]).
    Door { port: u16, timeout: Duration },
    /// Just check if the process is alive
    ProcessAlive,
}

/// Restart budget for a supervised service. `max_restarts` is a BURST
/// limit, not a per-boot total: once a restarted service has run for
/// `stable_after`, its `restart_count` resets to 0 (see
/// [`restart_budget_reset_due`]), so ten isolated exits over a long uptime
/// never halt it — only ten exits in quick succession do. `stable_after`
/// must exceed `backoff_max`, or a crash loop pacing itself at the maximum
/// backoff could reset its own budget (pinned by a test).
#[derive(Clone)]
pub struct RestartPolicy {
    pub max_restarts: u32,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Continuous run time after which the restart budget resets.
    pub stable_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 10,
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
        }
    }
}

/// The budget resets once a restarted service (`restart_count > 0`) has
/// run continuously for `stable_after`. A never-restarted service has
/// nothing to reset; a service that keeps dying before the window never
/// resets, so a crash loop still reaches `max_restarts` and halts.
fn restart_budget_reset_due(restart_count: u32, running_for: Duration, stable_after: Duration) -> bool {
    restart_count > 0 && running_for >= stable_after
}

/// Exponential backoff before the next restart attempt: `base * 2^count`,
/// capped at `backoff_max` (1 s, 2 s, 4 s, … 30 s with the defaults).
fn backoff_for(policy: &RestartPolicy, restart_count: u32) -> Duration {
    std::cmp::min(
        policy.backoff_base * 2u32.saturating_pow(restart_count),
        policy.backoff_max,
    )
}

/// Running service state
struct ServiceState {
    def: ServiceDef,
    child: Option<Child>,
    pid: Option<u32>,
    /// When it was started, and once it has passed its check, when it did:
    /// the time a slow start took is no time it ran stably.
    started_at: Option<Instant>,
    restart_count: u32,
    status: ServiceStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ServiceStatus {
    Stopped,
    Starting,
    Running,
    Failed(String),
    Halted, // The restart budget is used up — not restarted again
}

pub struct Supervisor {
    /// The web console's access token (web mode): the one kept on STATE, or
    /// made and stored by this boot (`embra_boot::web_token`). It is handed
    /// to embra-web in its environment and printed in the boot banner; a
    /// request of the operator's replaces it while the services run
    /// (`rotate_web_token`).
    web_token: Option<String>,
    /// Whether the token is on STATE, so that the next boot's is the same
    /// one: the banner says which.
    web_token_stored: bool,
    /// Where the token is kept: STATE's directory for it (a test passes its
    /// own).
    web_token_dir: PathBuf,
    /// STATE, where what the operator stored for the brain is (its provider
    /// and the keys: `brain_stored`); a test passes its own.
    state_dir: PathBuf,
    /// A request for a new token failed in this boot. It is not tried again
    /// every few seconds; the request stays on STATE for the next boot.
    web_token_rotation_failed: bool,
    /// Where the services' tokens for the trust service and the copy of its
    /// CA certificate are written (`embra_common::tls::TOKENS_DIR`; a test
    /// passes its own).
    trust_dir: PathBuf,
    /// Where the database's key and certificate are made before it starts
    /// (`embra_common::tls::DATABASE_*`; a test passes its own).
    database_files: crate::credentials::DatabaseFiles,
    /// The stdio of the boot, kept before the log redirect for the serial
    /// console's restarts (`keep_boot_stdio`, #29).
    boot_stdio: Option<(std::fs::File, std::fs::File)>,
    /// The web console's two ports, which embrad itself listens on from
    /// before any service runs until the machine stops, and hands to every
    /// web console it starts (`doors`); `None` in the serial console's
    /// mode, and where they could not be opened (the web console then
    /// binds them itself).
    web_doors: Option<crate::doors::Doors>,
    /// In start order.
    services: Vec<ServiceState>,
    /// The kernel line, read once: the `embra.*` knobs the services are
    /// registered with (the last occurrence of each wins).
    cmdline: Cmdline,
    /// The display console is registered (udevd and embra-kiosk after
    /// embra-web): the banner says so.
    kiosk: bool,
    /// The card the display console shows, and how it is drawn there
    /// (`display.rs`): the banner names both, and a console on the GPU that
    /// stops within its trial is drawn in software for the rest of the boot.
    kiosk_card: Option<crate::display::Card>,
    /// What the display console's card offers, when it is a virtual
    /// machine's own and was asked (display.rs): for the record.
    kiosk_offers: Option<String>,
    /// The question a virtual machine's own card is asked
    /// (`embra_boot::virtual_gpu::ask`); a test has one of its own.
    ask_card: crate::display::Ask,
    /// The GL the display console's renderer said it draws with, in this
    /// run of the launcher (`note_kiosk_renderer`); none for a console in
    /// software, and until the renderer has said it.
    kiosk_renderer: Option<String>,
    /// The launcher's log, where its renderer says it.
    kiosk_log: PathBuf,
    kiosk_profile: Option<Profile>,
    /// Where the device nodes are (`/dev/dri`; a test build reads none of
    /// the host's).
    dev_dri: PathBuf,
    /// Where the display console's card and drawing are put on record for
    /// the brain (`embra_boot::DisplayConsole`; a test build writes none
    /// unless a test names a place).
    display_record: PathBuf,
    /// The model server of native models (experimental): no service of the
    /// list above, kept by the reconcile loop's tick as the settings on
    /// STATE say (`native_model.rs`).
    model_server: crate::native_model::Keeper,
    /// The swarm service (embraOS-Epoch-Swarm, experimental): no service
    /// of the list above either, kept by the reconcile loop's tick while
    /// the operator's setting on STATE says on (`swarm.rs`).
    swarm: crate::swarm::Keeper,
    /// The QNM service (embraOS-QNM, experimental): no service of the list
    /// above either, kept by the reconcile loop's tick while the operator's
    /// setting on STATE says on and a soul is sealed (`qnm.rs`).
    qnm: crate::qnm::Keeper,
}

impl Supervisor {
    /// A supervisor over this machine's kernel line (the tests; `main`
    /// reads the line once and passes it to `with_cmdline`).
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_cmdline(Cmdline::read())
    }

    pub fn with_cmdline(cmdline: Cmdline) -> Self {
        Self {
            web_token: None,
            web_token_stored: false,
            web_token_dir: web_token_dir(),
            state_dir: state_dir(),
            web_token_rotation_failed: false,
            trust_dir: trust_dir(),
            database_files: database_files(),
            boot_stdio: None,
            web_doors: None,
            services: Vec::new(),
            model_server: crate::native_model::Keeper::new(cmdline.native(), cmdline.native_gpu()).drafting(cmdline.native_draft()),
            swarm: crate::swarm::Keeper::new(cmdline.swarm()),
            qnm: crate::qnm::Keeper::new(cmdline.qnm()),
            cmdline,
            kiosk: false,
            kiosk_card: None,
            kiosk_offers: None,
            ask_card: embra_boot::virtual_gpu::ask,
            kiosk_renderer: None,
            kiosk_log: PathBuf::from(KIOSK_LOG),
            kiosk_profile: None,
            dev_dri: dev_dri_dir(),
            display_record: display_record_path(),
        }
    }

    /// One tick of the model server's keeper: the reconcile loop calls it
    /// after the pass over the services.
    pub async fn keep_model_server(&mut self) {
        self.model_server.tick().await;
    }

    /// The model server's first record of the boot, before any service
    /// starts: what the settings ask, nothing started yet
    /// (`native_model::Keeper::announce`). The reconcile loop's ticks take
    /// it from there.
    pub fn announce_model_server(&mut self) {
        self.model_server.announce();
    }

    /// One tick of the swarm service's keeper: the reconcile loop calls it
    /// after the model server's.
    pub async fn keep_swarm(&mut self) {
        self.swarm.tick().await;
    }

    /// The swarm service's first record of the boot, before any service
    /// starts: what the setting asks, nothing started yet
    /// (`swarm::Keeper::announce`).
    pub fn announce_swarm(&mut self) {
        self.swarm.announce();
    }

    /// The QNM service's first record of the boot, before any service
    /// starts: what the setting and the seal ask, nothing started yet
    /// (`qnm::Keeper::announce`).
    pub fn announce_qnm(&mut self) {
        self.qnm.announce();
    }

    /// One tick of the QNM service's keeper: the operator's setting and
    /// the seal are followed, the service is started, found answering,
    /// asked how it stands, or ended.
    pub async fn keep_qnm(&mut self) {
        self.qnm.tick().await;
    }

    /// Register all embraOS services in dependency order: `start_all`
    /// starts them in the order they are registered here.
    pub fn register_services(&mut self) {
        // Before a service is registered, and so before any program of
        // another user runs: the web console's two ports are embrad's own.
        if self.cmdline.web_console() {
            self.hold_web_doors(crate::doors::Doors::open());
        }
        self.register_services_with(display_present(), Path::new(KIOSK_BIN).exists(), Path::new(DRM_SYSFS));
    }

    /// Keeps the web console's two doors, as they were opened (a test's are
    /// on ports of its own). Doors that could not be opened are said: the
    /// web console binds its ports itself then, and they are free while it
    /// is started again.
    fn hold_web_doors(&mut self, opened: std::io::Result<crate::doors::Doors>) {
        match opened {
            Ok(doors) => {
                match doors.addresses() {
                    Ok((console, swarm)) => info!("Web console: its two ports are embrad's own from here on ({console}, {swarm}), and handed to it at every start"),
                    Err(e) => warn!("Web console: where its two doors are could not be read ({e})"),
                }
                self.web_doors = Some(doors);
            }
            Err(e) => warn!("Web console: embrad could not take its two ports ({e}); the web console binds them itself, and they are free while it is started again"),
        }
    }

    /// `register_services` with the machine's facts passed in: whether a
    /// display exists (`/dev/dri/card*`), whether this image carries the
    /// display console's launcher, and the directory where the kernel lists
    /// the displays (`/sys/class/drm`). The tests pass all three.
    pub fn register_services_with(&mut self, display_present: bool, kiosk_available: bool, drm: &Path) {
        // Which engine: fixed in THIS binary when the image is built
        // (scripts/build-image.sh --storage-engine, see crates/embrad/build.rs),
        // rocksdb for a dev build that bypasses the script. WardSONDB itself
        // has both engines compiled in and takes the choice as a flag when
        // it starts.
        let storage_engine = storage_engine();
        info!("WardSONDB storage engine: {}", storage_engine);
        // 1. embra-trustd — no dependencies: every other service's identity
        // comes from it, the database's among them, and it touches no
        // database at its start.
        self.add_service(ServiceDef {
            name: "embra-trustd".to_string(),
            binary: "/usr/bin/embra-trustd".to_string(),
            args: vec![
                // Loopback alone, like the database: its clients are the
                // services beside it, and it mints certificates.
                "--bind".to_string(), "127.0.0.1".to_string(),
                "--port".to_string(), "50001".to_string(),
                "--state-dir".to_string(), "/embra/state".to_string(),
                "--wardsondb-url".to_string(), embra_common::tls::DATABASE_URL.to_string(),
            ],
            env: vec![],
            health_check: HealthCheck::Grpc {
                port: 50001,
                timeout: Duration::from_secs(15),
            },
            restart_policy: RestartPolicy::default(),
            essential: true,
        });

        // 2. WardSONDB — its certificate from embra-trustd
        // Loopback alone (#32): every in-guest client reaches the database at
        // 127.0.0.1:8090, and the QEMU scripts forward no 8090. Over TLS, with
        // the certificate embra-trustd mints for its name under `localhost`,
        // and with an API key on every request but its health's. Its
        // certificate, that certificate's key and its API key are files
        // embrad makes before it starts (`credentials::prepare_database`),
        // passed by their paths: no secret is an argument. The flags are the
        // fork's (`wardsondb --bind`, `--tls`, `--tls-cert`, `--tls-key`,
        // `--api-key-file`).
        let mut wardsondb_args = vec![
            "--storage-engine".to_string(), storage_engine.to_string(),
            "--bind".to_string(), "127.0.0.1".to_string(),
            "--port".to_string(), "8090".to_string(),
            "--data-dir".to_string(), DATABASE_DIR.to_string(),
            // Its log is its stream, as every service's: the file sink
            // beside it is written nowhere. Both went to one file, and the
            // stream wrote over what the sink had appended.
            "--log-file".to_string(), "/dev/null".to_string(),
            "--tls".to_string(),
            "--tls-cert".to_string(), embra_common::tls::DATABASE_CERT.to_string(),
            "--tls-key".to_string(), embra_common::tls::DATABASE_CERT_KEY.to_string(),
            "--api-key-file".to_string(), embra_common::tls::DATABASE_API_KEY.to_string(),
        ];
        wardsondb_args.extend(database_options());
        // `embra.dbverbose=1`: WardSONDB's per-request log lines are opt-in
        // (`--verbose`); the default boot keeps the tmpfs log at
        // lifecycle/warn/error. An older WardSONDB rejects the flag and
        // does not start.
        if self.cmdline.db_verbose() {
            info!("WardSONDB verbose request logging enabled (embra.dbverbose=1)");
            wardsondb_args.push("--verbose".to_string());
        }
        self.add_service(ServiceDef {
            name: "wardsondb".to_string(),
            binary: "/usr/bin/wardsondb".to_string(),
            args: wardsondb_args,
            // No colour codes in its log. The database alone is told so: the
            // consoles' colours hang on the same variable.
            env: vec![("NO_COLOR".to_string(), "1".to_string())],
            health_check: HealthCheck::Database {
                address: embra_common::tls::DATABASE_ADDRESS,
                timeout: Duration::from_secs(30),
            },
            restart_policy: RestartPolicy::default(),
            essential: true,
        });

        // 3. embra-apid — depends on embra-trustd
        self.add_service(ServiceDef {
            name: "embra-apid".to_string(),
            binary: "/usr/bin/embra-apid".to_string(),
            args: vec![
                // Loopback alone: the console, embra-web and the health
                // check dial 127.0.0.1, and the stream answers without
                // authentication. The REST port stays on every interface.
                "--grpc-bind".to_string(), "127.0.0.1".to_string(),
                "--grpc-port".to_string(), "50000".to_string(),
                "--rest-port".to_string(), "8443".to_string(),
                "--brain-addr".to_string(), "127.0.0.1:50002".to_string(),
                "--trust-addr".to_string(), embra_common::tls::TRUST_ADDRESS.to_string(),
            ],
            env: vec![],
            health_check: HealthCheck::Grpc {
                port: 50000,
                timeout: Duration::from_secs(15),
            },
            restart_policy: RestartPolicy::default(),
            essential: true,
        });

        // 4. embra-brain — depends on wardsondb, embra-apid
        // The provider, its key, the GitHub token and the two bearers are read
        // from STATE at every start (`brain_stored`, in `start_service`): the
        // definition holds none of them.
        // Loopback alone: embra-apid beside it is the brain's one client.
        let brain_args = vec![
            "--bind".to_string(), "127.0.0.1".to_string(),
            "--port".to_string(), "50002".to_string(),
            "--wardsondb-url".to_string(), embra_common::tls::DATABASE_URL.to_string(),
        ];

        // A GitHub token and an update source (its URL may carry a password)
        // stored before with the default mode are narrowed to root's.
        for name in ["github_token", embra_boot::update_source::NAME] {
            keep_private(&self.state_dir.join(name));
        }
        let mut brain_env: Vec<(String, String)> = Vec::new();
        // `embra.loglevel=<spec>`: the brain's `EMBRA_LOG`, an env-filter
        // Targets spec such as "info,kg::traversal=debug" (no spaces: kernel
        // arguments are space-split). Absent, the brain's INFO default.
        if let Some(spec) = self.cmdline.log_level() {
            info!("Brain log filter from cmdline (embra.loglevel): {}", spec);
            brain_env.push(("EMBRA_LOG".to_string(), spec.to_string()));
        }

        self.add_service(ServiceDef {
            name: "embra-brain".to_string(),
            binary: "/usr/bin/embra-brain".to_string(),
            args: brain_args,
            env: brain_env,
            health_check: HealthCheck::Grpc {
                port: 50002,
                timeout: Duration::from_secs(30),
            },
            restart_policy: RestartPolicy::default(),
            essential: true,
        });

        // 5. Operator UI — depends on embra-brain.
        // The brain is single-conversation (one shared SessionManager /
        // in_turn gate), so exactly one console→brain client may run.
        // Web mode (the last word of `embra.web` and `embra.tui` on the
        // kernel line): embra-web, which spawns the sole PTY-hosted
        // embra-console internally. Otherwise the serial embra-console TUI.
        if self.cmdline.web_console() {
            // The web console's gate: the token kept on STATE, or a new one
            // stored there (a first boot, the operator's request), in
            // embra-web's environment (never an argument: `ps` shows those)
            // and in the URL the banner prints. Without a token there is no
            // gate, and an open console is worse than none: the error stays
            // on the serial console, and `EMBRA_TUI=1` still boots the TUI.
            use embra_boot::web_token::Origin;
            let boot = match embra_boot::web_token::for_boot(&self.web_token_dir) {
                Ok(b) => b,
                Err(e) => {
                    error!("Web mode: no access token could be minted ({e}); embra-web is NOT started. Boot with EMBRA_TUI=1 for the serial console.");
                    // Nothing will serve the doors: a caller is refused,
                    // and none waits for a web console that never comes.
                    self.web_doors = None;
                    return;
                }
            };
            match &boot.origin {
                Origin::Kept => info!("Web console: the access token kept on STATE"),
                Origin::Made => info!("Web console: a new access token, stored on STATE"),
                Origin::NotStored(e) => warn!("Web console: a new access token that could not be stored on STATE ({e}); the next boot makes another"),
            }
            self.web_token_stored = !matches!(boot.origin, Origin::NotStored(_));
            let token = boot.token;
            self.web_token = Some(token.clone());
            info!("Web mode (embra.web=1): registering embra-web; serial console skipped");
            let mut args = vec![
                "--port".to_string(), "3345".to_string(),
                // The swarm page's own door (experimental), kept by the
                // same process; the console's is the one that is
                // waited for.
                "--swarm-port".to_string(), "3346".to_string(),
                "--apid-addr".to_string(), "127.0.0.1:50000".to_string(),
                "--trust-addr".to_string(), embra_common::tls::TRUST_ADDRESS.to_string(),
                "--console-bin".to_string(), "/usr/bin/embra-console".to_string(),
            ];
            // Both ports' sockets, which embrad holds: the web console
            // serves on them and binds nothing (`doors`, `start_service`).
            if let Some(doors) = &self.web_doors {
                args.extend(doors.args());
            }
            self.add_service(ServiceDef {
                name: "embra-web".to_string(),
                binary: "/usr/bin/embra-web".to_string(),
                args,
                env: vec![("EMBRA_WEB_TOKEN".to_string(), token.clone())],
                // embra-web serves its doors only *after* it has fetched
                // its serving cert from embra-trustd, so a connection it
                // takes up is a real readiness signal (cert acquired +
                // HTTPS listener up). A connection alone is none: embrad
                // itself listens on 3345. Generous timeout covers trustd
                // warm-up + cert gen.
                health_check: HealthCheck::Door {
                    port: 3345,
                    timeout: std::time::Duration::from_secs(45),
                },
                restart_policy: RestartPolicy::default(),
                essential: true,
            });
            // 6. The display console — depends on embra-web: the web
            // console rendered on the machine's display by WPE WebKit
            // through cog's DRM platform, input through libinput over
            // udev, which embrad starts first (`udevd`, seeded with the
            // input devices once it runs). `display_console` decides: on
            // where a display exists unless `embra.kiosk=0`; and none
            // where the kernel lists cards and none of them has a
            // connector (`display::no_card_has_a_connector`: a compute
            // card alone has nothing to show it on). Neither service is
            // essential: a display console that cannot start is logged and
            // the boot continues; the web console stays at its URLs.
            if embra_boot::cmdline::display_console(true, self.cmdline.kiosk(), display_present) {
                let cards = crate::display::cards(&self.dev_dri, drm);
                if crate::display::no_card_has_a_connector(&cards) {
                    let labels: Vec<String> = cards.iter().map(crate::display::Card::label).collect();
                    info!("Display console: not registered: no card has a display connector ({}); the web console stays at its URLs", labels.join(", "));
                } else if !kiosk_available {
                    info!("A display is present, but this image carries no display console ({KIOSK_BIN} absent)");
                } else {
                    info!("Display console: registering udevd and embra-kiosk after embra-web (embra.kiosk=0 boots without them)");
                    self.kiosk = true;
                    self.add_service(ServiceDef {
                        name: "udevd".to_string(),
                        binary: UDEVD_BIN.to_string(),
                        args: vec![],
                        env: vec![],
                        health_check: HealthCheck::ProcessAlive,
                        restart_policy: RestartPolicy::default(),
                        essential: false,
                    });
                    // The card the console shows and how it is drawn there
                    // (display.rs). A connector of that card that reports a
                    // display which never answered is switched off first,
                    // so that neither cog nor the mode below takes it.
                    let forced = video_option_forces_a_connector(self.cmdline.tokens());
                    let card = crate::display::display_card(&cards).cloned();
                    if let Some(card) = &card {
                        for name in crate::display::switch_off_phantoms(drm, &card.name, forced) {
                            info!("Display console: {name} reports a display that sent no EDID beside one that did; it is switched off for this boot");
                        }
                    }
                    // A virtual machine's own card is asked what the
                    // hypervisor lets it offer, before anything is drawn
                    // through it: its driver binds with 3D switched on and
                    // with it off alike, and the answer decides how the
                    // console is drawn there.
                    let asked = card.as_ref().and_then(|card| crate::display::asked(&self.dev_dri, drm, card, self.ask_card));
                    let offers = card.as_ref().zip(asked.as_ref()).map(|(card, asked)| match asked {
                        crate::display::Asked::Offers(_, offers) => {
                            info!("Display console: {} offers {offers}", card.label());
                            offers.clone()
                        }
                        crate::display::Asked::Failed(why) => {
                            warn!("Display console: {} could not be asked what it offers ({why})", card.label());
                            format!("unknown (the card could not be asked: {why})")
                        }
                    });
                    let profile = crate::display::profile(card.as_ref(), self.cmdline.kiosk_gpu(), asked.as_ref());
                    match &card {
                        Some(card) => info!("Display console: {}, {}", card.label(), profile.words()),
                        None => info!("Display console: no card under {}, {}", self.dev_dri.display(), profile.words()),
                    }
                    let wanted = self.cmdline.kiosk_mode();
                    let mut mode = kiosk_video_mode(wanted, &connected_display_modes(drm));
                    if mode.is_none() {
                        // The kernel's list may be a shortened one
                        // (`redetect_displays`): the displays are detected
                        // once more before the display console is left
                        // with the display's own mode, and before the
                        // device scale is taken from that list.
                        if video_option_forces_a_connector(self.cmdline.tokens()) {
                            info!("Display console: a video= option on the kernel line forces a connector; the displays are not detected again");
                        } else {
                            redetect_displays(drm);
                            // `detect` clears the switch-off as well.
                            if let Some(card) = &card {
                                crate::display::switch_off_phantoms(drm, &card.name, forced);
                            }
                            mode = kiosk_video_mode(wanted, &connected_display_modes(drm));
                            if let Some((w, h)) = mode {
                                info!("Display console: {w}x{h} is in the kernel's list after the displays were detected again");
                            }
                        }
                    }
                    if let (Some(KioskMode::Size(w, h)), None) = (wanted, mode) {
                        warn!("embra.kioskmode={w}x{h}: not a mode every connected display offers; the display console keeps the display's own");
                    }
                    match mode {
                        Some((w, h)) => info!("Display console: asking the display for {w}x{h}"),
                        None => info!("Display console: the display's own video mode"),
                    }
                    let width = mode.map_or_else(|| display_width_px(drm), |(w, _)| w);
                    let scale = self.cmdline.kiosk_scale().unwrap_or_else(|| device_scale(width));
                    let paint = self.cmdline.kiosk_paint();
                    if paint == KioskPaint::Cpu {
                        info!("Display console: the page's layers are painted by Skia's CPU code alone (embra.kioskpaint=cpu)");
                    }
                    self.add_service(ServiceDef {
                        name: "embra-kiosk".to_string(),
                        binary: KIOSK_BIN.to_string(),
                        args: kiosk_args(scale, profile),
                        env: kiosk_env(&token, self.cmdline.keyboard_layout(), mode, paint, profile),
                        health_check: HealthCheck::ProcessAlive,
                        restart_policy: RestartPolicy::default(),
                        essential: false,
                    });
                    self.kiosk_card = card;
                    self.kiosk_offers = offers;
                    self.kiosk_profile = Some(profile);
                    self.record_display_console();
                }
            }
        } else {
            // The terminal size from the kernel line (`embra.cols`,
            // `embra.rows`, run-qemu.sh's host terminal), 80×24 without it.
            let (term_cols, term_rows) = self.cmdline.terminal_size();
            info!("Terminal size from cmdline: {}x{}", term_cols, term_rows);
            // `embra.graphics=<mode>`: the serial console's image protocol
            // (`EMBRA_TUI_GRAPHICS`: halfblocks, sixel, kitty, iterm2, auto,
            // off); absent, the console's halfblocks default. The web PTY
            // console is embra-web's own child and not governed by this.
            let mut console_env: Vec<(String, String)> = Vec::new();
            if let Some(mode) = self.cmdline.graphics() {
                info!("Serial console graphics from cmdline (embra.graphics): {}", mode);
                console_env.push(("EMBRA_TUI_GRAPHICS".to_string(), mode.to_string()));
            }
            self.add_service(ServiceDef {
                name: "embra-console".to_string(),
                binary: "/usr/bin/embra-console".to_string(),
                args: vec![
                    "--apid-addr".to_string(), "127.0.0.1:50000".to_string(),
                    "--device".to_string(), "/dev/ttyS0".to_string(),
                    "--columns".to_string(), term_cols.to_string(),
                    "--rows".to_string(), term_rows.to_string(),
                ],
                env: console_env,
                health_check: HealthCheck::ProcessAlive,
                restart_policy: RestartPolicy::default(),
                essential: true,
            });
        }
    }

    fn add_service(&mut self, def: ServiceDef) {
        self.services.push(ServiceState {
            def,
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Stopped,
        });
    }

    /// Start all services in registration order, each service's token for
    /// the trust service written first. After embra-trustd starts, its CA
    /// certificate is copied for its clients and the soul is verified.
    /// HALTs if verification fails.
    pub async fn start_all(&mut self) -> Result<()> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let as_root = unsafe { libc::geteuid() } == 0;
        crate::credentials::make_tokens(&self.trust_dir, as_root)
            .map_err(|e| anyhow::anyhow!("the services' tokens for embra-trustd could not be written in {} ({e})", self.trust_dir.display()))?;
        for i in 0..self.services.len() {
            let name = self.services[i].def.name.clone();
            let essential = self.services[i].def.essential;
            info!("Starting service: {}", name);

            if let Err(e) = self.start_service(i).await {
                if essential {
                    return Err(e);
                }
                // The display console and its udevd: the boot goes on, and
                // the operator at the display learns why it stays dark.
                warn!("{name} did not start ({e}); not essential, the boot continues");
                embra_boot::console::BootConsole::open()
                    .line(&format!("[embrad] {name} did not start; the web console stays at the URLs above"));
                continue;
            }
            if name == "udevd" {
                seed_udev().await;
            }

            // After spawning the operator UI, redirect embrad's output to
            // a log file: serial console needs ttyS0 clean for the TUI;
            // web mode wants ttyS0 quiet (operator is on the browser). The
            // stdio of the boot is kept first, for the serial console's
            // restarts (#29).
            if (name == "embra-console" || name == "embra-web") && std::process::id() == 1 {
                if name == "embra-console" {
                    self.boot_stdio = keep_boot_stdio();
                }
                if name == "embra-web" {
                    // embra-web is healthy now (a connection to :3345
                    // taken up ⇒ cert acquired + HTTPS serving). Print a
                    // clear readiness
                    // line to the serial console *before* the redirect —
                    // web mode goes quiet after this and the operator
                    // works from the browser.
                    use std::fmt::Write as _;
                    let mut b = String::new();
                    let _ = writeln!(b);
                    let _ = writeln!(b,
                        "\x1b[1;32m  \u{2713} embraOS boot complete \u{2014} web console is ready\x1b[0m");
                    // One line an address: the forwarded one always, then
                    // every address this machine holds on a network (a
                    // lease on a bridged network or a real host, an address
                    // the operator set). QEMU's user network leases
                    // 10.0.2.15, which no line names (unreachable from
                    // outside).
                    let leases = embra_boot::net_lease::read();
                    // The machine's name under `.local`, while mDNS answers to it.
                    let local = embra_boot::mdns::name_in_use(Path::new(embra_boot::mdns::STATUS_PATH));
                    let urls = embra_boot::net_lease::console_urls(self.web_token.as_deref().unwrap_or(""), &leases, local.as_deref());
                    for line in banner_url_lines(&urls, leases.is_empty()) {
                        let _ = writeln!(b, "{line}");
                    }
                    // The swarm page, at the same addresses on its own port.
                    for line in banner_swarm_lines(self.web_token.as_deref().unwrap_or(""), &leases, local.as_deref()) {
                        let _ = writeln!(b, "{line}");
                    }
                    // Printed here and nowhere else, except where the display
                    // console runs: its menu shows the URL again (embra-web's
                    // `/api/console-url`, answered to the machine's own browser
                    // alone), the display console covering this copy.
                    let _ = writeln!(b, "    \x1b[2m{}\x1b[0m", banner_token_note(self.web_token_stored, self.kiosk));
                    if self.kiosk {
                        let _ = writeln!(b,
                            "    \x1b[2mThe display shows this console too (embra.kiosk=0 boots without it).\x1b[0m");
                        let _ = writeln!(b, "    \x1b[2m{}\x1b[0m", banner_kiosk_line(self.kiosk_card.as_ref(), self.kiosk_profile));
                    }
                    if let Ok(release) = embra_boot::Release::read() {
                        let slot = match self.cmdline.slot() {
                            Ok(Some(s)) if self.cmdline.trial() => format!(", slot {s} (trial boot, confirmed once every service is up)"),
                            Ok(Some(s)) => format!(", slot {s}"),
                            _ => String::new(),
                        };
                        let _ = writeln!(b, "    \x1b[2membraOS {} ({}, {}){slot}\x1b[0m", release.version, release.build_id, release.engine);
                    }
                    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
                    let of = |point: &str| embra_boot::luks::mount_is_encrypted(&mounts, Path::new("/sys"), point);
                    if let Some(line) = banner_encryption_line(embra_boot::luks::encryption_word(of("/embra/state"), of("/embra/data"))) {
                        let _ = writeln!(b, "    \x1b[2m{line}\x1b[0m");
                    }
                    // A clock that is still the image's build time: every
                    // certificate date is checked against it, and this is
                    // where the operator learns why they are refused.
                    for line in crate::clock::banner_lines(embra_boot::ClockStatus::read().as_ref()) {
                        let _ = writeln!(b, "    \x1b[1;33m{line}\x1b[0m");
                    }
                    let _ = writeln!(b);
                    // Both consoles: the serial line and the display.
                    crate::console::emit_bytes(b.as_bytes());
                }
                info!("Redirecting embrad output to log file");
                if let Ok(log) = new_log(Path::new("/embra/ephemeral/embrad.log")) {
                    use std::os::unix::io::AsRawFd;
                    let fd = log.as_raw_fd();
                    unsafe {
                        libc::dup2(fd, 1); // stdout
                        libc::dup2(fd, 2); // stderr
                    }
                    std::mem::forget(log);
                }
                // The boot phase ends here: the display got its copy of
                // every line so far, and the log file gets the rest.
                crate::console::end_boot_phase();
            }

            // After embra-trustd is up: its CA certificate where its clients
            // read it, then the database's files from it.
            if name == "embra-trustd" {
                let ca = Path::new(embra_boot::names::PKI_DIR).join("ca.crt");
                crate::credentials::copy_authority(&ca, &self.trust_dir, as_root)
                    .map_err(|e| anyhow::anyhow!("the CA certificate {} could not be copied for the services ({e})", ca.display()))?;
                crate::credentials::prepare_database(&self.trust_dir, embra_common::tls::TRUST_ADDRESS, &self.database_files)
                    .await
                    .map_err(|e| anyhow::anyhow!("the database's certificate and key could not be made ({e:#})"))?;
            }
            // After the database is up, and its key proven in force: the soul.
            if name == "wardsondb" {
                self.verify_soul().await?;
            }
        }
        Ok(())
    }

    async fn start_service(&mut self, index: usize) -> Result<()> {
        let boot_stdio = self
            .boot_stdio
            .as_ref()
            .and_then(|(i, o)| Some((i.try_clone().ok()?, o.try_clone().ok()?)));
        let svc = &mut self.services[index];
        svc.status = ServiceStatus::Starting;

        let mut cmd = Command::new(&svc.def.binary);
        cmd.args(&svc.def.args);
        for (key, val) in &svc.def.env {
            cmd.env(key, val);
        }
        if svc.def.name == "embra-brain" {
            let (args, env) = brain_stored(&self.state_dir, |name| std::env::var(name).ok());
            cmd.args(args);
            cmd.envs(env);
        }
        // embra-console gets stdin/stdout for the TUI (serial console):
        // the stdio of the boot, kept before the log redirect, once that
        // has happened — a console started again later would otherwise
        // inherit the log file and draw its screen into it (#29) — and
        // embrad's own before it. stderr goes to a log file to prevent
        // embrad log bleed-through. A log file that cannot be opened (or
        // cloned for the second stream) sends that stream nowhere; nothing
        // here can panic PID 1.
        if svc.def.name == "embra-console" {
            match boot_stdio {
                Some((stdin, stdout)) => {
                    cmd.stdin(Stdio::from(stdin));
                    cmd.stdout(Stdio::from(stdout));
                }
                None => {
                    cmd.stdin(Stdio::inherit());
                    cmd.stdout(Stdio::inherit());
                }
            }
            let log_path = "/embra/ephemeral/embra-console.log";
            cmd.stderr(match service_log(Path::new(log_path)) {
                Ok(f) => Stdio::from(f),
                Err(_) => Stdio::null(),
            });
        } else {
            let log_path = service_log_path(&svc.def.name);
            let (out, err) = match service_log(Path::new(&log_path)) {
                Ok(f) => match f.try_clone() {
                    Ok(f2) => (Stdio::from(f), Stdio::from(f2)),
                    Err(_) => (Stdio::from(f), Stdio::null()),
                },
                Err(_) => (Stdio::null(), Stdio::null()),
            };
            // The machine's console is the serial console's to read.
            cmd.stdin(Stdio::null());
            cmd.stdout(out);
            cmd.stderr(err);
        }
        embra_boot::exec::stdio_alone(cmd.as_std_mut());
        // The web console alone is handed its two doors; every other
        // program is started with them closed.
        if svc.def.name == "embra-web"
            && let Some(doors) = &self.web_doors
        {
            doors.hand_over(&mut cmd);
        }
        if svc.def.name == "embra-kiosk" {
            prepare_kiosk_dirs();
            // The display's VT is parked while the kiosk draws: fbcon off
            // the framebuffer, the keyboard out of the VT layer (no
            // Ctrl+Alt+Fn, no Ctrl+Alt+Del). Given back when it stops.
            if let Err(e) = embra_boot::vt::take_graphics() {
                warn!("the display's VT could not be parked ({e}); the kernel console may draw over the display console");
            }
        }
        cmd.kill_on_drop(true);

        let child = cmd.spawn().map_err(|e| {
            let msg = format!("Failed to spawn {}: {}", svc.def.name, e);
            svc.status = ServiceStatus::Failed(msg.clone());
            anyhow::anyhow!(msg)
        })?;

        let pid = child.id();
        svc.child = Some(child);
        svc.pid = pid;
        svc.started_at = Some(Instant::now());
        if svc.def.name == "embra-kiosk" {
            KIOSK_PID.store(pid.unwrap_or(0), Ordering::Relaxed);
        }

        info!("Spawned {} (pid={:?})", svc.def.name, pid);

        // Give the process a moment to start (or crash)
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Check if it already exited (crash on startup)
        if let Some(ref mut child) = svc.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let name = svc.def.name.clone();
                    let msg = fold_refusal(format!("{} exited immediately with status: {:?}", name, status), &name, refusal_of(&name).as_deref());
                    // stdout+stderr were redirected to the log file — read its tail
                    // onto both consoles before the halt.
                    crate::console::emit(&format!("[embrad] DIAG: {}", msg));
                    dump_log_tail(&name, 30);
                    error!("{}", msg);
                    svc.status = ServiceStatus::Failed(msg.clone());
                    svc.child = None;
                    return Err(anyhow::anyhow!(msg));
                }
                Ok(None) => {} // Still running, good
                Err(e) => {
                    warn!("Could not check {} status: {}", svc.def.name, e);
                }
            }
        }

        // Wait for health check
        if let Err(e) = self.wait_for_health(index).await {
            let name = self.services[index].def.name.clone();
            let e = anyhow::anyhow!(fold_refusal(e.to_string(), &name, refusal_of(&name).as_deref()));
            crate::console::emit(&format!("[embrad] DIAG: {} health check failed: {}", name, e));

            dump_log_tail(&name, 20);
            // Also check if process is still alive
            if let Some(ref mut child) = self.services[index].child {
                match child.try_wait() {
                    Ok(Some(status)) => crate::console::emit(&format!("[embrad] DIAG: {} process exited with: {:?}", name, status)),
                    Ok(None) => crate::console::emit(&format!("[embrad] DIAG: {} process is still running but not responding on health endpoint", name)),
                    Err(e2) => crate::console::emit(&format!("[embrad] DIAG: {} could not check process status: {}", name, e2)),
                }
            }
            // A service that did not pass its check is not left running. At
            // boot this error halts the boot (an essential service); at a
            // later start it was logged, the process went on, and the next
            // look took the live process for the service: one that hung
            // stayed so, and a database whose key was not proven in force
            // answered every program of the machine. Ended in place (a tick
            // that is dropped here leaves the child the supervisor's), it
            // stands as failed and is started and checked again under its
            // budget.
            if let Some(child) = self.services[index].child.as_mut() {
                stop_one(child, &name, STOP_GRACE).await;
            }
            let svc = &mut self.services[index];
            svc.child = None;
            svc.pid = None;
            svc.status = ServiceStatus::Failed(e.to_string());
            return Err(e);
        }

        self.services[index].status = ServiceStatus::Running;
        self.services[index].started_at = Some(Instant::now());
        info!("Service {} is healthy", self.services[index].def.name);
        Ok(())
    }

    /// Waits until a service has passed its check, and no longer than it
    /// runs: nothing else is looked at meanwhile, and one that has ended is
    /// not waited for until the check's time is over.
    async fn wait_for_health(&self, index: usize) -> Result<()> {
        let svc = &self.services[index];
        let Some(pid) = svc.pid else { return self.passes_its_check(index).await };
        tokio::select! {
            checked = self.passes_its_check(index) => checked,
            () = until_it_ended(pid) => bail!("{} ended before it passed its check", svc.def.name),
        }
    }

    async fn passes_its_check(&self, index: usize) -> Result<()> {
        let svc = &self.services[index];
        let check = &svc.def.health_check;
        let within = |timeout: &Duration| check_within(*timeout, svc.restart_count);

        match check {
            HealthCheck::Database { address, timeout } => {
                let timeout = within(timeout);
                // Over TLS, the database's own name verified under the copy of
                // the machine's CA certificate: its health, and then a
                // request without its key, which it must refuse. The
                // database's key file fails open (an unreadable one is a
                // warning there and no authentication), so one that answers
                // without the key is not waited for: the boot stops there.
                use embra_common::tls;
                let deadline = Instant::now() + timeout;
                let config = tls::Authority::from_file(&self.trust_dir.join(tls::CA_FILE))
                    .and_then(|authority| tls::client_config(&authority, None, tls::ALPN_HTTP11))
                    .map_err(|e| anyhow::anyhow!("{} cannot be asked: {e}", svc.def.name))?;
                let asked = |path: &'static str| {
                    let config = config.clone();
                    async move { tokio::time::timeout(DATABASE_ANSWERS_WITHIN, tls::http_get(config, *address, tls::DATABASE_SERVICE, path, &[])).await }
                };
                while Instant::now() < deadline {
                    if let Ok(Ok((200, _))) = asked("/_health").await {
                        return match asked("/").await {
                            Ok(Ok((401, _))) => Ok(()),
                            Ok(Ok((code, _))) => bail!("{} answered a request without its key ({code}): its key file is not in force", svc.def.name),
                            Ok(Err(e)) => bail!("{} did not answer a request without its key ({e})", svc.def.name),
                            Err(_) => bail!("{} did not answer a request without its key within {:?}", svc.def.name, DATABASE_ANSWERS_WITHIN),
                        };
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                bail!("{} failed health check (HTTPS {} did not respond within {:?})",
                    svc.def.name, address, timeout);
            }
            HealthCheck::Grpc { port, timeout } => {
                let timeout = within(timeout);
                let deadline = Instant::now() + timeout;

                while Instant::now() < deadline {
                    // Simple TCP connect check — full gRPC health check can come later
                    match tokio::net::TcpStream::connect(format!("127.0.0.1:{}", port)).await {
                        // A connection that reached itself is no service:
                        // nothing listened, and the kernel gave the dial the
                        // port it dialled (`boot::LISTENED_PORTS` keeps that
                        // from happening). Closed without a TIME_WAIT, which
                        // would keep the port from the service a minute.
                        Ok(stream) if reached_itself(stream.local_addr().ok(), stream.peer_addr().ok()) => {
                            let _ = stream.set_zero_linger();
                            drop(stream);
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        Ok(_) => return Ok(()),
                        Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
                    }
                }
                bail!("{} failed health check (gRPC port {} did not open within {:?})",
                    svc.def.name, port, timeout);
            }
            HealthCheck::Door { port, timeout } => {
                let timeout = within(timeout);
                let deadline = Instant::now() + timeout;
                let address = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, *port));
                // One connection waits at the door for as long as nobody
                // serves it, so the console is seen the moment it serves;
                // a connection that was refused (the door is the web
                // console's own bind, not there yet) is made again.
                while let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
                    match tokio::time::timeout(left, taken_up(address)).await {
                        Ok(true) => return Ok(()),
                        Ok(false) => tokio::time::sleep(Duration::from_millis(500).min(left)).await,
                        Err(_) => break,
                    }
                }
                bail!("{} failed health check (no connection to port {} was taken up within {:?})",
                    svc.def.name, port, timeout);
            }
            HealthCheck::ProcessAlive => {
                // Just check the process exists
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(())
            }
        }
    }

    /// Verify soul via embra-trustd gRPC.
    /// HALTs the system if soul verification fails.
    async fn verify_soul(&self) -> Result<()> {
        info!("Verifying soul via embra-trustd...");

        // Over TLS, the trust service's own name verified under the copy of
        // its CA certificate: the connection and its handshake take
        // `tls::HANDSHAKE_WITHIN` at most, the verdict `SOUL_VERDICT_WITHIN`.
        use embra_common::proto::trust::trust_service_client::TrustServiceClient;
        use embra_common::proto::trust::VerifySoulRequest;
        use embra_common::tls;

        let channel = tls::trust_channel(&self.trust_dir.join(tls::CA_FILE), tls::TRUST_ADDRESS, Some(SOUL_VERDICT_WITHIN))
            .map_err(|e| anyhow::anyhow!("Failed to connect to embra-trustd: {}", e))?;
        let mut client = TrustServiceClient::new(channel);

        let response = client.verify_soul(VerifySoulRequest {
            expected_hash: String::new(),
        }).await.map_err(|e| anyhow::anyhow!("Soul verification RPC failed: {}", e))?;

        let result = response.into_inner();

        match soul_decision(result.valid, &result.error, &result.computed_hash, &result.stored_hash) {
            SoulDecision::Pass => {
                info!("Soul verification PASSED (hash={})", result.computed_hash);
                Ok(())
            }
            SoulDecision::FirstRun => {
                // First run — no soul exists yet. This is expected.
                warn!("No soul found — this appears to be a first run. Continuing boot for Learning Mode.");
                Ok(())
            }
            SoulDecision::Halt(reason) => {
                error!("Soul verification FAILED: {}", reason);
                // Soul exists but verification failed — this is a HALT condition
                error!("HALTING: Soul integrity violation. This system cannot be trusted.");
                halt_system(&format!("Soul verification failed: {}", reason))
            }
        }
    }

    /// Stop all services in reverse dependency order: SIGTERM, a grace
    /// period, SIGKILL (`stop_one`).
    pub async fn stop_all(&mut self) {
        info!("Stopping all services");
        for i in (0..self.services.len()).rev() {
            let name = self.services[i].def.name.clone();
            info!("Stopping {}", name);
            if let Some(ref mut child) = self.services[i].child {
                stop_one(child, &name, STOP_GRACE).await;
            }
            self.services[i].status = ServiceStatus::Stopped;
            self.services[i].child = None;
            if name == "embra-kiosk" {
                release_display();
            }
        }
        // The model server after the brain, its one client.
        self.model_server.stop().await;
        // The swarm service after the brain and the web console, its two
        // clients.
        self.swarm.stop().await;
        // The QNM service after the brain and the swarm service, its two
        // clients.
        self.qnm.stop().await;
    }

    /// The pids of the supervised children that are running: what the
    /// orphan reaper (`reconcile::reap_orphans`) leaves for tokio's `Child`
    /// to collect.
    pub fn child_pids(&self) -> Vec<u32> {
        self.services
            .iter()
            .filter_map(|s| s.child.as_ref().and_then(|c| c.id()))
            .chain(self.model_server.pids())
            .chain(self.swarm.pids())
            .chain(self.qnm.pids())
            .collect()
    }

    /// Check if a service is still running. Returns true if alive.
    ///
    /// Any exit — clean or not — puts the service in `Failed` so the
    /// reconcile loop restarts it: every supervised service is meant to
    /// run for the life of the boot (a clean exit is still an outage).
    /// A service that has run stably for `stable_after` since its last
    /// restart gets its restart budget back.
    pub async fn check_service(&mut self, index: usize) -> bool {
        if let Some(ref mut child) = self.services[index].child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // Process exited
                    let ran = self.services[index].started_at.map(|t| t.elapsed());
                    if self.services[index].def.name == "embra-kiosk" {
                        self.forget_kiosk_renderer();
                        self.kiosk_exited(index, ran);
                    }
                    let name = &self.services[index].def.name;
                    let detail = if status.success() {
                        info!("{} exited cleanly (status 0) — restarting", name);
                        "Exited cleanly (status 0)".to_string()
                    } else {
                        warn!("{} exited with status: {:?}", name, status);
                        format!("Exited: {:?}", status)
                    };
                    self.services[index].status = ServiceStatus::Failed(detail);
                    self.services[index].child = None;
                    false
                }
                Ok(None) => {
                    // Still running — a restarted service that has stayed
                    // up for the stability window earns its budget back.
                    let svc = &mut self.services[index];
                    if let Some(started_at) = svc.started_at
                        && restart_budget_reset_due(
                            svc.restart_count,
                            started_at.elapsed(),
                            svc.def.restart_policy.stable_after,
                        )
                    {
                        info!(
                            "{} stable for {:?} — restart budget reset (was {} of {})",
                            svc.def.name,
                            svc.def.restart_policy.stable_after,
                            svc.restart_count,
                            svc.def.restart_policy.max_restarts
                        );
                        svc.restart_count = 0;
                    }
                    if svc.def.name == "embra-kiosk" {
                        self.note_kiosk_renderer();
                    }
                    true
                }
                Err(e) => {
                    error!("Error checking {}: {}", self.services[index].def.name, e);
                    false
                }
            }
        } else {
            false
        }
    }

    /// The GL a display console on the GPU draws with, read from the
    /// launcher's log once its renderer has named it
    /// (`display::renderer_said`, cog's patch 0014), then said in embrad's
    /// log and put on record with the card: the card's kernel driver is the
    /// same whether Mesa found the GPU's GL behind it or drew in software
    /// under the same profile, and this is what tells a run which it was.
    /// The launcher's log is its own run's (`service_log`), so the line is
    /// this start's. Looked for at each check of the service until it is
    /// there; a console in software has no such line and is not looked at.
    fn note_kiosk_renderer(&mut self) {
        if self.kiosk_renderer.is_some() || !matches!(self.kiosk_profile, Some(Profile::Gpu(_))) {
            return;
        }
        let Some(said) = log_head(&self.kiosk_log).as_deref().and_then(crate::display::renderer_said) else { return };
        info!("Display console: its renderer draws with {said}");
        self.kiosk_renderer = Some(said);
        self.record_display_console();
    }

    /// The launcher has ended: what its renderer said was that run's, and
    /// the record loses it until the next run says its own.
    fn forget_kiosk_renderer(&mut self) {
        if self.kiosk_renderer.take().is_some() {
            self.record_display_console();
        }
    }

    /// A display console on the GPU that stopped within its trial
    /// (`display::GPU_TRIAL`, or a run whose start is unknown) is drawn in
    /// software from its next start to the end of the boot: its definition
    /// takes the software path's environment and loses the GLES renderer,
    /// and both consoles say so. Once a boot: the console in software is
    /// then restarted as any service is.
    fn kiosk_exited(&mut self, index: usize, ran: Option<Duration>) {
        let Some(Profile::Gpu(gl)) = self.kiosk_profile else { return };
        if ran.is_some_and(|ran| ran >= GPU_TRIAL) {
            return;
        }
        let Some(svc) = self.services.get_mut(index) else { return };
        kiosk_to_software(&mut svc.def);
        self.kiosk_profile = Some(Profile::Software(Software::FellBack));
        self.record_display_console();
        let gl = gl.words();
        warn!("embra-kiosk on the GPU ({gl}) stopped after {ran:?}: drawn in software for the rest of this boot");
        embra_boot::console::BootConsole::open().line(&format!(
            "[embrad] the display console on the GPU ({gl}) stopped within {} s; it is drawn in software for the rest of this boot (embra.kioskgpu=off asks for that from the start)",
            GPU_TRIAL.as_secs()
        ));
    }

    /// Put the display console's card and how it is drawn there on record
    /// for the brain (`embra_boot::DisplayConsole`), in the words of the log
    /// line and of the banner. Both are said while embrad's output is still
    /// the boot consoles', before its log file exists, and the display
    /// console then covers the banner: `/status` and `system_status` read
    /// the record. Written when the console is registered, again when one
    /// on the GPU stopped within its trial, and when its renderer has named
    /// the GL it draws with or the launcher that said so has ended. A
    /// virtual machine's own card has what it offers in it.
    fn record_display_console(&self) {
        let Some(profile) = self.kiosk_profile else { return };
        let card = self.kiosk_card.as_ref().map_or_else(|| format!("no card under {}", self.dev_dri.display()), |card| card.label());
        let record = embra_boot::DisplayConsole::new(&card, &profile.words());
        let record = match &self.kiosk_offers {
            Some(offers) => record.offering(offers),
            None => record,
        };
        let record = match &self.kiosk_renderer {
            Some(renderer) => record.drawing_with(renderer),
            None => record,
        };
        if let Err(e) = record.write_to(&self.display_record) {
            warn!("Display console: its record could not be written to {} ({e}); /status and system_status will not say how it is drawn", self.display_record.display());
        }
    }

    /// Attempt to restart a failed service with backoff.
    pub async fn restart_service(&mut self, index: usize) -> Result<()> {
        let svc = &mut self.services[index];

        if svc.status == ServiceStatus::Halted {
            return Ok(()); // Don't restart halted services
        }

        if svc.restart_count >= svc.def.restart_policy.max_restarts {
            error!("{} exceeded max restarts ({})", svc.def.name, svc.def.restart_policy.max_restarts);
            svc.status = ServiceStatus::Halted;
            if svc.def.name == "embra-kiosk" {
                // The display gets its text console back and says why it
                // changed; the web console is unaffected.
                release_display();
                embra_boot::console::BootConsole::open()
                    .line("[embrad] the display console stopped and is not restarted; the web console stays at the URLs above");
            }
            bail!("{} permanently failed", svc.def.name);
        }

        let backoff = backoff_for(&svc.def.restart_policy, svc.restart_count);
        svc.restart_count += 1;

        warn!("Restarting {} (attempt {}, backoff {:?})", svc.def.name, svc.restart_count, backoff);
        tokio::time::sleep(backoff).await;

        self.start_service(index).await
    }

    /// Whether the operator asked for a new access token (`/web-token
    /// rotate`: the brain leaves the request on STATE) and the loop has it
    /// to make: a web console runs on a token, and no request failed in
    /// this boot.
    pub fn web_token_rotation_asked(&self) -> bool {
        self.web_token.is_some()
            && !self.web_token_rotation_failed
            && embra_boot::web_token::rotation_asked(&self.web_token_dir)
    }

    /// The new token in this supervisor and in the environment of the two
    /// services that carry it; they take it at their next start.
    fn take_web_token(&mut self, token: String) {
        for svc in &mut self.services {
            match svc.def.name.as_str() {
                "embra-web" => set_env(&mut svc.def.env, WEB_TOKEN_ENV, token.clone()),
                "embra-kiosk" => set_env(&mut svc.def.env, KIOSK_URL_ENV, kiosk_url(&token)),
                _ => {}
            }
        }
        self.web_token = Some(token);
        self.web_token_stored = true;
    }

    /// The operator's request for a new access token. A new token is made
    /// and stored, and the request removed; then the display console and
    /// the web console are stopped and started again with it, which ends
    /// every connection the old token opened and signs every browser out
    /// (a browser's cookie is the old token). The new URLs go to both
    /// consoles as the banner's did, and never to a log: the tools read the
    /// logs. A request that cannot be answered is said on the consoles, the
    /// token stays as it is, and the request waits for the next boot.
    pub async fn rotate_web_token(&mut self) {
        let token = match embra_boot::web_token::rotate(&self.web_token_dir) {
            Ok(t) => t,
            Err(e) => {
                self.web_token_rotation_failed = true;
                error!("the web console's access token was not made again: {e}; the token stays as it is, and the request is answered by the next boot");
                embra_boot::console::BootConsole::open()
                    .line(&format!("[embrad] the web console's access token was not made again ({e}); the console stays at its URL, and the next boot makes the new token"));
                return;
            }
        };
        info!("The web console's access token was made again on the operator's request; restarting the web console");
        self.take_web_token(token.clone());
        // The display console is a client of the web console: it goes
        // first and comes back last, on the new URL.
        let kiosk = self.services.iter().position(|s| s.def.name == "embra-kiosk");
        let web = self.services.iter().position(|s| s.def.name == "embra-web");
        let kiosk_ran = kiosk.is_some_and(|i| self.services[i].child.is_some());
        if let Some(i) = kiosk.filter(|_| kiosk_ran) {
            self.stop_service(i).await;
        }
        if let Some(i) = web {
            // A web console that is not running (failed, and waiting for its
            // restart) takes the new token when the loop starts it.
            if self.services[i].child.is_some() {
                self.stop_service(i).await;
                if let Err(e) = self.start_service(i).await {
                    error!("embra-web did not come back with the new access token: {e}");
                    self.services[i].status = ServiceStatus::Failed(e.to_string());
                }
            }
        }
        if let Some(i) = kiosk.filter(|_| kiosk_ran)
            && let Err(e) = self.start_service(i).await
        {
            warn!("embra-kiosk did not come back on the new URL: {e}");
            self.services[i].status = ServiceStatus::Failed(e.to_string());
        }
        let leases = embra_boot::net_lease::read();
        let local = embra_boot::mdns::name_in_use(Path::new(embra_boot::mdns::STATUS_PATH));
        let mut consoles = embra_boot::console::BootConsole::open();
        for line in new_token_lines(&token, &leases, local.as_deref(), self.kiosk) {
            consoles.line(&line);
        }
    }

    /// Stops one service and leaves it stopped: its caller starts it again.
    async fn stop_service(&mut self, index: usize) {
        let name = self.services[index].def.name.clone();
        info!("Stopping {name}");
        if let Some(ref mut child) = self.services[index].child {
            stop_one(child, &name, STOP_GRACE).await;
        }
        self.services[index].status = ServiceStatus::Stopped;
        self.services[index].child = None;
        if name == "embra-kiosk" {
            release_display();
        }
    }

    pub fn service_count(&self) -> usize {
        self.services.len()
    }

    /// Every service's log and embrad's own, cut back where they have grown
    /// past their limit: they share one tmpfs with what the machine runs on,
    /// and a service writes a line for a caller it refuses.
    pub fn trim_logs(&self) {
        trim_logs_in(Path::new("/embra/ephemeral"), self.services.iter().map(|s| s.def.name.as_str()));
    }

    pub fn service_name(&self, index: usize) -> &str {
        &self.services[index].def.name
    }

    /// The arguments a registered service is started with, for a test.
    #[cfg(test)]
    pub(crate) fn service_args(&self, name: &str) -> Option<&[String]> {
        self.services.iter().find(|s| s.def.name == name).map(|s| s.def.args.as_slice())
    }

    pub fn service_status(&self, index: usize) -> &ServiceStatus {
        &self.services[index].status
    }
}

/// Whether a connection reached itself: its two ends are one address and
/// one port, which a dial to a port nothing listens on can come to.
pub(crate) fn reached_itself(local: Option<std::net::SocketAddr>, peer: Option<std::net::SocketAddr>) -> bool {
    local.is_some() && local == peer
}

/// Whether a connection to `address` is taken up by the program that
/// serves there: one is made, this side of it ended with nothing said, and
/// the wait is for the other side to end it. The web console's listener
/// takes a connection off its door and closes one whose caller said nothing
/// and is gone (its guard: `a_caller_that_says_nothing_and_ends_its_side_is_closed_at_once`,
/// embra-web). At a door nobody serves the connection waits, and so does
/// this: the caller sets the time. `false` when nothing listens there, or
/// the connection broke without the server's word.
async fn taken_up(address: std::net::SocketAddr) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok(mut stream) = tokio::net::TcpStream::connect(address).await else { return false };
    // A connection that reached itself is no service (see `Grpc` above):
    // closed without a TIME_WAIT, which would keep the port a minute.
    if reached_itself(stream.local_addr().ok(), stream.peer_addr().ok()) {
        let _ = stream.set_zero_linger();
        return false;
    }
    if stream.shutdown().await.is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    stream.read(&mut byte).await.is_ok()
}

/// How long a service has to exit on SIGTERM before it is killed.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(5);

/// The providers the brain reaches without an API key: the
/// OpenAI-compatible presets, whose stored names these are. Any other name,
/// and none, takes a key.
pub(crate) const KEYLESS_PROVIDERS: [&str; 3] = ["ollama", "lm_studio", "native"];

/// The GitHub token `/github-token` stores on STATE.
const GITHUB_TOKEN_PATH: &str = "/embra/state/github_token";

/// The bearers of the two server presets on STATE, and the variable the
/// brain reads each from.
const BEARERS: [(&str, &str); 2] = [("/embra/state/bearer_ollama", "EMBRA_OLLAMA_BEARER"), ("/embra/state/bearer_lm_studio", "EMBRA_LM_STUDIO_BEARER")];

/// What a start of the brain is handed of what the operator stored in
/// `state`: the provider as an argument, the keys in its environment
/// ([`brain_secrets`]). Read at each start, since a command changes what is
/// stored while the services run (`/provider`, `/github-token`): a brain
/// that starts again is not handed a key that was taken away or replaced
/// since the boot. The file wins over embrad's own variable.
fn brain_stored(state: &Path, env: impl Fn(&str) -> Option<String>) -> (Vec<String>, Vec<(String, String)>) {
    let read = |path: &str| std::fs::read_to_string(state.join(Path::new(path).file_name()?)).ok();
    let provider = read("/embra/state/api_provider").or_else(|| env("EMBRA_PROVIDER")).unwrap_or_default().trim().to_string();
    let args = if provider.is_empty() { Vec::new() } else { vec!["--api-provider".to_string(), provider.clone()] };
    (args, brain_secrets(&provider, read, env))
}

/// What the brain is handed through its environment and never through its
/// arguments, which any process of the machine reads in `/proc`; a
/// process's environment is its user's to read, and the brain's user is
/// root: the active provider's key, `EMBRA_API_KEY` (its per-provider file
/// on STATE, then the legacy `api_key` but for OpenAI, then embrad's own
/// variable, as `key_sources` names them; none for a provider without a
/// key), which the brain takes and removes before it starts anything; the
/// GitHub token, `GITHUB_TOKEN`, which its tools read; and the bearers of
/// both server presets, whichever provider is active, so that a switch to
/// one needs no restart. `read` reads a file, `env` a variable of embrad's.
pub(crate) fn brain_secrets(api_provider: &str, read: impl Fn(&str) -> Option<String>, env: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut secrets = Vec::new();
    if let Some((per_provider_path, env_key_name)) = key_sources(api_provider) {
        let legacy = || if LEGACY_KEY_NOT_READ.contains(&api_provider) { None } else { read("/embra/state/api_key") };
        let key = read(per_provider_path).or_else(legacy).or_else(|| env(env_key_name)).unwrap_or_default();
        if !key.trim().is_empty() {
            secrets.push(("EMBRA_API_KEY".to_string(), key.trim().to_string()));
        }
    }
    let token = read(GITHUB_TOKEN_PATH).unwrap_or_default();
    if !token.trim().is_empty() {
        secrets.push(("GITHUB_TOKEN".to_string(), token.trim().to_string()));
    }
    for (path, name) in BEARERS {
        let bearer = read(path).or_else(|| env(name)).unwrap_or_default();
        if !bearer.trim().is_empty() {
            secrets.push((name.to_string(), bearer.trim().to_string()));
        }
    }
    secrets
}

/// Narrows a credential file on STATE to its owner (0600) when it is a
/// file: a release from before wrote the GitHub token and the update source
/// with the default mode. A link there is left alone.
fn keep_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o077 != 0)
        && let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    {
        warn!("{} could not be made its owner's alone ({e})", path.display());
    }
}

/// The legacy `/embra/state/api_key` holds Anthropic's or Gemini's key, the
/// two it has always held. OpenAI's key is never written there (the brain's
/// `config::legacy_mirror_of`, so that a release from before OpenAI never
/// takes it for Anthropic's), and the file is not read for it.
const LEGACY_KEY_NOT_READ: [&str; 1] = ["openai"];

/// Where the key of the stored provider comes from: its file on STATE and
/// the environment variable that stands in for it. `None` for a provider
/// that has no key. A name that is no provider, and no name, read as
/// Anthropic, as they do in the brain.
pub(crate) fn key_sources(api_provider: &str) -> Option<(&'static str, &'static str)> {
    if KEYLESS_PROVIDERS.contains(&api_provider) {
        return None;
    }
    Some(match api_provider {
        "gemini" => ("/embra/state/api_key_gemini", "GEMINI_API_KEY"),
        "openai" => ("/embra/state/api_key_openai", "OPENAI_API_KEY"),
        _ => ("/embra/state/api_key_anthropic", "ANTHROPIC_API_KEY"),
    })
}

/// Stops one child: SIGTERM, `grace` to exit on it, SIGKILL after. A
/// service that handles SIGTERM closes its files first — WardSONDB its
/// database — instead of being cut off, which `Child::kill` alone did
/// (#29). The exit status, when one was collected.
pub(crate) async fn stop_one(child: &mut tokio::process::Child, name: &str, grace: Duration) -> Option<std::process::ExitStatus> {
    if let Some(pid) = child.id()
        && let Err(e) = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGTERM)
    {
        warn!("{name}: SIGTERM not sent: {e}");
    }
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(e)) => {
            warn!("{name}: wait failed: {e}");
            None
        }
        Err(_) => {
            warn!("{name} did not exit on SIGTERM within {grace:?}; killing it");
            let _ = child.kill().await;
            child.try_wait().ok().flatten()
        }
    }
}

/// The last `lines` of a service's log on both consoles, for the
/// diagnosis before a halt (#41): the service's stdout and stderr were
/// redirected to the file, so this is the one place its tail is seen.
fn dump_log_tail(name: &str, lines: usize) {
    let log_path = service_log_path(name);
    match std::fs::read_to_string(&log_path) {
        Ok(log_content) if !log_content.is_empty() => {
            crate::console::emit(&format!("[embrad] DIAG: {} log tail:", name));
            for line in tail_without_tokens(&log_content, lines) {
                crate::console::emit(&format!("  {}", line));
            }
        }
        Ok(_) => {
            crate::console::emit(&format!("[embrad] DIAG: {} log file is empty — service produced no output", name));
        }
        Err(log_err) => {
            crate::console::emit(&format!("[embrad] DIAG: {} could not read log file {}: {}", name, log_path, log_err));
        }
    }
}

/// The last `lines` of a log as they are copied elsewhere, with what
/// follows every `token=` taken out. The display console's log is root's
/// alone and no tool reads it, because the launcher logs the address it
/// loads, which carries the web console's access token; a tail of it copied
/// as it was put that token into embrad's own log, which the intelligence's
/// tools read, and onto both consoles.
fn tail_without_tokens(log: &str, lines: usize) -> Vec<String> {
    const MARK: &str = "token=";
    let masked = |line: &str| {
        let mut out = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(at) = rest.find(MARK) {
            out.push_str(&rest[..at + MARK.len()]);
            out.push_str("[not copied]");
            let after = &rest[at + MARK.len()..];
            rest = &after[after.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '%'))).unwrap_or(after.len())..];
        }
        out.push_str(rest);
        out
    };
    log.lines().rev().take(lines).collect::<Vec<_>>().into_iter().rev().map(masked).collect()
}

/// Whether an HTTP response begins with a 200 status line. The substring
/// `200` anywhere in a response (a `Content-Length: 200`, a body) is not a
/// health (#29).
pub(crate) fn is_http_200(response: &str) -> bool {
    let line = response.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    matches!(parts.next(), Some(version) if version.starts_with("HTTP/")) && parts.next() == Some("200")
}

/// The stdio PID 1 has at boot, duplicated so the log redirect that follows
/// leaves these handles on the kernel console: the serial console's
/// restarts use them (#29). `None` when a duplicate could not be made; the
/// console then inherits as before.
/// The display console's launcher: cog on its DRM platform.
const KIOSK_BIN: &str = "/usr/bin/cog";
/// The banner's lines for the console's URLs: the forwarded one, then one
/// for every address on a network with how the machine came by it, then the
/// one at its name under `.local` while mDNS answers to it; and a line that
/// says so when it holds no address at all.
fn banner_url_lines(urls: &[embra_boot::net_lease::ConsoleUrl<'_>], no_address: bool) -> Vec<String> {
    use embra_boot::net_lease::Source;
    let mut lines: Vec<String> = urls
        .iter()
        .map(|u| {
            let place = match u.lease {
                None if u.local => "this machine's name under .local, from a system that resolves such names (mDNS, experimental)".to_string(),
                None => "QEMU hostfwd; accept the embraOS-CA cert".to_string(),
                Some(l) if l.source == Source::Static => format!("the address set for {}, {}/{}", l.interface, l.ip, l.prefix),
                Some(l) => format!("the address DHCP leased to this machine, {}/{} on {}", l.ip, l.prefix, l.interface),
            };
            format!("    \x1b[1;36m{}\x1b[0m  \x1b[2m({place})\x1b[0m", u.url)
        })
        .collect();
    if no_address {
        lines.push("    \x1b[2m(no address on a network yet; DHCP is still being asked on every card)\x1b[0m".to_string());
    }
    lines
}

/// The banner's lines for the swarm page (embraOS-Epoch-Swarm,
/// experimental): a heading, then its URL at every address the console is
/// reached at, on the page's own port and path.
/// The storage engine the image was built with, fixed in this binary
/// (`crates/embrad/build.rs`): the knowledge graph's database's, and the
/// ledger's.
pub(crate) fn storage_engine() -> &'static str {
    option_env!("EMBRA_STORAGE_ENGINE").unwrap_or("rocksdb")
}

fn banner_swarm_lines(token: &str, leases: &[embra_boot::net_lease::Lease], local: Option<&str>) -> Vec<String> {
    let mut lines = vec!["    \x1b[2mThe swarm page (embraOS-Epoch-Swarm, experimental):\x1b[0m".to_string()];
    lines.extend(banner_url_lines(&embra_boot::web::swarm_urls(token, leases, local), false));
    lines
}

/// What both consoles are told after the operator's request for a new
/// access token: what happened, and the console's URLs as the banner prints
/// them, each with where it works, and the swarm page's after them.
fn new_token_lines(token: &str, leases: &[embra_boot::net_lease::Lease], local: Option<&str>, kiosk: bool) -> Vec<String> {
    let urls = embra_boot::net_lease::console_urls(token, leases, local);
    let mut lines = vec![
        "[embrad] The web console has a new access token (/web-token rotate): every browser is signed out. The console is at:".to_string(),
    ];
    lines.extend(banner_url_lines(&urls, leases.is_empty()));
    lines.extend(banner_swarm_lines(token, leases, local));
    if kiosk {
        lines.push("    \x1b[2mThe display console is on the new URL, and its menu shows it (the right mouse button).\x1b[0m".to_string());
    }
    lines
}

/// udev, for libinput's device enumeration under the display console.
const UDEVD_BIN: &str = "/sbin/udevd";
/// The display console's writable home, on the ephemeral tmpfs (the root
/// is read-only; WebKit and fontconfig write caches). The brain's tools do
/// not read it (`embra_boot::web_token`).
const KIOSK_HOME: &str = embra_boot::web_token::KIOSK_HOME;
/// XDG_RUNTIME_DIR for the display console (0700).
const XDG_RUNTIME_DIR: &str = "/run/user/0";

/// A display: any `card*` under /dev/dri.
fn display_present() -> bool {
    std::fs::read_dir("/dev/dri")
        .map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("card")))
        .unwrap_or(false)
}

/// Where the kernel lists the displays: a directory per connector
/// (`card0-Virtual-1`) with its `status` and its `modes`.
const DRM_SYSFS: &str = "/sys/class/drm";

/// The connector directories of the kernel's list (`card0-Virtual-1`; never
/// `card0` itself, a render node or `version`), in name order.
fn connector_dirs(drm: &Path) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(drm) else { return Vec::new() };
    let mut paths: Vec<_> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            name.starts_with("card") && name.contains('-')
        })
        .collect();
    paths.sort();
    paths
}

/// The width of the display's first mode, from sysfs: a connector's `modes`
/// file lists `<width>x<height>` lines (`/sys/class/drm/card0-Virtual-1/modes`).
/// 0 when no connector names one.
fn display_width_px(drm: &Path) -> u32 {
    for path in connector_dirs(drm) {
        if let Ok(modes) = std::fs::read_to_string(path.join("modes"))
            && let Some(first) = modes.lines().next()
            && let Some((w, _)) = first.split_once('x')
            && let Ok(width) = w.trim().parse::<u32>()
        {
            return width;
        }
    }
    0
}

/// The mode the display console asks for when `embra.kioskmode` names none:
/// wide enough for the console's status row on one line, where a virtual
/// display's own default (1280x800 under OVMF, 1024x768 elsewhere) wraps it.
const DEFAULT_KIOSK_MODE: (u32, u32) = (1920, 1080);

/// The mode names of every connected connector, from sysfs
/// (`/sys/class/drm/card0-Virtual-1/status` and `modes`): what the display
/// console's mode is chosen from.
fn connected_display_modes(drm: &Path) -> Vec<Vec<String>> {
    let mut displays = Vec::new();
    for path in connector_dirs(drm) {
        let connected = std::fs::read_to_string(path.join("status")).is_ok_and(|s| s.trim() == "connected");
        let modes: Vec<String> = std::fs::read_to_string(path.join("modes"))
            .map(|m| m.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
            .unwrap_or_default();
        if connected && !modes.is_empty() {
            displays.push(modes);
        }
    }
    displays
}

/// Asks the kernel to detect every display again: `detect` written to a
/// connector's `status` makes the kernel read that connector's modes afresh,
/// up to the largest the device takes (`status_store`, drm_sysfs.c). A
/// connector's `modes` is otherwise the list its last reader left, and the
/// kernel's own console reads it again after every display event (a monitor
/// plugged in, a VM window reporting its size) with its own framebuffer's
/// size as the limit, so every larger mode leaves the list
/// (`drm_fb_helper_hotplug_event`). Under a QEMU window that event arrives a
/// second after the kernel's console appears at 1280x800, and 1920x1080 is
/// gone from the list before it is read here. Best effort: a connector that
/// cannot be written keeps the list it has.
fn redetect_displays(drm: &Path) {
    for path in connector_dirs(drm) {
        // Never created: sysfs has the file, or the connector is gone.
        if let Ok(mut status) = std::fs::OpenOptions::new().write(true).truncate(true).open(path.join("status")) {
            let _ = std::io::Write::write_all(&mut status, b"detect");
        }
    }
}

/// Whether a `video=` option on the kernel line forces a connector on or off
/// (`video=HDMI-A-1:D`, `video=1024x768e`; the letters `e`, `D` and `d` after
/// the connector's name, drm_modes.c). `detect` written to a connector's
/// `status` clears that force, so a line with such an option keeps the
/// displays from being detected again. A firmware-framebuffer option whose
/// value carries one of the letters (`video=efifb:mode=3`) counts too: the
/// cost is the second look, never an operator's word undone.
fn video_option_forces_a_connector(tokens: &[String]) -> bool {
    tokens.iter().filter_map(|t| t.strip_prefix("video=")).any(|value| {
        let spec = value.rsplit_once(':').map_or(value, |(_, spec)| spec);
        spec.split(',').next().unwrap_or("").contains(['e', 'D', 'd'])
    })
}

/// The video mode cog is told to set (`COG_PLATFORM_DRM_VIDEO_MODE`), or
/// `None` for the display's own, which is cog's choice without the variable:
/// the connector's preferred mode. `embra.kioskmode=native` asks for none;
/// a size, or the default without the knob, is asked for only when every
/// connected display lists it, because cog takes the named mode or no mode at
/// all and a display console that names a missing mode does not start. The
/// firmware's framebuffer has one mode, the one GRUB asked the kernel for
/// (`video=efifb:`), and lists that alone.
fn kiosk_video_mode(wanted: Option<KioskMode>, displays: &[Vec<String>]) -> Option<(u32, u32)> {
    let (w, h) = match wanted {
        Some(KioskMode::Native) => return None,
        Some(KioskMode::Size(w, h)) => (w, h),
        None => DEFAULT_KIOSK_MODE,
    };
    let name = format!("{w}x{h}");
    (!displays.is_empty() && displays.iter().all(|modes| modes.contains(&name))).then_some((w, h))
}

/// The device scale for a display's width: 1 below 2560 pixels, 2 from there.
fn device_scale(width_px: u32) -> u8 {
    if width_px >= 2560 { 2 } else { 1 }
}

/// What the display console's launcher does when its renderer (WebKit's web
/// process) dies: it starts another and loads the page it was started with.
/// Not `restart`, which reloads the address the view had reached: the start
/// URL carries the token, the web console exchanges it for a cookie and
/// redirects to the clean address, and that cookie (`SameSite=Strict`) does
/// not travel with the reload a new renderer makes, so the reload is answered
/// with the refusal notice, black letters on the display console's own
/// background. The action is one of this tree's cog patches
/// (`buildroot/patches/cog/0007-…`), and the image build looks for it in the
/// launcher it built (`assert_display_console_launcher`).
const KIOSK_FAILURE_ACTION: &str = "restart-home";

/// The display console's arguments: cog's DRM platform, the console's
/// background until the first paint, TLS errors ignored on the loopback
/// (the certificate is this machine's own, 127.0.0.1 among its names), a
/// renderer that died started again on the console's page rather than an
/// error page nobody can dismiss, the device scale.
///
/// With no certificate verified, what answers on the loopback port is
/// whoever listens there, and the URL carries the access token
/// ([`kiosk_url`]). That is the web console and no other program at every
/// moment, the ones between two web consoles too: embrad itself holds the
/// port's socket and hands it to the web console alone (`doors`).
fn kiosk_args(scale: u8, profile: Profile) -> Vec<String> {
    let mut args = vec![
        "--platform=drm".to_string(),
        "--bg-color=#0c0907".to_string(),
        "--ignore-tls-errors".to_string(),
        format!("--webprocess-failure={KIOSK_FAILURE_ACTION}"),
        format!("--device-scale={scale}"),
    ];
    if let Profile::Gpu(_) = profile {
        args.push(KIOSK_GPU_ARG.to_string());
    }
    args
}

/// The GPU profile's renderer: cog's GLES renderer, which draws the page's
/// buffers on the card's own GL and scans out its own GBM surface, whose
/// layout the display accepts (cog's default, the modeset renderer, scans
/// out the web process's buffer as it comes).
const KIOSK_GPU_ARG: &str = "--platform-params=renderer=gles";

/// The software profile's environment: Mesa's software path on the card,
/// kms_swrast through GBM (never `LIBGL_ALWAYS_SOFTWARE`, which would send
/// the web process down a path the nested display does not serve).
const KIOSK_SOFTWARE_ENV: [(&str, &str); 2] = [("MESA_LOADER_DRIVER_OVERRIDE", "kms_swrast"), ("GBM_ALWAYS_SOFTWARE", "1")];

/// libglvnd's vendor files, one of which a profile names
/// (`__EGL_VENDOR_LIBRARY_FILENAMES`): Mesa's, and NVIDIA's of
/// `package/embra-nvidia`. The image is held to both (`assert_mesa_runtime`,
/// `assert_gpu_modules`).
const MESA_EGL_VENDOR: &str = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
const NVIDIA_EGL_VENDOR: &str = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json";

/// The EGL vendor and the GBM backend a profile draws with, named to the
/// console and through it to its web process: Mesa's (libgbm's own backend,
/// `dri`) on AMD's and Intel's GPUs, on a virtual machine's own card and on
/// every software path, NVIDIA's on NVIDIA's. Named, not found: glvnd would try NVIDIA's vendor first on any
/// card, and libgbm takes the backend named after the card's kernel driver,
/// so a console in software on nvidia-drm's card would get NVIDIA's.
fn kiosk_gl_env(profile: Profile) -> Vec<(&'static str, &'static str)> {
    let mut env = match profile {
        Profile::Gpu(Gl::Nvidia) => vec![("__EGL_VENDOR_LIBRARY_FILENAMES", NVIDIA_EGL_VENDOR), ("GBM_BACKEND", "nvidia-drm")],
        Profile::Gpu(Gl::Mesa(_)) | Profile::Software(_) => vec![("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL_VENDOR), ("GBM_BACKEND", "dri")],
    };
    if let Profile::Software(_) = profile {
        env.extend(KIOSK_SOFTWARE_ENV);
    }
    env
}

/// A display console's definition moved to the software profile: the
/// software path's environment, Mesa's vendor and backend in place of the
/// GPU's, and no GLES renderer.
fn kiosk_to_software(def: &mut ServiceDef) {
    def.args.retain(|a| a != KIOSK_GPU_ARG);
    for (key, value) in kiosk_gl_env(Profile::Software(Software::FellBack)) {
        set_env(&mut def.env, key, value.to_string());
    }
}

/// The banner's line on how the display console is drawn: the card and the
/// profile, and the knob that asks for the other.
fn banner_kiosk_line(card: Option<&crate::display::Card>, profile: Option<Profile>) -> String {
    let card = card.map_or_else(|| "a display".to_string(), |c| c.label());
    match profile {
        Some(p @ Profile::Gpu(_)) => format!("Display console: {card}, {} (embra.kioskgpu=off draws it in software).", p.words()),
        Some(p) => format!("Display console: {card}, {}.", p.words()),
        None => format!("Display console: {card}."),
    }
}

/// The variable cog reads its page's URL from.
const KIOSK_URL_ENV: &str = "COG_URL";
/// The variable embra-web reads its token from (`embra-web`'s `access.rs`).
const WEB_TOKEN_ENV: &str = "EMBRA_WEB_TOKEN";

/// The display console's page: the web console on loopback, with the access
/// token and the flag that tells the page it is on the display. The shared
/// contract builds it, as it builds the URL the display goes to the swarm
/// page by (`embra-web`'s `/api/console-url`).
fn kiosk_url(token: &str) -> String {
    embra_boot::web::display_url(embra_boot::web::Page::Console, token)
}

/// A service's variable, replaced or added.
fn set_env(env: &mut Vec<(String, String)>, key: &str, value: String) {
    match env.iter_mut().find(|(k, _)| k == key) {
        Some(pair) => pair.1 = value,
        None => env.push((key.to_string(), value)),
    }
}

/// Where the device nodes are, for the display console's card
/// (`display.rs`). A test build's default is a place with none, so no test
/// reads the host's cards; a test of the choice passes a directory of its
/// own.
#[cfg(not(test))]
fn dev_dri_dir() -> PathBuf {
    PathBuf::from("/dev/dri")
}

#[cfg(test)]
fn dev_dri_dir() -> PathBuf {
    PathBuf::from("/dev/null/embrad-test-dev-dri")
}

/// Where the display console's record goes. A test build's default is a
/// place nothing can be written to, as its token's is: a test of the record
/// names a place of its own.
#[cfg(not(test))]
fn display_record_path() -> PathBuf {
    PathBuf::from(embra_boot::status::DISPLAY_CONSOLE_PATH)
}

#[cfg(test)]
fn display_record_path() -> PathBuf {
    PathBuf::from("/dev/null/embrad-test-display-console")
}

/// Where the web console's token is kept. A test build's default is a
/// place nothing can be stored in, so no test touches STATE or leaves a
/// directory behind: its supervisor runs on a token that is not kept, and a
/// test of the keeping passes a directory of its own.
#[cfg(not(test))]
fn web_token_dir() -> PathBuf {
    PathBuf::from(embra_boot::web_token::DIR)
}

#[cfg(test)]
fn web_token_dir() -> PathBuf {
    PathBuf::from("/dev/null/embrad-test-web-token")
}

/// STATE. A test build's default is a place nothing is in, so that no test
/// reads a machine's own.
#[cfg(not(test))]
fn state_dir() -> PathBuf {
    PathBuf::from("/embra/state")
}

#[cfg(test)]
fn state_dir() -> PathBuf {
    PathBuf::from("/dev/null/embrad-test-state")
}

/// Where the services' tokens are written: `/run/embra/trust`. A test
/// build's default is a place nothing can be written in, as the web
/// console's token's is.
#[cfg(not(test))]
fn trust_dir() -> PathBuf {
    PathBuf::from(embra_common::tls::TOKENS_DIR)
}

#[cfg(test)]
fn trust_dir() -> PathBuf {
    PathBuf::from("/dev/null/embrad-test-trust")
}

/// How long the trust service's verdict on the soul may take: it reads the
/// soul from the database, whose client waits thirty seconds at most.
const SOUL_VERDICT_WITHIN: Duration = Duration::from_secs(60);

/// How long one request of the database's health check may take.
const DATABASE_ANSWERS_WITHIN: Duration = Duration::from_secs(5);

/// Where the database's files are made: the keys' directory. A test
/// build's default is a place nothing can be written in.
#[cfg(not(test))]
fn database_files() -> crate::credentials::DatabaseFiles {
    crate::credentials::DatabaseFiles::os()
}

#[cfg(test)]
fn database_files() -> crate::credentials::DatabaseFiles {
    crate::credentials::DatabaseFiles::under(Path::new("/dev/null/embrad-test-keys"))
}

/// The banner's line under the console's URLs: what the token in them is,
/// The banner's line on disk encryption (`embra_boot::luks::encryption_word`):
/// one for encrypted volumes, and one for a mix (which an encryption boot
/// finishes); none for a machine that is not encrypted, whose banner reads
/// as it always did.
fn banner_encryption_line(word: &str) -> Option<&'static str> {
    match word {
        "encrypted" => Some("STATE and DATA are encrypted (LUKS2): every start asks for the disk passphrase; the boot menu's Disk encryption changes it."),
        "partly encrypted" => Some("Only one of STATE and DATA is encrypted: the boot menu's \"Encrypt STATE and DATA\" finishes the other."),
        _ => None,
    }
}

/// and where the URL is shown. A token that could not be stored is named as
/// this boot's: the next boot's URL differs.
fn banner_token_note(stored: bool, kiosk: bool) -> String {
    let token = if stored {
        "The access token is in the URL and stays the same across boots (/web-token rotate makes a new one)"
    } else {
        "This boot's access token is in the URL (it could not be stored on STATE, so the next boot makes another)"
    };
    // Printed here and nowhere else, except where the display console runs:
    // its menu shows the URL again (embra-web's `/api/console-url`, answered
    // to the machine's own browser alone), the display console covering
    // this copy.
    let shown = if kiosk {
        "it is shown here and in the display console's menu (the right mouse button)"
    } else {
        "it is shown here only"
    };
    format!("{token}; the URL is the credential, with the console passphrase where one is set (/login), and {shown}.")
}

/// The display console's environment: the console URL with the access
/// token in `COG_URL` (never an argument: `ps` shows those; `?kiosk=1` tells
/// the page it is on the display), the profile's EGL vendor and GBM backend
/// with Mesa's software path on the card under the software profile
/// (`kiosk_gl_env`), the writable homes on the ephemeral tmpfs, the
/// keyboard layout, the video mode when the display console asks for one
/// (`kiosk_video_mode`), and WebKit's CPU painting when the kernel line asks
/// for it (`KIOSK_CPU_PAINT_ENV`).
fn kiosk_env(token: &str, layout: Option<&str>, mode: Option<(u32, u32)>, paint: KioskPaint, profile: Profile) -> Vec<(String, String)> {
    let mut env = vec![(KIOSK_URL_ENV.to_string(), kiosk_url(token))];
    env.extend(kiosk_gl_env(profile).into_iter().map(|(k, v)| (k.to_string(), v.to_string())));
    env.extend([
        ("XDG_RUNTIME_DIR".to_string(), XDG_RUNTIME_DIR.to_string()),
        ("HOME".to_string(), KIOSK_HOME.to_string()),
        ("XDG_CACHE_HOME".to_string(), format!("{KIOSK_HOME}/cache")),
        ("XDG_DATA_HOME".to_string(), format!("{KIOSK_HOME}/data")),
        ("XDG_CONFIG_HOME".to_string(), format!("{KIOSK_HOME}/config")),
        ("XKB_DEFAULT_LAYOUT".to_string(), layout.unwrap_or("us").to_string()),
    ]);
    if let Some((w, h)) = mode {
        env.push(("COG_PLATFORM_DRM_VIDEO_MODE".to_string(), format!("{w}x{h}")));
    }
    if paint == KioskPaint::Cpu {
        env.push((KIOSK_CPU_PAINT_ENV.to_string(), "1".to_string()));
    }
    env
}

/// WebKit's switch for Skia's CPU painting (`WebProcessGLib.cpp`: any value
/// but `0` turns accelerated buffers off in the web process, and with them
/// the GPU painting threads). WebKit's default, which the display console
/// keeps, paints a page's layers with CPU threads and with GPU threads beside
/// them; the GL under the GPU ones is the display console's own
/// ([`kiosk_gl_env`]): the card's where the image has one for its driver,
/// Mesa's software GL on every other card. A 2D canvas
/// stays on Skia's GPU backend with the switch or without it (WebKit
/// accelerates a canvas whatever it says, `ImageBufferSkiaAcceleratedBackend.cpp`),
/// and the terminal and the activity strip are canvases. A display console's
/// renderer was lost in that backend's resource cache on a machine (a bounds
/// check in `GrResourceCache::refAndMakeResourceMRU`, on the main thread).
/// `embra.kioskpaint=cpu` sets the switch for one boot.
const KIOSK_CPU_PAINT_ENV: &str = "WEBKIT_SKIA_ENABLE_CPU_RENDERING";

/// The display console launcher's log (`service_log_path` names every
/// service's log so). The brain's tools do not read it: the launcher writes
/// the console's address there, with the access token
/// (`embra_boot::web_token`).
const KIOSK_LOG: &str = embra_boot::web_token::KIOSK_LOG;

/// A service's log on the ephemeral tmpfs: its stdout and stderr.
fn service_log_path(name: &str) -> String {
    format!("/embra/ephemeral/{name}.log")
}

/// The logs of `services` in `dir`, and embrad's own, cut back to their end
/// where they passed their limit (`native_model::trim_log`).
fn trim_logs_in<'a>(dir: &Path, services: impl Iterator<Item = &'a str>) {
    for name in services.chain(["embrad"]) {
        crate::native_model::trim_log(&dir.join(format!("{name}.log")));
    }
}

/// How much of a log's head is read for a line a program writes as it
/// starts.
const LOG_HEAD_BYTES: u64 = 256 * 1024;

/// The head of a log, as text; none for a file that cannot be read.
fn log_head(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path).ok()?.take(LOG_HEAD_BYTES).read_to_end(&mut head).ok()?;
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// A service's log for the run that starts now, with the log of the run
/// before it kept beside it as `<name>.log.prev`: a service that is started
/// again (a crash, the display console's launcher after its budget) would
/// otherwise begin by erasing the one account of why. One run back and no
/// further; the ephemeral tmpfs is small. A log that cannot be kept is no
/// reason not to start: the rename is best effort, the create decides.
pub(crate) fn service_log(path: &Path) -> std::io::Result<std::fs::File> {
    let mut kept = path.as_os_str().to_owned();
    kept.push(".prev");
    match std::fs::rename(path, &kept) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("{}: the log of the run before could not be kept ({e})", path.display()),
    }
    new_log(path)
}

/// A log made new at `path`, root's alone from the moment it is made: a
/// service's log can carry what other users must not read (the display
/// console's carries the web console's token). What is at the place is
/// removed and never opened: neither a log that could not be kept, nor a
/// name another program left there, a link among them, which a create
/// that opens what it finds wrote the log through. The logs are on the
/// ephemeral tmpfs, made by this boot's embrad alone. It is written at its
/// end, whoever else writes to it or cuts it back.
pub(crate) fn new_log(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let make = || std::fs::OpenOptions::new().append(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path);
    match make() {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            make()
        }
        made => made,
    }
}

/// The options a log that is there is opened again with, by its path: a
/// link at its place is not followed.
pub(crate) fn log_again() -> std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.custom_flags(libc::O_NOFOLLOW);
    options
}

/// The display console's directories, before each spawn (a restart finds
/// them too): XDG_RUNTIME_DIR 0700, the homes under the ephemeral tmpfs.
/// Best effort; the launcher's own log says what it misses.
fn prepare_kiosk_dirs() {
    prepare_kiosk_dirs_in(Path::new(XDG_RUNTIME_DIR), Path::new(KIOSK_HOME));
}

/// [`prepare_kiosk_dirs`] at the paths given.
fn prepare_kiosk_dirs_in(runtime: &Path, home: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::create_dir_all(runtime) {
        warn!("{}: {e}", runtime.display());
    }
    let _ = std::fs::set_permissions(runtime, std::fs::Permissions::from_mode(0o700));
    for sub in ["cache", "data", "config"] {
        if let Err(e) = std::fs::create_dir_all(home.join(sub)) {
            warn!("{}: {e}", home.join(sub).display());
        }
    }
    // Its profile holds what the page stored, the token among it: root's alone.
    let _ = std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700));
}

/// udev, once it runs, is told about the input devices devtmpfs created
/// before it (`udevadm trigger`, the input subsystem alone: no network
/// rule may rename a card), and waited for; libinput enumerates what udev has
/// tagged. Best effort, ten seconds at most each.
async fn seed_udev() {
    let Some(udevadm) = ["/sbin/udevadm", "/bin/udevadm", "/usr/bin/udevadm"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
    else {
        warn!("udevadm not found; the display console sees the input devices udev tags on its own");
        return;
    };
    for args in [
        &["trigger", "--action=add", "--subsystem-match=input"][..],
        &["settle", "--timeout=5"][..],
    ] {
        let run = Command::new(udevadm)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match tokio::time::timeout(Duration::from_secs(10), run).await {
            Ok(Ok(status)) if status.success() => {}
            Ok(Ok(status)) => warn!("udevadm {} exited with {status}", args[0]),
            Ok(Err(e)) => warn!("udevadm {} could not be run: {e}", args[0]),
            Err(_) => warn!("udevadm {} took longer than 10 s", args[0]),
        }
    }
    info!("udev seeded with the input devices");
}

/// Returns once this process's child `pid` has ended.
async fn until_it_ended(pid: u32) {
    while !has_ended(pid) {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Whether this process's child `pid` has ended. It is not collected: that
/// is its owner's ([`Child::try_wait`]).
fn has_ended(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: waitid(2) writes the one siginfo it is given; WNOHANG
        // has it return at once and WNOWAIT leaves the child as it is.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) == 0 && info.si_pid() != 0
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// How long a service has to pass its check: the time its definition gives
/// it at the boot, three times that at a restart. The machine is at work by
/// then, and a service that is ended for being slow costs a try of its
/// budget.
fn check_within(boots: Duration, restarts: u32) -> Duration {
    if restarts == 0 { boots } else { boots * 3 }
}

/// The stdio of the boot, for the serial console's restarts. The copies are
/// closed at an exec, as the standard library makes them: `dup` alone made
/// two that every program started afterwards held, and each was the
/// machine's console, to read and to write.
fn keep_boot_stdio() -> Option<(std::fs::File, std::fs::File)> {
    use std::os::unix::io::AsFd;
    let stdin = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    let stdout = std::io::stdout().as_fd().try_clone_to_owned().ok()?;
    Some((stdin.into(), stdout.into()))
}

/// The time zone the stored text names, `None` for an empty one. A zone's
/// name in the tz database is letters, digits, `/`, `_`, `+` and `-`, and
/// begins with a letter; the C library reads a `TZ` that begins otherwise as
/// a file's path or as a rule of its own, and one with a NUL in it can stand
/// in no environment (`set_var` panics). What is none comes back escaped and
/// cut, for a log line.
fn zone_in(stored: &[u8]) -> Result<Option<String>, String> {
    let name = stored.trim_ascii();
    let is_zone = name.len() <= 64
        && name.first().is_some_and(u8::is_ascii_alphabetic)
        && name.iter().all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(b));
    match std::str::from_utf8(name) {
        _ if name.is_empty() => Ok(None),
        Ok(name) if is_zone => Ok(Some(name.to_string())),
        _ => Err(name[..name.len().min(64)].escape_ascii().to_string()),
    }
}

/// The environment every service inherits, set before the tokio runtime is
/// built: `TZ` from STATE (the config wizard writes it) and the operator CA
/// trust (`ca_bundle`). One thread runs at this point, which is what makes
/// the `set_var` calls sound (#29); nothing after the runtime exists touches
/// the environment.
pub fn prepare_environment() {
    match zone_in(&std::fs::read("/embra/state/timezone").unwrap_or_default()) {
        Ok(Some(tz)) => {
            // SAFETY: one thread runs — `main` calls this before it builds
            // the runtime — so no other thread reads the environment
            // meanwhile.
            unsafe { std::env::set_var("TZ", &tz) };
            info!("System timezone set: TZ={}", tz);
        }
        Ok(None) => {}
        Err(text) => warn!("/embra/state/timezone names no time zone ({text}); the services' logs are in UTC this boot"),
    }
    // Merge operator CA certs (STATE drop-in) with the stock bundle and
    // export GIT_SSL_CAINFO/SSL_CERT_FILE for all child processes.
    crate::ca_bundle::setup_operator_ca_trust();
}

/// Where a service that refuses to start leaves its one-line reason
/// (`/embra/ephemeral/<name>.refusal`): the brain on a knowledge graph
/// written by a newer release than itself. Folded into the halt reason, so
/// the operator reads why on STATE and on the console.
pub(crate) fn refusal_path(name: &str) -> String {
    format!("/embra/ephemeral/{name}.refusal")
}

pub(crate) fn refusal_of(name: &str) -> Option<String> {
    std::fs::read_to_string(refusal_path(name)).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// The failure message with the service's own reason appended, when it left one.
pub(crate) fn fold_refusal(message: String, name: &str, refusal: Option<&str>) -> String {
    match refusal {
        Some(r) => format!("{message}; {name} refused to start: {r}"),
        None => message,
    }
}

/// Drop every inherited variable but the ones PID 1 keeps
/// (`embra_boot::cmdline::KEPT_AT_BOOT`; embra-init has already started
/// embrad with those alone); the names (never the values) of what was
/// dropped go to the log. The environment is cleared and the kept
/// variables set again, never removed by name: `remove_var` panics on a
/// name the C library refuses, and a boot line's ` =a=b` reaches init as
/// the name `=a`. PID 1 only, before the runtime: one thread runs, which is
/// what makes `clearenv` and `set_var` sound.
pub fn scrub_boot_environment() {
    let (kept, dropped) = embra_boot::cmdline::kept_environment(std::env::vars_os());
    if dropped.is_empty() {
        return;
    }
    // SAFETY: one thread runs — `main` calls this before it builds the
    // runtime — so no other thread reads the environment meanwhile.
    unsafe {
        libc::clearenv();
        for (name, value) in &kept {
            std::env::set_var(name, value);
        }
    }
    let names: Vec<String> = dropped.iter().map(|n| n.to_string_lossy().into_owned()).collect();
    info!("boot environment scrubbed: {} variable(s) dropped ({})", names.len(), names.join(", "));
}

/// Where a halt leaves its reason, on STATE: a soul verification failure, a
/// fatal boot error, a panic in PID 1. The intelligence reads it with
/// `file_read`; the operator by loop-mounting STATE.
pub(crate) const HALT_REASON_PATH: &str = "/embra/state/halt_reason";

/// The display console's pid while it runs (0 otherwise): a halt kills it
/// and gives the display's VT back before the reason is written there.
static KIOSK_PID: AtomicU32 = AtomicU32::new(0);

/// The display console stopped: the VT's text console and keyboard are back
/// (`embra_boot::vt`), so the display shows text again. Idempotent; a
/// failure is logged (a machine without a VT).
pub(crate) fn release_display() {
    KIOSK_PID.store(0, Ordering::Relaxed);
    if let Err(e) = embra_boot::vt::release() {
        info!("the display's VT was not given back: {e}");
    }
}

/// Before a halt reason goes to the display: the kiosk, if any, is killed
/// (SIGKILL, up to half a second for it to go) and the VT released, so the
/// text is drawn rather than hidden behind the kiosk's last frame.
#[cfg(target_os = "linux")]
fn clear_the_display_for_the_reason() {
    let pid = KIOSK_PID.swap(0, Ordering::Relaxed);
    if pid > 1 {
        // SAFETY: a signal to the pid this process recorded when it spawned
        // the kiosk; a stale pid is a kill(2) failure, nothing more.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let mut status = 0;
            // SAFETY: a non-blocking wait on the child this process owns.
            let r = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            if r != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = embra_boot::vt::release();
}

/// Halt the machine with `reason` written to STATE. Every fatal path of
/// PID 1 ends here (`main.rs`: the panic hook, a fatal `run()` error, the
/// soul gate); PID 1 never exits.
#[cfg(target_os = "linux")]
pub(crate) fn halt_system(reason: &str) -> ! {
    error!("SYSTEM HALT: {}", reason);
    if std::process::id() != 1 {
        // Development: embrad is not PID 1, so the machine is not the OS
        // and is not ours to halt (#16). The reason goes where the
        // non-Linux arm puts it, and the process exits.
        error!("not PID 1 — exiting instead of halting the host");
        let _ = std::fs::write("/tmp/embra-halt-reason", reason);
        std::process::exit(1);
    }
    // Write reason to STATE partition for post-mortem
    let _ = std::fs::write(HALT_REASON_PATH, reason);
    // Sync filesystems
    unsafe { libc::sync(); }
    clear_the_display_for_the_reason();
    // After the log redirect the line above went to the log file: the
    // reason goes to both consoles by hand (during the boot phase the
    // tracing line reached them already).
    if !crate::console::in_boot_phase() {
        embra_boot::console::BootConsole::open().line(&format!("[embrad] SYSTEM HALT: {reason}"));
    }
    // Let the consoles drain the line before the halt.
    std::thread::sleep(Duration::from_secs(2));
    // Halt
    unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_HALT); }
    // If reboot() fails, loop forever
    loop { std::thread::sleep(Duration::from_secs(3600)); }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn halt_system(reason: &str) -> ! {
    error!("SYSTEM HALT (dev mode, would halt on Linux): {}", reason);
    let _ = std::fs::write("/tmp/embra-halt-reason", reason);
    std::process::exit(1);
}

/// How the machine is stopped once the services are: what a signal asks of
/// PID 1 (`reconcile::run`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Through the firmware and the boot menu again: the operator's
    /// `/reboot now`, and the end of every boot-menu job.
    Restart,
    /// Powered off: the operator's `/reboot halt`. A machine that cannot
    /// power itself off halts (the kernel's own fallback), and is switched
    /// off by hand.
    PowerOff,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Stop::Restart => "a restart",
            Stop::PowerOff => "a power-off",
        })
    }
}

/// What the operator at a console reads before the power goes: the display
/// has its text back by now (the display console is stopped), and a machine
/// that cannot power itself off keeps the line on its screen.
const POWER_OFF_LINE: &str =
    "[embrad] embraOS has stopped. The machine powers off now; if it stays on, it is safe to switch it off.";

/// The end of PID 1: the disk's filesystems are closed (`settle_the_disks`)
/// and the machine restarts or is powered off. The services are stopped by
/// now (`Supervisor::stop_all`), or never ran (a boot-menu job).
#[cfg(target_os = "linux")]
pub(crate) fn stop_machine(stop: Stop) -> ! {
    info!("Stopping the machine: {stop}");
    if std::process::id() != 1 {
        // Development: embrad is not PID 1, so the machine is not the OS
        // and is not ours to stop, and its processes are not ours to end.
        info!("not PID 1 — exiting instead of stopping the host");
        std::process::exit(0);
    }
    settle_the_disks();
    let command = match stop {
        Stop::Restart => libc::LINUX_REBOOT_CMD_RESTART,
        Stop::PowerOff => {
            embra_boot::console::BootConsole::open().line(POWER_OFF_LINE);
            // Let the consoles drain the line before the power goes.
            std::thread::sleep(Duration::from_millis(500));
            libc::LINUX_REBOOT_CMD_POWER_OFF
        }
    };
    // SAFETY: reboot(2) with a command and no argument; it does not return
    // when it succeeds.
    unsafe { libc::reboot(command); }
    loop { std::thread::sleep(Duration::from_secs(3600)); }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn stop_machine(stop: Stop) -> ! {
    info!("{stop} requested (dev mode, would stop the machine on Linux)");
    std::process::exit(0);
}

/// A restart, for the boot-menu jobs, which end in one whatever happened,
/// and for a scheduled restore that changed something.
pub(crate) fn reboot_system() -> ! {
    stop_machine(Stop::Restart)
}

/// The mounts on the machine's disk, innermost first: the workspace is a
/// bind mount of a directory on DATA (`mount.rs`).
#[cfg(target_os = "linux")]
const DISK_MOUNTS: [&str; 3] = ["/embra/workspace", "/embra/data", "/embra/state"];

/// How long every other process has to exit on SIGTERM before SIGKILL, and
/// how long the kernel has to take the killed ones down.
#[cfg(target_os = "linux")]
const LAST_PROCESSES_GRACE: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const LAST_PROCESSES_KILLED: Duration = Duration::from_secs(1);

/// Before the machine restarts or powers off, the filesystems on its disk
/// are closed. Every process but this one is ended first (SIGTERM, a grace,
/// SIGKILL): an orphan a tool left behind, a build of the Guardian's, would
/// hold the workspace open. Then the workspace, DATA and STATE are unmounted,
/// or remounted read-only when something still holds one. An ext4 that is
/// neither keeps its journal open and is replayed at the next mount, as
/// after a power cut: `sync` alone left both that way at every restart.
/// Every step is bounded and none is fatal: what cannot be closed has been
/// synced, as before.
#[cfg(target_os = "linux")]
fn settle_the_disks() {
    end_every_other_process();
    // SAFETY: sync(2) takes no arguments and cannot fail.
    unsafe { libc::sync(); }
    for path in DISK_MOUNTS {
        match close_filesystem(Path::new(path)) {
            Closed::Unmounted => info!("{path}: unmounted"),
            Closed::ReadOnly => info!("{path}: busy, remounted read-only"),
            Closed::NotMounted => {}
            Closed::Left(e) => warn!("{path}: neither unmounted nor remounted read-only ({e}); its journal is replayed at the next boot"),
        }
    }
    for (mapping, closed) in close_the_mappings(&|m| Path::new("/dev/mapper").join(m).exists(), &mut close_mapping) {
        match closed {
            Ok(()) => info!("{mapping}: closed"),
            Err(e) => warn!("{mapping}: left open ({e}); nothing on it is lost"),
        }
    }
    // SAFETY: as above.
    unsafe { libc::sync(); }
}

#[cfg(any(target_os = "linux", test))]
/// The crypt mappings STATE and DATA are open as (`embra_boot::luks`),
/// closed after their filesystems, DATA's first, each one that is there:
/// what was closed or why it was left. A mapping still in use (its
/// filesystem only remounted read-only) is left, and so is one whose close
/// does not end in `MAPPING_CLOSE`: the machine stops either way.
fn close_the_mappings(present: &dyn Fn(&str) -> bool, close: &mut dyn FnMut(&str) -> Result<(), String>) -> Vec<(&'static str, Result<(), String>)> {
    [embra_boot::luks::DATA_MAPPING, embra_boot::luks::STATE_MAPPING]
        .into_iter()
        .filter(|m| present(m))
        .map(|m| (m, close(m)))
        .collect()
}

/// How long `cryptsetup close` has before its mapping is left.
#[cfg(target_os = "linux")]
const MAPPING_CLOSE: Duration = Duration::from_secs(10);

/// `cryptsetup close <mapping>`, run from the root, within `MAPPING_CLOSE`.
#[cfg(target_os = "linux")]
fn close_mapping(mapping: &str) -> Result<(), String> {
    use embra_boot::luks;
    let mut child = luks::command(Path::new("/"), Path::new("/run"), &["close", mapping])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("{} could not be started: {e}", luks::CRYPTSETUP))?;
    let deadline = Instant::now() + MAPPING_CLOSE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match luks::outcome(status.code()) {
                    luks::Outcome::Ok => Ok(()),
                    luks::Outcome::Busy => Err("in use".into()),
                    other => Err(format!("cryptsetup close: {other:?}")),
                };
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cryptsetup close did not end within {} s", MAPPING_CLOSE.as_secs()));
            }
            Err(e) => return Err(format!("cryptsetup close could not be waited for: {e}")),
        }
    }
}

/// SIGTERM to every process but PID 1, `LAST_PROCESSES_GRACE` for them to
/// go, SIGKILL to what is left. `kill(-1, …)` from PID 1 reaches every
/// process except PID 1 itself; every one of them is a child of PID 1 by
/// now or becomes one when its parent goes, so "no child left" is "no
/// process left". PID 1 only: anywhere else `-1` is every process the caller
/// may signal.
#[cfg(target_os = "linux")]
fn end_every_other_process() {
    if std::process::id() != 1 {
        return;
    }
    // SAFETY: kill(2) with a pid and a signal; no pointer.
    unsafe { libc::kill(-1, libc::SIGTERM); }
    if !no_child_left_within(LAST_PROCESSES_GRACE) {
        // SAFETY: as above.
        unsafe { libc::kill(-1, libc::SIGKILL); }
        no_child_left_within(LAST_PROCESSES_KILLED);
    }
}

/// Collects exited children until none is left (`true`) or the time is up.
#[cfg(target_os = "linux")]
fn no_child_left_within(limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        let mut status = 0;
        // SAFETY: a non-blocking wait for any child; `status` is a valid
        // pointer for the call.
        let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if r > 0 {
            continue;
        }
        if r < 0 {
            // ECHILD: nothing is left to wait for.
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What became of one mount at the end of a boot.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum Closed {
    Unmounted,
    /// Still held by something: read-only, which closes an ext4's journal
    /// as an unmount does.
    ReadOnly,
    NotMounted,
    /// Neither: the filesystem stays as `sync` left it.
    Left(nix::errno::Errno),
}

/// What an unmount's result asks for next.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum AfterUnmount {
    Done,
    /// Not a mount point, or no such directory: a boot-menu job that never
    /// had it, a development tree.
    Nothing,
    /// Busy: the read-only remount is tried, and the unmount again after a
    /// moment when that is refused too.
    ReadOnly,
    GiveUp(nix::errno::Errno),
}

#[cfg(target_os = "linux")]
fn after_unmount(result: Result<(), nix::errno::Errno>) -> AfterUnmount {
    use nix::errno::Errno;
    match result {
        Ok(()) => AfterUnmount::Done,
        Err(Errno::EINVAL | Errno::ENOENT) => AfterUnmount::Nothing,
        Err(Errno::EBUSY) => AfterUnmount::ReadOnly,
        Err(e) => AfterUnmount::GiveUp(e),
    }
}

/// Unmounts one filesystem, or remounts it read-only while something holds
/// it; a holder that is on its way out (a process just killed) gets
/// `CLOSE_TRIES` looks, a tenth of a second apart.
#[cfg(target_os = "linux")]
fn close_filesystem(path: &Path) -> Closed {
    use nix::mount::{mount, umount2, MntFlags, MsFlags};
    const CLOSE_TRIES: u32 = 10;
    let mut last = nix::errno::Errno::EBUSY;
    for attempt in 0..CLOSE_TRIES {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        match after_unmount(umount2(path, MntFlags::empty())) {
            AfterUnmount::Done => return Closed::Unmounted,
            AfterUnmount::Nothing => return Closed::NotMounted,
            AfterUnmount::GiveUp(e) => return Closed::Left(e),
            AfterUnmount::ReadOnly => {
                match mount(None::<&str>, path, None::<&str>, MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY, None::<&str>) {
                    Ok(()) => return Closed::ReadOnly,
                    Err(e) => last = e,
                }
            }
        }
    }
    Closed::Left(last)
}

/// Whether trustd's report says there is no soul yet, as on a first boot.
///
/// trustd has no code for that case: its report is text, and these are the
/// words looked for (`embra-trustd/src/soul.rs`, `NO_SOUL_ERROR`). Every
/// other report is a failed verification and halts the system.
/// The sentence embra-trustd reports for a soul document that does not
/// exist while no hash is stored (`NO_SOUL_ERROR` in
/// `embra-trustd/src/soul.rs`, pinned there as this text): a first boot.
/// Reword one and the other with it.
const NO_SOUL_REPORT: &str = "Soul document not found — no soul exists (first run or data loss)";

/// Whether trustd's report is the first-boot sentence. The comparison is
/// exact: a database error that happens to say "not found", a missing
/// hash, a document without its soul field — none of them reads as a first
/// boot, so none re-seals a machine that was sealed (#52).
fn is_first_run(reason: &str) -> bool {
    reason.trim() == NO_SOUL_REPORT
}

/// What embrad does with trustd's verdict (`verify_soul`).
#[derive(Debug, PartialEq)]
enum SoulDecision {
    /// The soul as stored matches its hash: the boot continues.
    Pass,
    /// trustd's first-boot sentence, exactly: Learning Mode.
    FirstRun,
    /// Anything else: the machine halts with this reason (the mismatch
    /// spelled out when trustd gave no words).
    Halt(String),
}

fn soul_decision(valid: bool, error: &str, computed: &str, stored: &str) -> SoulDecision {
    if valid {
        return SoulDecision::Pass;
    }
    let reason = if error.is_empty() {
        format!("Soul hash mismatch: computed={computed}, stored={stored}")
    } else {
        error.to_string()
    };
    if is_first_run(&reason) {
        SoulDecision::FirstRun
    } else {
        SoulDecision::Halt(reason)
    }
}


#[cfg(test)]
pub(crate) mod test_support {
    /// The tests that spawn children, and the orphan-reaper guard, run one
    /// at a time. The harness runs tests on parallel threads of one process,
    /// and `reconcile::reap_orphans` with an empty supervised list reaps
    /// every exited child of that process: a child of another test taken
    /// that way leaves its `wait` with no child to collect (`stop_one` then
    /// answers `None`), and a zombie of another test counts in the reaper
    /// guard's sweep. Seen as CI job 1794 under the runner's load.
    pub(crate) static CHILDREN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// `code` without what stands between quotation marks: a test that reads
    /// a source names what it looks for there, and starts nothing.
    fn without_strings(code: &str) -> String {
        let (mut out, mut quoted) = (String::new(), false);
        let mut chars = code.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' if quoted => drop(chars.next()),
                '"' => quoted = !quoted,
                _ if !quoted => out.push(c),
                _ => {}
            }
        }
        out
    }

    /// Every test of this crate that starts a program, or runs the reaper or
    /// the loop, holds [`CHILDREN`]. One that did not lost its child to
    /// another's sweep now and then, and only under load.
    #[test]
    fn every_test_that_starts_a_program_or_sweeps_holds_the_children() {
        let starts = |code: &str| {
            let made = code.contains("Command::new(") && [".spawn()", ".status()", ".output()"].iter().any(|run| code.contains(run));
            made || ["Rig::new(", "run_until(", "reap_orphans(", "reap(Vec", ".start_service(", ".restart_service(", ".start_all(", "passes_on("].iter().any(|call| code.contains(call))
        };
        let (mut held, mut bare) = (0, Vec::new());
        for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap().flatten() {
            let text = std::fs::read_to_string(file.path()).expect("a source of this crate");
            // Each test, from its attribute to the brace that ends it.
            for test in text.split("\n    #[test]\n").flat_map(|part| part.split("\n    #[tokio::test")).skip(1) {
                let body = test.split("\n    }\n").next().unwrap_or_default();
                let code: String = body.lines().filter(|line| !line.trim_start().starts_with("//")).map(|line| format!("{line}\n")).collect();
                let code = without_strings(&code);
                match (starts(&code), code.contains("CHILDREN")) {
                    (true, true) => held += 1,
                    (true, false) => bare.push(format!("{}: {}", file.file_name().to_string_lossy(), code.lines().find(|line| line.contains("fn ")).unwrap_or_default().trim())),
                    _ => {}
                }
            }
        }
        assert!(held > 40, "the tests that start a program were read: {held}");
        assert!(bare.is_empty(), "each takes `CHILDREN` first:\n{}", bare.join("\n"));
    }

    /// Whether a descriptor is closed at an exec.
    pub(crate) fn closed_at_exec(fd: i32) -> bool {
        // SAFETY: a flag of this process's own descriptor is read.
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    }

    /// Whether the shell that `command` starts holds this process's
    /// descriptor `fd`.
    pub(crate) async fn passes_on(mut command: tokio::process::Command, fd: i32) -> bool {
        command.arg("-c").arg(format!("[ -e /proc/self/fd/{fd} ]")).status().await.unwrap().success()
    }

    /// A descriptor that goes through an exec, as one made with `dup` does.
    pub(crate) struct Passing(pub(crate) i32);

    /// The lowest number a passing descriptor is given. A test looks for its
    /// number in a child shell, and a shell holds low numbers of its own
    /// while it runs: dash keeps the output it redirected at 10, the lowest
    /// free number from there. A descriptor that `dup` happened to number
    /// 10 was found "held" in a child that had inherited nothing.
    pub(crate) const PASSING_FROM: i32 = 64;

    impl Passing {
        pub(crate) fn new() -> Self {
            // SAFETY: a copy of this process's own standard input, which
            // the drop closes.
            let fd = unsafe { libc::fcntl(0, libc::F_DUPFD, PASSING_FROM) };
            assert!(fd >= PASSING_FROM && !closed_at_exec(fd), "{fd}");
            Passing(fd)
        }
    }

    impl Drop for Passing {
        fn drop(&mut self) {
            // SAFETY: the descriptor `new` made.
            unsafe { libc::close(self.0) };
        }
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::{fold_refusal, refusal_path};

    #[test]
    fn a_refusal_file_is_folded_into_the_halt_reason() {
        assert_eq!(refusal_path("embra-brain"), "/embra/ephemeral/embra-brain.refusal");
        assert_eq!(
            fold_refusal("embra-brain exited immediately with status: ExitStatus(1)".into(), "embra-brain", Some("the knowledge graph is at schema 15")),
            "embra-brain exited immediately with status: ExitStatus(1); embra-brain refused to start: the knowledge graph is at schema 15"
        );
        assert_eq!(fold_refusal("x".into(), "embra-brain", None), "x");
    }
}

#[cfg(test)]
mod boot_environment_tests {
    /// The scrub clears the environment and sets the kept variables again:
    /// it removes no variable by name, since `remove_var("=a")` panics and
    /// a boot line's ` =a=b` hands init that name.
    #[test]
    fn the_scrub_clears_the_environment_and_removes_no_variable_by_name() {
        let source = include_str!("supervisor.rs");
        let body = &source[source.find("pub fn scrub_boot_environment() {").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("libc::clearenv();") && body.contains("std::env::set_var(name, value);"), "{body}");
        assert!(!body.contains("remove_var"), "{body}");
    }
}

#[cfg(test)]
mod web_token_tests {
    use super::*;

    /// A supervisor in web mode over a token directory of the test's own.
    /// The logs are on the tmpfs the machine runs on, and a service writes a
    /// line for whoever asks it, refused callers included: each log is cut
    /// back to its end once it has passed its limit, embrad's own too, at
    /// every look at the services.
    #[test]
    fn the_services_logs_are_cut_back_while_they_run() {
        use std::os::unix::fs::FileExt;
        let dir = std::env::temp_dir().join(format!("embrad-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["embra-trustd", "embrad", "stranger"] {
            let log = std::fs::File::create(dir.join(format!("{name}.log"))).unwrap();
            log.write_all_at(b"the last line\n", 9 << 20).unwrap();
        }
        std::fs::write(dir.join("embra-web.log"), "short\n").unwrap();
        trim_logs_in(&dir, ["embra-trustd", "embra-web", "not-started"].into_iter());
        let size = |name: &str| std::fs::metadata(dir.join(format!("{name}.log"))).unwrap().len();
        for name in ["embra-trustd", "embrad"] {
            assert!(size(name) < 2 << 20, "{name}: {} bytes", size(name));
            assert!(std::fs::read(dir.join(format!("{name}.log"))).unwrap().ends_with(b"the last line\n"), "{name}");
        }
        assert_eq!((size("embra-web"), size("stranger")), (6, (9 << 20) + 14), "what is short, and what is no service's, is left");
        assert!(!dir.join("not-started.log").exists());
        let look = include_str!("reconcile.rs").split("\nasync fn tick(").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("a look");
        assert!(look.contains("supervisor.trim_logs();"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every port a service is started on or a health check dials is one
    /// the kernel gives no client (`boot::LISTENED_PORTS`), those the swarm
    /// service is started with (its page's port is its bus's) and the two
    /// the ledger's database is started with too, and the list names no
    /// other. The native models' server is started with none.
    #[test]
    fn every_port_a_service_listens_on_is_given_to_no_clients_connection() {
        let mut sup = web_mode("ports");
        let dir = sup.web_token_dir.clone();
        sup.register_services_with(true, true, Path::new("/nonexistent/embrad-test/drm"));
        let mut ports = std::collections::BTreeSet::new();
        for svc in &sup.services {
            match &svc.def.health_check {
                HealthCheck::Grpc { port, .. } | HealthCheck::Door { port, .. } => {
                    ports.insert(*port);
                }
                HealthCheck::Database { address, .. } => {
                    ports.insert(address.port());
                }
                HealthCheck::ProcessAlive => {}
            }
            for pair in svc.def.args.windows(2) {
                if matches!(pair[0].as_str(), "--port" | "--grpc-port" | "--rest-port" | "--swarm-port") {
                    ports.insert(pair[1].parse().unwrap_or_else(|_| panic!("{}: {} {}", svc.def.name, pair[0], pair[1])));
                }
            }
        }
        let swarm = crate::swarm::swarm_args(&crate::swarm::Paths::os(), true, Some("orrery.local"));
        for pair in swarm.windows(2) {
            match pair[0].as_str() {
                "--link-port" | "--bus-port" | "--mdns-port" => ports.insert(pair[1].parse().unwrap_or_else(|_| panic!("embra-swarmd: {} {}", pair[0], pair[1]))),
                "--grpc" => ports.insert(pair[1].parse::<std::net::SocketAddr>().unwrap_or_else(|_| panic!("embra-swarmd: --grpc {}", pair[1])).port()),
                _ => false,
            };
        }
        let ledger = crate::swarm::ledger_args(&crate::swarm::Paths::os().ledger, "::");
        for pair in ledger.windows(2) {
            if matches!(pair[0].as_str(), "--port" | "--replication-port") {
                ports.insert(pair[1].parse().unwrap_or_else(|_| panic!("wardsondb-ledger: {} {}", pair[0], pair[1])));
            }
        }
        let qnm = crate::qnm::qnm_args(&crate::qnm::Paths::os(), false);
        for pair in qnm.windows(2) {
            if pair[0] == "--grpc" {
                ports.insert(pair[1].parse::<std::net::SocketAddr>().unwrap_or_else(|_| panic!("embra-qnmd: --grpc {}", pair[1])).port());
            }
        }
        assert_eq!(embra_boot::web::SWARM_PORT, embra_boot::swarm::BUS_PORT, "the swarm page's port is the bus's number");
        assert_eq!(ports, crate::boot::LISTENED_PORTS.into_iter().collect(), "the ports the services listen on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A connection whose two ends are one address and port reached itself
    /// and is no service; any other is.
    #[test]
    fn a_connection_that_reached_itself_is_no_service() {
        let at = |s: &str| Some(s.parse::<std::net::SocketAddr>().unwrap());
        assert!(reached_itself(at("127.0.0.1:50002"), at("127.0.0.1:50002")));
        assert!(!reached_itself(at("127.0.0.1:41234"), at("127.0.0.1:50002")));
        assert!(!reached_itself(None, None), "ends that could not be read are no such connection");
        assert!(!reached_itself(None, at("127.0.0.1:50002")));
    }

    fn web_mode(tag: &str) -> Supervisor {
        let mut sup = Supervisor::with_cmdline(Cmdline::parse("embra.web=1"));
        sup.web_token_dir = std::env::temp_dir().join(format!("embrad-web-token-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sup.web_token_dir);
        sup
    }

    fn env_of(sup: &Supervisor, service: &str, key: &str) -> Option<String> {
        let svc = sup.services.iter().find(|s| s.def.name == service)?;
        svc.def.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// The provider's key and the GitHub token reach the brain through its
    /// environment and never through its arguments, which any process
    /// reads in `/proc`: the key from its provider's file, then the legacy
    /// one, then embrad's own variable, none for a provider without a key;
    /// the token from its file.
    #[test]
    fn the_brains_key_and_its_github_token_travel_in_its_environment_and_never_in_its_arguments() {
        let files = std::collections::HashMap::from([
            ("/embra/state/api_key_anthropic", "stand-in-key\n"),
            ("/embra/state/api_key", "stand-in-legacy"),
            ("/embra/state/github_token", "stand-in-token\n"),
        ]);
        let read = |path: &str| files.get(path).map(|text| text.to_string());
        let pairs = |list: Vec<(String, String)>| list.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>();
        assert_eq!(pairs(brain_secrets("anthropic", read, |_| None)), ["EMBRA_API_KEY=stand-in-key", "GITHUB_TOKEN=stand-in-token"]);
        assert_eq!(pairs(brain_secrets("gemini", read, |_| None)), ["EMBRA_API_KEY=stand-in-legacy", "GITHUB_TOKEN=stand-in-token"], "the legacy file");
        let env = |name: &str| (name == "GEMINI_API_KEY").then(|| "stand-in-env".to_string());
        assert_eq!(pairs(brain_secrets("gemini", |_| None, env)), ["EMBRA_API_KEY=stand-in-env"], "embrad's own variable, last");
        assert_eq!(pairs(brain_secrets("ollama", read, |_| None)), ["GITHUB_TOKEN=stand-in-token"], "no key for a provider without one");
        assert_eq!(pairs(brain_secrets("anthropic", |path| (path == "/embra/state/api_key_anthropic").then(|| " \n".to_string()), |_| None)), Vec::<String>::new(), "an empty file is no key");
        // The registered brain carries neither in its arguments.
        let mut sup = web_mode("brain-secrets");
        sup.register_services_with(true, false, Path::new("/nonexistent/embrad-test/drm"));
        let args = sup.service_args("embra-brain").expect("the brain is registered");
        assert!(!args.iter().any(|a| a == "--api-key" || a == "--github-token"), "{args:?}");
        let code = include_str!("supervisor.rs");
        let code = code.split("\nmod web_token_tests {").next().unwrap();
        assert!(!code.contains("brain_args.push(\"--api-key\"") && !code.contains("brain_args.push(\"--github-token\""));
        // Nor does its definition hold one: each start reads them
        // (`a_brain_that_starts_again_has_the_credentials_that_are_stored_now`).
        assert!(sup.services.iter().find(|s| s.def.name == "embra-brain").unwrap().def.env.is_empty());
        let _ = std::fs::remove_dir_all(&sup.web_token_dir);
    }

    /// A brain that starts again is handed what is stored now, not what the
    /// boot found: a bearer taken away does not come back, a GitHub token
    /// and a key replaced in this boot are the new ones, a bearer first set
    /// in it is there, and the provider is the one switched to.
    #[tokio::test]
    async fn a_brain_that_starts_again_has_the_credentials_that_are_stored_now() {
        let _children = test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-brain-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stored = |name: &str, value: &str| std::fs::write(dir.join(name), format!("{value}\n")).unwrap();
        stored("api_provider", "anthropic");
        stored("api_key_anthropic", "stand-in-key-1");
        stored("github_token", "stand-in-token-1");
        stored("bearer_ollama", "stand-in-bearer-1");
        let seen = dir.join("seen");
        let mut sup = Supervisor::new();
        sup.state_dir = dir.clone();
        sup.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
        let brain = sup.services.iter().position(|s| s.def.name == "embra-brain").expect("the brain is registered");
        // A stand-in in the brain's place: it writes what it was handed and stays.
        let def = &mut sup.services[brain].def;
        def.binary = "/bin/sh".into();
        def.args.splice(0..0, ["-c".to_string(), format!("{{ env | grep -E '^(EMBRA_|GITHUB_)'; echo \"args: $*\"; }} > {0}.part; mv {0}.part {0}; exec sleep 600", seen.display()), "embra-brain".to_string()]);
        def.health_check = HealthCheck::ProcessAlive;
        def.restart_policy.backoff_base = Duration::from_millis(1);
        async fn handed(seen: &Path) -> String {
            loop {
                if let Ok(text) = std::fs::read_to_string(seen) {
                    let _ = std::fs::remove_file(seen);
                    return text;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        sup.start_service(brain).await.unwrap();
        let first = handed(&seen).await;
        for held in ["EMBRA_API_KEY=stand-in-key-1\n", "GITHUB_TOKEN=stand-in-token-1\n", "EMBRA_OLLAMA_BEARER=stand-in-bearer-1\n", "--api-provider anthropic"] {
            assert!(first.contains(held), "{held}: {first}");
        }
        // embrad's own variable stands in where nothing is stored.
        let bearer = |text: &str, name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('=').map(str::to_string));
        assert_eq!(bearer(&first, "EMBRA_LM_STUDIO_BEARER"), std::env::var("EMBRA_LM_STUDIO_BEARER").ok(), "{first}");

        std::fs::remove_file(dir.join("bearer_ollama")).unwrap();
        stored("github_token", "stand-in-token-2");
        stored("bearer_lm_studio", "stand-in-bearer-2");
        stored("api_provider", "gemini");
        stored("api_key_gemini", "stand-in-key-2");
        sup.stop_service(brain).await;
        sup.restart_service(brain).await.unwrap();
        let again = handed(&seen).await;
        for held in ["EMBRA_API_KEY=stand-in-key-2\n", "GITHUB_TOKEN=stand-in-token-2\n", "EMBRA_LM_STUDIO_BEARER=stand-in-bearer-2\n", "--api-provider gemini"] {
            assert!(again.contains(held), "{held}: {again}");
        }
        assert_eq!(bearer(&again, "EMBRA_OLLAMA_BEARER"), std::env::var("EMBRA_OLLAMA_BEARER").ok(), "{again}");
        for gone in ["--api-provider anthropic", "stand-in-key-1", "stand-in-token-1", "stand-in-bearer-1"] {
            assert!(!again.contains(gone), "{gone}: {again}");
        }
        sup.stop_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A GitHub token a release from before stored with the default mode is
    /// narrowed to its owner at boot; a link in its place is left alone.
    #[test]
    fn a_github_token_stored_before_is_narrowed_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("embrad-github-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("github_token");
        std::fs::write(&token, "stand-in-token").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
        keep_private(&token);
        assert_eq!(std::fs::metadata(&token).unwrap().permissions().mode() & 0o777, 0o600);
        let elsewhere = dir.join("elsewhere");
        std::fs::write(&elsewhere, "x").unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        keep_private(&link);
        assert_eq!(std::fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o644, "what a link leads to is left as it was");
        keep_private(&dir.join("absent"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The files on STATE that may hold a credential and that a release from
    /// before stored open are root's alone once the services are registered.
    #[test]
    fn what_was_stored_open_before_is_roots_once_the_services_are_registered() {
        use std::os::unix::fs::PermissionsExt;
        let mut sup = web_mode("narrowed");
        let dir = std::env::temp_dir().join(format!("embrad-narrowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        sup.state_dir = dir.clone();
        let open = ["github_token", "update-source"].map(|name| dir.join(name));
        for path in &open {
            std::fs::write(path, "stand-in").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        sup.register_services_with(true, true, Path::new("/nonexistent/embrad-test/drm"));
        for path in &open {
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600, "{}", path.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&sup.web_token_dir);
    }

    /// The token is made once and kept: a second boot over the same STATE
    /// registers the web console and the display console with the first
    /// boot's token.
    #[test]
    fn a_second_boot_takes_the_token_the_first_one_stored() {
        let mut first = web_mode("kept");
        let dir = first.web_token_dir.clone();
        first.register_services_with(true, true, Path::new("/nonexistent/embrad-test/drm"));
        let token = first.web_token.clone().expect("a token in web mode");
        assert!(embra_boot::web_token::well_formed(&token));
        assert!(first.web_token_stored);
        assert_eq!(embra_boot::web_token::read(&dir).as_deref(), Some(token.as_str()), "on STATE");
        assert_eq!(env_of(&first, "embra-web", WEB_TOKEN_ENV).as_deref(), Some(token.as_str()));

        let mut second = Supervisor::with_cmdline(Cmdline::parse("embra.web=1"));
        second.web_token_dir = dir.clone();
        second.register_services_with(true, true, Path::new("/nonexistent/embrad-test/drm"));
        assert_eq!(second.web_token.as_deref(), Some(token.as_str()), "the same token at the next boot");
        assert_eq!(env_of(&second, "embra-web", WEB_TOKEN_ENV).as_deref(), Some(token.as_str()));
        assert_eq!(env_of(&second, "embra-kiosk", KIOSK_URL_ENV), Some(kiosk_url(&token)));
        assert_eq!(kiosk_url("t"), "https://127.0.0.1:3345/embraOS?token=t&kiosk=1", "the display starts on the console's page, on loopback");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A request for a new token that the machine stopped before answering
    /// is answered by the next boot: a new token, and the request gone.
    #[test]
    fn a_request_left_on_state_is_answered_by_the_next_boot() {
        let mut first = web_mode("asked");
        let dir = first.web_token_dir.clone();
        first.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
        let old = first.web_token.clone().unwrap();
        embra_boot::web_token::ask_rotation(&dir).unwrap();

        let mut second = Supervisor::with_cmdline(Cmdline::parse("embra.web=1"));
        second.web_token_dir = dir.clone();
        second.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
        let new = second.web_token.clone().unwrap();
        assert_ne!(new, old);
        assert!(!embra_boot::web_token::rotation_asked(&dir));
        assert_eq!(embra_boot::web_token::read(&dir).as_deref(), Some(new.as_str()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The loop looks for a request only where a web console runs on a
    /// stored token, and not again in a boot where one failed.
    #[test]
    fn a_request_is_seen_where_a_web_console_runs_and_not_again_after_a_failure() {
        let mut sup = web_mode("seen");
        let dir = sup.web_token_dir.clone();
        embra_boot::web_token::ask_rotation(&dir).unwrap();
        assert!(!sup.web_token_rotation_asked(), "no web console registered: nothing to make again");
        sup.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
        assert!(!sup.web_token_rotation_asked(), "the registration answered the request");
        embra_boot::web_token::ask_rotation(&dir).unwrap();
        assert!(sup.web_token_rotation_asked());
        sup.web_token_rotation_failed = true;
        assert!(!sup.web_token_rotation_asked(), "one failure a boot");
        std::fs::remove_dir_all(&dir).unwrap();

        // The serial TUI: no web console, no token, no request looked for.
        let mut tui = web_mode("tui");
        tui.cmdline = Cmdline::parse("embra.tui=1");
        tui.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
        assert!(tui.web_token.is_none());
        embra_boot::web_token::ask_rotation(&tui.web_token_dir).unwrap();
        assert!(!tui.web_token_rotation_asked());
        std::fs::remove_dir_all(&tui.web_token_dir).unwrap();
    }

    /// A new token reaches both services that carry it, and the display
    /// console's other variables stay as they were registered.
    #[test]
    fn a_new_token_replaces_the_old_one_in_both_services_environments() {
        let mut sup = web_mode("env");
        let dir = sup.web_token_dir.clone();
        sup.register_services_with(true, true, Path::new("/nonexistent/embrad-test/drm"));
        let old = sup.web_token.clone().unwrap();
        let kiosk_before = sup.services.iter().find(|s| s.def.name == "embra-kiosk").unwrap().def.env.clone();
        let new = "0123456789abcdef0123456789abcdef".to_string();
        sup.take_web_token(new.clone());
        assert_eq!(sup.web_token.as_deref(), Some(new.as_str()));
        assert_eq!(env_of(&sup, "embra-web", WEB_TOKEN_ENV).as_deref(), Some(new.as_str()));
        assert_eq!(env_of(&sup, "embra-kiosk", KIOSK_URL_ENV), Some(kiosk_url(&new)));
        let kiosk_after = sup.services.iter().find(|s| s.def.name == "embra-kiosk").unwrap().def.env.clone();
        assert_eq!(kiosk_after.len(), kiosk_before.len(), "replaced, not added");
        for (before, after) in kiosk_before.iter().zip(&kiosk_after) {
            assert_eq!(before.0, after.0);
            if before.0 != KIOSK_URL_ENV {
                assert_eq!(before.1, after.1, "{}", before.0);
            }
        }
        for svc in &sup.services {
            for (_, value) in &svc.def.env {
                assert!(!value.contains(&old), "{} still carries the old token", svc.def.name);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_banner_says_encrypted_volumes_in_one_line_and_nothing_for_plain_ones() {
        assert!(banner_encryption_line("encrypted").is_some_and(|l| l.starts_with("STATE and DATA are encrypted (LUKS2)")));
        assert!(banner_encryption_line("partly encrypted").is_some_and(|l| l.contains("Encrypt STATE and DATA")));
        for word in ["not encrypted", "unknown"] {
            assert_eq!(banner_encryption_line(word), None, "{word}: the banner reads as before");
        }
    }

    /// What the banner says of the token: kept across boots and how to
    /// replace it, or this boot's alone when it could not be stored; and
    /// where the URL is shown.
    #[test]
    fn the_banner_says_whether_the_token_stays_and_where_the_url_is_shown() {
        let kept = banner_token_note(true, false);
        assert!(kept.contains("stays the same across boots") && kept.contains("/web-token rotate"), "{kept}");
        assert!(kept.ends_with("the URL is the credential, with the console passphrase where one is set (/login), and it is shown here only."), "{kept}");
        let unstored = banner_token_note(false, true);
        assert!(unstored.starts_with("This boot's access token") && unstored.contains("the next boot makes another"), "{unstored}");
        assert!(unstored.contains("the display console's menu"), "{unstored}");
    }

    /// The lines an operator at a console reads after a request: what
    /// happened, and the console's URLs as the banner prints them.
    #[test]
    fn the_lines_after_a_new_token_name_what_happened_and_the_new_urls() {
        let token = "0123456789abcdef0123456789abcdef";
        let lines = new_token_lines(token, &[], None, true);
        assert!(lines[0].contains("a new access token") && lines[0].contains("every browser is signed out"), "{}", lines[0]);
        assert!(lines.iter().any(|l| l.contains("https://localhost:3345/embraOS?token=0123456789abcdef0123456789abcdef")));
        assert!(lines.iter().any(|l| l.contains("https://localhost:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef")), "the swarm page's URL has the new token too: {lines:?}");
        assert!(lines.last().unwrap().contains("The display console is on the new URL"), "{lines:?}");
        assert!(!new_token_lines(token, &[], None, false).iter().any(|l| l.contains("display console")));
        let named = new_token_lines(token, &[], Some("orrery.local"), false);
        assert!(named.iter().any(|l| l.contains("https://orrery.local:3345/embraOS?token=0123456789abcdef0123456789abcdef")), "{named:?}");
        assert!(named.iter().any(|l| l.contains("https://orrery.local:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef")), "{named:?}");
    }

    #[test]
    fn the_console_url_carries_the_token() {
        // The banner's first line is the console through QEMU's port forward
        // with the access token; the records decide what follows
        // (`net_lease::console_urls`).
        let token = "0123456789abcdef0123456789abcdef";
        let urls = embra_boot::net_lease::console_urls(token, &[], None);
        assert_eq!(urls.iter().map(|u| u.url.as_str()).collect::<Vec<_>>(), ["https://localhost:3345/embraOS?token=0123456789abcdef0123456789abcdef"]);
        // A machine without an address says so under its one line.
        let lines = super::banner_url_lines(&urls, true);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("https://localhost:3345/embraOS?token=0123456789abcdef0123456789abcdef") && lines[0].contains("QEMU hostfwd"));
        assert!(lines[1].contains("no address on a network yet"));
    }

    #[test]
    fn the_banner_has_a_line_for_every_address_and_says_how_it_came() {
        use embra_boot::net_lease::parse;
        let token = "0123456789abcdef0123456789abcdef";
        let leases = [
            parse("interface=eth0\nip=10.20.0.5\nmask=24\nmetric=102\nsource=static\n").unwrap(),
            parse("interface=eth1\nip=192.168.1.42\nmask=24\nrouter=192.168.1.1\nmetric=103\nsource=dhcp\n").unwrap(),
        ];
        let lines = super::banner_url_lines(&embra_boot::net_lease::console_urls(token, &leases, None), false);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("https://10.20.0.5:3345/embraOS?token=") && lines[1].contains("the address set for eth0, 10.20.0.5/24"));
        assert!(lines[2].contains("https://192.168.1.42:3345/embraOS?token=") && lines[2].contains("the address DHCP leased to this machine, 192.168.1.42/24 on eth1"));

        // The swarm page is listed with the console: under its heading, at
        // every address the console is reached at, on its own port and path.
        let swarm = super::banner_swarm_lines(token, &leases, None);
        assert_eq!(swarm.len(), 4);
        assert!(swarm[0].contains("The swarm page (embraOS-Epoch-Swarm, experimental):"), "{}", swarm[0]);
        assert!(swarm[1].contains("https://localhost:3346/embraOS_Epoch_Swarm?token=0123456789abcdef0123456789abcdef") && swarm[1].contains("QEMU hostfwd"));
        assert!(swarm[2].contains("https://10.20.0.5:3346/embraOS_Epoch_Swarm?token=") && swarm[2].contains("the address set for eth0"));
        assert!(swarm[3].contains("https://192.168.1.42:3346/embraOS_Epoch_Swarm?token=") && swarm[3].contains("192.168.1.42/24 on eth1"));
        // A machine without an address says so once, under the console's line.
        assert_eq!(super::banner_swarm_lines(token, &[], None).len(), 2);

        // While mDNS answers to the machine's name, a line at that name follows the addresses.
        let named = super::banner_url_lines(&embra_boot::net_lease::console_urls(token, &leases, Some("orrery.local")), false);
        assert_eq!(named.len(), 4);
        assert!(named[3].contains("https://orrery.local:3345/embraOS?token=") && named[3].contains("this machine's name under .local"), "{}", named[3]);
        let swarm = super::banner_swarm_lines(token, &leases, Some("orrery.local"));
        assert!(swarm[4].contains("https://orrery.local:3346/embraOS_Epoch_Swarm?token=") && swarm[4].contains("(mDNS, experimental)"), "{}", swarm[4]);
    }

    /// The web console is started on the two sockets embrad holds: its
    /// flags name their numbers, no other service is told of a door, and
    /// its health is asked at the door, by a connection that is taken up
    /// (one that is merely made reaches embrad's own socket). Where embrad
    /// could not open them the web console is told of none and binds its
    /// ports itself.
    #[test]
    fn the_web_console_is_started_on_the_doors_embrad_holds() {
        let mut supervisor = web_mode("doors");
        supervisor.hold_web_doors(crate::doors::Doors::open_at(0, 0));
        supervisor.register_services_with(true, false, Path::new("/nonexistent/embrad-test/drm"));
        let held = supervisor.web_doors.as_ref().expect("the doors are kept").args();
        let args = supervisor.service_args("embra-web").expect("the web console is registered");
        let value = |flag: &str| args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1].clone());
        assert_eq!([value("--console-door"), value("--swarm-door")], [Some(held[1].clone()), Some(held[3].clone())]);
        let web = supervisor.services.iter().find(|svc| svc.def.name == "embra-web").unwrap();
        assert!(matches!(web.def.health_check, HealthCheck::Door { port: embra_boot::web::CONSOLE_PORT, .. }), "asked at the door");
        for other in supervisor.services.iter().filter(|svc| svc.def.name != "embra-web") {
            assert!(!other.def.args.iter().any(|arg| arg.ends_with("-door")), "{}: told of no door", other.def.name);
        }
        let _ = std::fs::remove_dir_all(&supervisor.web_token_dir);

        let mut bare = web_mode("doors-none");
        bare.hold_web_doors(Err(std::io::Error::other("the port is taken")));
        bare.register_services_with(true, false, Path::new("/nonexistent/embrad-test/drm"));
        let args = bare.service_args("embra-web").expect("the web console is registered");
        assert!(bare.web_doors.is_none() && !args.iter().any(|arg| arg.ends_with("-door")), "{args:?}");
        let _ = std::fs::remove_dir_all(&bare.web_token_dir);
    }

    /// The web console's process is started with both doors open in it and
    /// every other service with neither: a child that looks for the two
    /// sockets under the numbers of the flags stays up under the web
    /// console's name and ends at once under another service's.
    #[tokio::test]
    async fn the_doors_are_handed_to_the_web_console_and_to_no_other_service() {
        let _children = test_support::CHILDREN.lock().await;
        for (name, held) in [("embra-web", true), ("embra-apid", false)] {
            let mut sup = Supervisor::new();
            sup.hold_web_doors(crate::doors::Doors::open_at(0, 0));
            let flags = sup.web_doors.as_ref().expect("the doors are kept").args();
            let look = format!("[ -S /proc/self/fd/{} ] && [ -S /proc/self/fd/{} ] && exec sleep 600", flags[1], flags[3]);
            sup.services.push(ServiceState {
                def: ServiceDef { name: name.into(), binary: "/bin/sh".into(), args: vec!["-c".into(), look], env: vec![], health_check: HealthCheck::ProcessAlive, restart_policy: RestartPolicy::default(), essential: true },
                child: None,
                pid: None,
                started_at: None,
                restart_count: 0,
                status: ServiceStatus::Stopped,
            });
            let started = sup.start_service(0).await;
            assert_eq!(started.is_ok(), held, "{name}: {started:?}");
        }
    }

    /// The web console is up once a connection to its door is taken up,
    /// and not while embrad alone holds the port: there a connection is
    /// made at once, which the check of a port takes for a service, and
    /// nothing ends it. A check that waits at the door ends the moment the
    /// console serves. Where the port is the console's own bind (embrad
    /// holds no door) the connection is made again until it is there.
    #[tokio::test]
    async fn the_web_console_is_up_once_it_takes_a_connection_up_and_not_while_embrad_alone_holds_its_port() {
        use embra_common::tls::test_support::{TestCa, Usage};
        use embra_common::tls::{self, Callers};
        let checked = |health_check: HealthCheck| {
            let mut sup = Supervisor::new();
            sup.services.push(ServiceState {
                def: ServiceDef { name: "embra-web".into(), binary: String::new(), args: vec![], env: vec![], health_check, restart_policy: RestartPolicy::default(), essential: true },
                child: None,
                pid: None,
                started_at: None,
                restart_count: 0,
                status: ServiceStatus::Starting,
            });
            sup
        };
        // A web console's listener on a socket: TLS, and a caller that is gone is closed.
        let ca = TestCa::new();
        let serve = |socket: tokio::net::TcpListener| {
            let config = tls::server_config(&ca.authority(), &ca.issue(&["localhost"], &[], Usage::Server, 1970, 9999), &Callers::Anyone, tls::ALPN_HTTP11).unwrap();
            let mut taken = tls::incoming(socket, config, Callers::Anyone).into_inner();
            tokio::spawn(async move { while taken.recv().await.is_some() {} });
        };

        let doors = crate::doors::Doors::open_at(0, 0).unwrap();
        let port = doors.addresses().unwrap().0.port();
        // embrad alone holds the port.
        checked(HealthCheck::Grpc { port, timeout: Duration::from_secs(60) }).wait_for_health(0).await.expect("a connection is made to a port embrad holds, whoever serves it");
        let nobody = checked(HealthCheck::Door { port, timeout: Duration::from_millis(300) }).wait_for_health(0).await.expect_err("nobody serves the door");
        assert!(nobody.to_string().contains(&format!("embra-web failed health check (no connection to port {port} was taken up within")), "{nobody}");

        // A check that waits at the door, then the web console on the socket it was handed.
        let web = checked(HealthCheck::Door { port, timeout: Duration::from_secs(120) });
        let waiting = web.wait_for_health(0);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut waiting).await.is_err(), "it waits while nobody serves");
        let socket = doors.console_socket().unwrap();
        socket.set_nonblocking(true).unwrap();
        serve(tokio::net::TcpListener::from_std(socket).unwrap());
        waiting.await.expect("up the moment the console serves");
        checked(HealthCheck::Door { port, timeout: Duration::from_secs(120) }).wait_for_health(0).await.expect("and from then on");

        // No door of embrad's: a port nothing listens on, then the web console's own bind.
        let own = tokio::net::TcpSocket::new_v4().unwrap();
        own.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = own.local_addr().unwrap().port();
        let web = checked(HealthCheck::Door { port, timeout: Duration::from_secs(120) });
        let waiting = web.wait_for_health(0);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut waiting).await.is_err(), "refused: nothing listens yet");
        serve(own.listen(16).unwrap());
        waiting.await.expect("up once the console has bound its port and serves");
    }

    /// The web console is told both of its ports: the console's, which
    /// the health check waits for, and the swarm page's.
    #[test]
    fn the_web_console_is_told_the_consoles_port_and_the_swarm_pages() {
        let mut supervisor = web_mode("two-ports");
        supervisor.register_services_with(true, false, Path::new("/nonexistent/embrad-test/drm"));
        let args = supervisor.service_args("embra-web").expect("the web console is registered");
        let value = |flag: &str| args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1].clone());
        assert_eq!(value("--port"), Some(embra_boot::web::CONSOLE_PORT.to_string()));
        assert_eq!(value("--swarm-port"), Some(embra_boot::web::SWARM_PORT.to_string()));
        let _ = std::fs::remove_dir_all(&supervisor.web_token_dir);
    }
}

#[cfg(test)]
mod first_run_tests {
    use super::is_first_run;

    #[test]
    fn only_a_missing_soul_reads_as_a_first_run() {
        // The text of embra-trustd's `NO_SOUL_ERROR`.
        assert!(is_first_run(
            "Soul document not found — no soul exists (first run or data loss)"
        ));
        // Every other report trustd can make: a failed verification, a halt.
        for failed in [
            "Hash mismatch",
            "Soul hash mismatch: computed=aa, stored=bb",
            "No stored soul hash at /embra/state/soul.sha256 while a soul document exists — restore STATE, or start over: with a clean install from the installer's medium, or on an unencrypted disk image with seed-state.sh --wipe data on its host",
            "Stored soul hash is empty",
            // A database whose own message says "not found", and the
            // sentence with anything around it: neither is a first boot.
            "WardSONDB error: collection not found",
            "The stored soul document lacks its soul field; the seal cannot be checked",
            "Soul document not found — no soul exists (first run or data loss) at /x",
            "Failed to read stored soul hash",
            "Failed to connect to WardSONDB",
            "Failed to parse WardSONDB response",
            "Soul document is null",
            "Expected hash aa but computed bb",
            // trustd's `SEALED_HASH_WITHOUT_SOUL_ERROR`: the document is gone
            // while a hash is stored — tamper or data loss, never a first run.
            "Soul document missing but a sealed hash is stored at /embra/state/soul.sha256 — restore DATA, or remove the hash to start over",
        ] {
            assert!(!is_first_run(failed), "{failed}");
        }
    }

    /// The three-way decision the soul gate makes, including the mismatch
    /// trustd reports with no words of its own (#52).
    #[test]
    fn the_soul_gate_passes_continues_a_first_boot_and_halts_everything_else() {
        use super::{soul_decision, SoulDecision};
        assert_eq!(soul_decision(true, "", "aa", "aa"), SoulDecision::Pass);
        assert_eq!(
            soul_decision(false, "Soul document not found — no soul exists (first run or data loss)", "", ""),
            SoulDecision::FirstRun
        );
        assert_eq!(
            soul_decision(false, "", "aa", "bb"),
            SoulDecision::Halt("Soul hash mismatch: computed=aa, stored=bb".to_string())
        );
        for failed in [
            "Hash mismatch",
            "WardSONDB error: collection not found",
            "Soul document missing but a sealed hash is stored at /embra/state/soul.sha256 — restore DATA, or remove the hash to start over",
        ] {
            assert_eq!(soul_decision(false, failed, "aa", "bb"), SoulDecision::Halt(failed.to_string()), "{failed}");
        }
    }
}

#[cfg(test)]
mod restart_budget_tests {
    use super::*;

    #[test]
    fn default_policy_is_a_burst_limit_that_cannot_self_reset_from_max_backoff() {
        let p = RestartPolicy::default();
        assert_eq!(p.max_restarts, 10);
        assert_eq!(p.backoff_base, Duration::from_secs(1));
        assert_eq!(p.backoff_max, Duration::from_secs(30));
        assert_eq!(p.stable_after, Duration::from_secs(60));
        // A crash loop pacing itself at the maximum backoff must never run
        // long enough to reset its own budget.
        assert!(p.stable_after > p.backoff_max);
    }

    #[test]
    fn budget_resets_only_after_a_restarted_service_runs_stably() {
        let window = Duration::from_secs(60);
        // Never restarted → nothing to reset, however long it has run.
        assert!(!restart_budget_reset_due(0, Duration::from_secs(3600), window));
        // Restarted and still inside the window → keep counting.
        assert!(!restart_budget_reset_due(3, Duration::from_secs(59), window));
        // Restarted and stable for the window → reset.
        assert!(restart_budget_reset_due(3, window, window));
        assert!(restart_budget_reset_due(9, Duration::from_secs(600), window));
    }

    /// A service that used its restart budget is marked `Halted` and is not
    /// started again: the budget bail precedes the spawn, so the test needs
    /// no binary (#52).
    #[tokio::test]
    async fn a_service_past_its_restart_budget_is_halted_and_not_started() {
        let _children = test_support::CHILDREN.lock().await;
        let mut sup = Supervisor::new();
        sup.services.push(ServiceState {
            def: ServiceDef {
                name: "probe".into(),
                binary: String::new(),
                args: vec![],
                env: vec![],
                health_check: HealthCheck::ProcessAlive,
                restart_policy: RestartPolicy { max_restarts: 2, ..RestartPolicy::default() },
                essential: true,
            },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 2,
            status: ServiceStatus::Failed("exited".into()),
        });
        let err = sup.restart_service(0).await.unwrap_err();
        assert!(err.to_string().contains("permanently failed"), "{err}");
        assert_eq!(*sup.service_status(0), ServiceStatus::Halted);
        assert_eq!(sup.services[0].restart_count, 2, "no attempt was counted");
        // Halted stays halted: a second call is a no-op.
        assert!(sup.restart_service(0).await.is_ok());
        assert_eq!(*sup.service_status(0), ServiceStatus::Halted);
    }

    #[test]
    fn backoff_doubles_from_base_and_caps_at_max() {
        let p = RestartPolicy::default();
        let secs: Vec<u64> = (0..7).map(|n| backoff_for(&p, n).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 30, 30]);
        // Absurd counts never overflow past the cap.
        assert_eq!(backoff_for(&p, 40), Duration::from_secs(30));
    }
}

#[cfg(test)]
mod stop_and_health_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::AsyncBufReadExt;

    /// A health is a 200 status line, not the digits `200` anywhere (#29).
    #[test]
    fn a_health_is_a_200_status_line_and_nothing_else() {
        assert!(is_http_200("HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok"));
        assert!(is_http_200("HTTP/1.1 200 \r\n\r\n"));
        assert!(!is_http_200("HTTP/1.1 404 Not Found\r\nContent-Length: 200\r\n\r\n"));
        assert!(!is_http_200("HTTP/1.1 500 Internal Server Error\r\n\r\n{\"code\":200}"));
        assert!(!is_http_200("200 OK"));
        assert!(!is_http_200(""));
    }

    /// A stop is SIGTERM first; a service that exits on it is left its own
    /// status, one that ignores it is killed after the grace (#29).
    #[tokio::test]
    async fn a_stop_is_sigterm_first_and_sigkill_after_the_grace() {
        let _children = test_support::CHILDREN.lock().await;
        let mut polite = Command::new("sleep").arg("30").kill_on_drop(true).spawn().unwrap();
        let status = stop_one(&mut polite, "polite", Duration::from_secs(5)).await.unwrap();
        assert_eq!(status.signal(), Some(15), "ended by SIGTERM: {status:?}");
        // The shell itself stays the process (a `wait`, not an exec of the
        // last command), so the ignored SIGTERM is its own to ignore. It
        // says when its `trap` line is behind it, so the signal lands after
        // that however loaded the host is.
        let mut stubborn = Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; sleep 30 & wait"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = tokio::io::BufReader::new(stubborn.stdout.take().unwrap()).lines();
        assert_eq!(ready.next_line().await.unwrap().as_deref(), Some("ready"));
        let status = stop_one(&mut stubborn, "stubborn", Duration::from_millis(300)).await.unwrap();
        assert_eq!(status.signal(), Some(9), "killed after the grace: {status:?}");
    }

    /// The serial console is started on the stdio kept from the boot: a
    /// console started after the log redirect draws on it, not on what
    /// embrad's stdout has become (#29). The stand-in console exits at
    /// once, which `start_service` reports as an error; what it wrote is
    /// the point.
    #[tokio::test]
    async fn a_restarted_console_draws_on_the_kept_boot_stdio() {
        let _children = test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-console-stdio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let screen = dir.join("screen");
        let out = std::fs::File::create(&screen).unwrap();
        let input = std::fs::File::open("/dev/null").unwrap();
        let mut sup = Supervisor::new();
        sup.boot_stdio = Some((input, out));
        sup.services.push(ServiceState {
            def: ServiceDef {
                name: "embra-console".into(),
                binary: "/bin/sh".into(),
                args: vec!["-c".into(), "echo drawn".into()],
                env: vec![],
                health_check: HealthCheck::ProcessAlive,
                restart_policy: RestartPolicy::default(),
                essential: true,
            },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Stopped,
        });
        let _ = sup.start_service(0).await;
        assert_eq!(std::fs::read_to_string(&screen).unwrap(), "drawn\n");
        // The kept copies stay embrad's: no program it starts is handed them.
        use std::os::unix::io::AsRawFd;
        let (kept_in, kept_out) = keep_boot_stdio().expect("the boot's stdio can be kept");
        for kept in [&kept_in, &kept_out] {
            assert!(test_support::closed_at_exec(kept.as_raw_fd()), "descriptor {}", kept.as_raw_fd());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A service is handed its log and nothing else of embrad's: no
    /// descriptor that would go through an exec, and not the machine's
    /// console as its standard input. The serial console alone reads that,
    /// and the copies kept for it are made in no other mode.
    #[tokio::test]
    async fn a_service_is_handed_none_of_embrads_descriptors() {
        let _children = test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-service-fds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let passing = test_support::Passing::new();
        let said = dir.join("said");
        let look = format!("{{ readlink /proc/$$/fd/0; [ -e /proc/$$/fd/{} ] && echo held; }} > {}", passing.0, said.display());
        let mut sup = Supervisor::new();
        sup.services.push(ServiceState {
            def: ServiceDef {
                name: "embra-stand-in".into(),
                binary: "/bin/sh".into(),
                args: vec!["-c".into(), look],
                env: vec![],
                health_check: HealthCheck::ProcessAlive,
                restart_policy: RestartPolicy::default(),
                essential: true,
            },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Stopped,
        });
        let _ = sup.start_service(0).await;
        assert_eq!(std::fs::read_to_string(&said).unwrap(), "/dev/null\n");
        let _ = std::fs::remove_dir_all(&dir);
        let code = include_str!("supervisor.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert_eq!(code.matches("keep_boot_stdio()").count(), 2, "its definition and one call");
        assert!(code.contains("                if name == \"embra-console\" {\n                    self.boot_stdio = keep_boot_stdio();\n"), "for the serial console alone");
        // (What the test's own standard input is depends on who runs it.)
        assert_eq!(code.matches("cmd.stdin(Stdio::inherit());").count(), 1, "and it alone reads the machine's console");
        assert!(code.contains("            cmd.stdin(Stdio::null());\n            cmd.stdout(out);\n"), "every other one reads nothing");
    }
}

#[cfg(test)]
mod shutdown_during_restart_tests {
    use super::*;

    /// A shutdown signal during a restart's backoff ends the loop at once
    /// (#63): the service here is failed with a 30 s backoff ahead of it,
    /// and the loop returns well within that when the signal fires.
    #[tokio::test]
    async fn a_shutdown_signal_is_answered_during_a_restart_backoff() {
        let _children = test_support::CHILDREN.lock().await;
        let mut sup = Supervisor::new();
        sup.services.push(ServiceState {
            def: ServiceDef {
                name: "probe".into(),
                binary: String::new(),
                args: vec![],
                env: vec![],
                health_check: HealthCheck::ProcessAlive,
                restart_policy: RestartPolicy {
                    backoff_base: Duration::from_secs(30),
                    backoff_max: Duration::from_secs(30),
                    ..RestartPolicy::default()
                },
                essential: true,
            },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Failed("exited".into()),
        });
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = tx.send(());
        });
        let started = Instant::now();
        let stop = crate::reconcile::run_until(&mut sup, async move { rx.await.ok(); ("the test", Stop::Restart) }, None).await;
        assert!(started.elapsed() < Duration::from_secs(5), "the backoff held the signal: {:?}", started.elapsed());
        assert_eq!(sup.services[0].restart_count, 1, "the restart had begun");
        assert_eq!(stop, Stop::Restart);
    }

    /// The loop ends on the signal and hands back how it asked for the
    /// machine to be stopped: `main` restarts on one and powers off on the
    /// other, and nothing else tells the two apart.
    #[tokio::test]
    async fn the_loop_hands_back_how_the_signal_asked_for_the_machine_to_be_stopped() {
        let _children = test_support::CHILDREN.lock().await;
        for asked in [Stop::Restart, Stop::PowerOff] {
            let mut sup = Supervisor::new();
            let stop = crate::reconcile::run_until(&mut sup, async move { ("the test", asked) }, None).await;
            assert_eq!(stop, asked);
        }
    }

    /// What an unmount's result asks for at the end of a boot: a busy
    /// filesystem is remounted read-only, one that is not mounted is passed
    /// over, and any other refusal ends the try.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_mappings_are_closed_after_their_filesystems_and_a_busy_one_is_left() {
        use embra_boot::luks::{DATA_MAPPING, STATE_MAPPING};
        let mut tried = Vec::new();
        let closed = close_the_mappings(&|_| true, &mut |m| {
            tried.push(m.to_string());
            if m == DATA_MAPPING { Err("in use".into()) } else { Ok(()) }
        });
        assert_eq!(tried, [DATA_MAPPING, STATE_MAPPING], "DATA's first, and STATE's after a busy DATA all the same");
        assert_eq!(closed, [(DATA_MAPPING, Err("in use".to_string())), (STATE_MAPPING, Ok(()))]);
        let none = close_the_mappings(&|_| false, &mut |_| panic!("no mapping, no close"));
        assert!(none.is_empty(), "an unencrypted machine runs nothing");
        // After the filesystems: settle_the_disks unmounts them first.
        let src = include_str!("supervisor.rs");
        let settle = &src[src.find("\nfn settle_the_disks() {").expect("settle_the_disks")..];
        let settle = &settle[..settle.find("\n}\n").expect("its end")];
        let unmounts = settle.find("for path in DISK_MOUNTS {").expect("the unmounts");
        let closes = settle.find("close_the_mappings(").expect("the closes");
        assert!(unmounts < closes, "the mappings after their filesystems");
    }

    #[test]
    fn a_busy_filesystem_is_remounted_read_only_and_one_that_is_not_mounted_is_passed_over() {
        use nix::errno::Errno;
        assert_eq!(after_unmount(Ok(())), AfterUnmount::Done);
        assert_eq!(after_unmount(Err(Errno::EBUSY)), AfterUnmount::ReadOnly);
        assert_eq!(after_unmount(Err(Errno::EINVAL)), AfterUnmount::Nothing, "not a mount point");
        assert_eq!(after_unmount(Err(Errno::ENOENT)), AfterUnmount::Nothing, "no such directory");
        assert_eq!(after_unmount(Err(Errno::EPERM)), AfterUnmount::GiveUp(Errno::EPERM));
        // The workspace is a bind mount of a directory on DATA: it goes
        // first, or DATA is busy with it.
        assert_eq!(DISK_MOUNTS, ["/embra/workspace", "/embra/data", "/embra/state"]);
    }

    /// Only PID 1 ends every other process: `kill(-1, …)` anywhere else is
    /// every process the caller may signal. The test would not be here to
    /// assert it otherwise.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_last_processes_are_ended_by_pid_one_alone() {
        assert_ne!(std::process::id(), 1);
        end_every_other_process();
    }
}

#[cfg(test)]
mod key_source_tests {
    use super::*;

    /// OpenAI's key comes from its own file or embrad's variable, and never
    /// from the legacy file, which holds Anthropic's or Gemini's.
    #[test]
    fn openais_key_is_never_taken_from_the_legacy_file() {
        let legacy_only = |path: &str| (path == "/embra/state/api_key").then(|| "stand-in-legacy".to_string());
        let pairs = |secrets: Vec<(String, String)>| secrets.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>();
        assert!(pairs(brain_secrets("openai", legacy_only, |_| None)).is_empty(), "the legacy file is not OpenAI's");
        assert_eq!(pairs(brain_secrets("anthropic", legacy_only, |_| None)), ["EMBRA_API_KEY=stand-in-legacy"], "it is Anthropic's");
        let own = |path: &str| match path {
            "/embra/state/api_key_openai" => Some("stand-in-openai\n".to_string()),
            "/embra/state/api_key" => Some("stand-in-legacy".to_string()),
            _ => None,
        };
        assert_eq!(pairs(brain_secrets("openai", own, |_| None)), ["EMBRA_API_KEY=stand-in-openai"]);
        let env = |name: &str| (name == "OPENAI_API_KEY").then(|| "stand-in-env".to_string());
        assert_eq!(pairs(brain_secrets("openai", legacy_only, env)), ["EMBRA_API_KEY=stand-in-env"], "embrad's own variable, last");
    }

    /// A native model has no key, as Ollama and LM Studio have none: before
    /// it was named here the brain was handed Anthropic's.
    #[test]
    fn a_provider_without_a_key_is_handed_none() {
        for keyless in ["ollama", "lm_studio", "native"] {
            assert_eq!(key_sources(keyless), None, "{keyless}");
        }
        assert_eq!(key_sources("gemini"), Some(("/embra/state/api_key_gemini", "GEMINI_API_KEY")));
        assert_eq!(key_sources("openai"), Some(("/embra/state/api_key_openai", "OPENAI_API_KEY")));
        for anthropic in ["anthropic", "", "nobody"] {
            assert_eq!(key_sources(anthropic), Some(("/embra/state/api_key_anthropic", "ANTHROPIC_API_KEY")), "{anthropic:?}");
        }
    }
}

#[cfg(test)]
mod launch_argument_tests {
    use super::*;

    /// The database is told to listen on loopback alone (#32): every
    /// in-guest client reaches it at `127.0.0.1:8090`, the QEMU scripts
    /// forward no 8090, and a bridged VM or bare metal keeps the one
    /// unauthenticated store off the wire. The pair rides beside the port.
    #[test]
    fn the_database_is_told_to_listen_on_loopback_alone() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let args = supervisor.service_args("wardsondb").expect("the database is registered");
        let pair = args.windows(2).find(|w| w[0] == "--bind").expect("--bind is passed");
        assert_eq!(pair[1], "127.0.0.1");
        let port = args.windows(2).find(|w| w[0] == "--port").expect("--port is passed");
        assert_eq!(port[1], "8090");
    }

    /// Both databases keep a floor of free space on DATA and hold nothing
    /// for a scan accelerator: the graph's and the swarm's ledger. The
    /// program knows both flags by these names.
    #[test]
    fn both_databases_stop_short_of_a_full_disk_and_hold_no_accelerator() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let graph = supervisor.service_args("wardsondb").expect("the database is registered");
        let ledger = crate::swarm::ledger_args(&crate::swarm::Paths::os().ledger, "::");
        for args in [graph, &ledger[..]] {
            assert!(args.iter().any(|arg| arg == "--no-bitmap"), "{args:?}");
            assert!(args.windows(2).any(|pair| pair == ["--min-free-mb", "128"]), "{args:?}");
        }
        let flags = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../wardsondb/src/config.rs")).unwrap();
        for field in ["pub no_bitmap: bool", "pub min_free_mb: u64"] {
            assert!(flags.contains(field), "{field}");
        }
    }

    /// The database's log has one writer, the stream embrad hands it. The
    /// second sink the program has, a file, was given the same file: the
    /// stream wrote over what the sink had appended. The stream carries
    /// colour codes unless the environment says otherwise, and that is said
    /// to the database alone: the consoles' colours hang on the same
    /// variable.
    #[test]
    fn the_databases_log_has_one_writer_and_no_colour_codes() {
        for line in ["", "embra.dbverbose=1", "embra.tui=1", "embra.web=1"] {
            let mut supervisor = Supervisor::with_cmdline(Cmdline::parse(line));
            supervisor.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
            let args = supervisor.service_args("wardsondb").expect("the database is registered");
            let sink = args.windows(2).find(|w| w[0] == "--log-file").expect("--log-file is passed");
            assert_eq!(sink[1], "/dev/null", "{line}");
            for service in &supervisor.services {
                let plain = service.def.env.iter().any(|(name, value)| name == "NO_COLOR" && value == "1");
                assert_eq!(plain, service.def.name == "wardsondb", "{line}: {}", service.def.name);
            }
        }
    }

    /// The certificate-minting service listens to the machine alone as
    /// well: every client dials loopback (the round-2 verification of
    /// 2026-10-31, GitHub #10).
    #[test]
    fn the_trust_service_is_told_to_listen_on_loopback_alone() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let args = supervisor.service_args("embra-trustd").expect("trustd is registered");
        let pair = args.windows(2).find(|w| w[0] == "--bind").expect("--bind is passed");
        assert_eq!(pair[1], "127.0.0.1");
        let port = args.windows(2).find(|w| w[0] == "--port").expect("--port is passed");
        assert_eq!(port[1], "50001");
    }

    /// The gateway's gRPC listens to the machine alone: the console,
    /// embra-web and the health check dial loopback, and the conversation
    /// stream behind it, slash commands included, carries no authentication.
    /// Its REST port is not bound here: three read-only GETs.
    #[test]
    fn the_api_gateways_grpc_is_told_to_listen_on_loopback_alone() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let args = supervisor.service_args("embra-apid").expect("apid is registered");
        let pair = args.windows(2).find(|w| w[0] == "--grpc-bind").expect("--grpc-bind is passed");
        assert_eq!(pair[1], "127.0.0.1");
        let port = args.windows(2).find(|w| w[0] == "--grpc-port").expect("--grpc-port is passed");
        assert_eq!(port[1], "50000");
        let brain = args.windows(2).find(|w| w[0] == "--brain-addr").expect("--brain-addr is passed");
        assert_eq!(brain[1], "127.0.0.1:50002", "the gateway dials the brain on loopback, over TLS under its own name");
    }

    /// The trust service's clients are told where it answers as an address:
    /// each dials it and verifies its own name over TLS
    /// (`embra_common::tls::trust_channel`).
    #[test]
    fn the_trust_services_clients_are_told_its_address() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        for service in ["embra-apid", "embra-web"] {
            let Some(args) = supervisor.service_args(service) else { continue };
            let trust = args.windows(2).find(|w| w[0] == "--trust-addr").unwrap_or_else(|| panic!("{service} is told where trustd is"));
            assert_eq!(trust[1], "127.0.0.1:50001", "{service}");
        }
    }

    /// The two consoles are told where the gateway answers as an address:
    /// each reaches it over TLS under its own name, with its own certificate.
    #[test]
    fn the_consoles_are_told_the_gateways_address() {
        for (line, service) in [("embra.web=1", "embra-web"), ("embra.tui=1", "embra-console")] {
            let mut supervisor = Supervisor::with_cmdline(Cmdline::parse(line));
            supervisor.register_services_with(false, false, Path::new("/nonexistent/embrad-test/drm"));
            let args = supervisor.service_args(service).unwrap_or_else(|| panic!("{service} is registered under {line}"));
            let gateway = args.windows(2).find(|w| w[0] == "--apid-addr").unwrap_or_else(|| panic!("{service} is told where the gateway is"));
            assert_eq!(gateway[1], "127.0.0.1:50000", "{service}");
        }
    }

    /// Every service's token is written before the first service starts;
    /// once the trust service answers, and before any of its clients
    /// starts, its CA certificate is copied where they read it, and the
    /// soul is verified over TLS under the trust service's own name and
    /// that copy.
    #[test]
    fn the_cas_certificate_is_copied_for_the_clients_before_the_soul_is_verified_over_tls() {
        let code = include_str!("supervisor.rs");
        let start = code.find("pub async fn start_all").expect("start_all");
        let body = &code[start..start + code[start..].find("\n    async fn start_service").expect("its end")];
        let tokens = body.find("crate::credentials::make_tokens(&self.trust_dir, as_root)").expect("the tokens");
        assert!(tokens < body.find("for i in 0..self.services.len()").unwrap(), "the tokens before the first service");
        let trust = body.find("if name == \"embra-trustd\" {").expect("the trust service's step");
        let copy = body[trust..].find("crate::credentials::copy_authority(&ca, &self.trust_dir, as_root)").expect("the copy");
        let verdict = body[trust..].find("self.verify_soul().await?;").expect("the verdict");
        assert!(copy < verdict, "the copy, then the verdict that reads it");
        assert!(body[trust..].contains("let ca = Path::new(embra_boot::names::PKI_DIR).join(\"ca.crt\");"), "the trust service's own certificate, on STATE");
        let soul = &code[code.find("async fn verify_soul").expect("verify_soul")..];
        let soul = &soul[..soul.find("\n    }\n").unwrap()];
        assert!(soul.contains("tls::trust_channel(&self.trust_dir.join(tls::CA_FILE), tls::TRUST_ADDRESS, Some(SOUL_VERDICT_WITHIN))"), "over TLS, bounded");
        assert!(!soul.contains("TrustServiceClient::connect("), "never in plain text");
    }

    /// The trust service starts first: every other service's identity
    /// comes from it, the database's among them. After it, and before the
    /// database, embrad makes the database's files from it; the soul is
    /// verified once the database answers with its key in force.
    #[test]
    fn the_trust_service_is_started_before_the_database_and_the_soul_is_verified_after_it() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let order: Vec<&str> = supervisor.services.iter().map(|svc| svc.def.name.as_str()).collect();
        assert_eq!(order[..4], ["embra-trustd", "wardsondb", "embra-apid", "embra-brain"]);
        let code = include_str!("supervisor.rs");
        let start = code.find("pub async fn start_all").expect("start_all");
        let body = &code[start..start + code[start..].find("\n    async fn start_service").expect("its end")];
        let trust = body.find("if name == \"embra-trustd\" {").expect("the trust service's step");
        let database = body.find("if name == \"wardsondb\" {").expect("the database's step");
        let prepared = body.find("crate::credentials::prepare_database(&self.trust_dir, embra_common::tls::TRUST_ADDRESS, &self.database_files)").expect("the database's files");
        let verdict = body.find("self.verify_soul().await?;").expect("the soul's verdict");
        assert!(trust < prepared && prepared < database, "the database's files in the trust service's step");
        assert!(database < verdict, "the soul once the database answers");
        assert_eq!(body.matches("self.verify_soul().await?;").count(), 1, "one verdict");
    }

    /// The database is started over TLS with the certificate embra-trustd
    /// mints for it and with its API key file, all by their paths; no key is
    /// an argument. Its clients are told its own name over TLS.
    #[test]
    fn the_database_is_started_with_its_certificate_and_its_key_file_and_no_secret_in_its_arguments() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let args = supervisor.service_args("wardsondb").expect("the database is registered");
        let value = |flag: &str| args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone());
        assert!(args.iter().any(|a| a == "--tls"));
        assert_eq!(value("--tls-cert").as_deref(), Some("/run/embra/keys/wardsondb.crt"));
        assert_eq!(value("--tls-key").as_deref(), Some("/run/embra/keys/wardsondb.key"));
        assert_eq!(value("--api-key-file").as_deref(), Some("/run/embra/keys/wardsondb-api.key"));
        assert!(!args.iter().any(|a| a == "--api-key"), "no key on the command line");
        let health = &supervisor.services.iter().find(|svc| svc.def.name == "wardsondb").unwrap().def.health_check;
        assert!(matches!(health, HealthCheck::Database { address, .. } if address.to_string() == "127.0.0.1:8090"));
        for service in ["embra-trustd", "embra-brain"] {
            let args = supervisor.service_args(service).expect("registered");
            let url = args.windows(2).find(|w| w[0] == "--wardsondb-url").map(|w| w[1].clone());
            assert_eq!(url.as_deref(), Some("https://wardsondb.localhost:8090"), "{service}");
        }
    }

    /// A log's tail is copied without what follows a `token=`. The display
    /// console's launcher logs the address it loads, with the web console's
    /// access token: its log is root's alone and refused to every tool. A
    /// display console that ended at once had the tail of that log copied
    /// into embrad's own, which the tools do read, and onto both consoles
    /// (the second look, 2026-12-17).
    #[test]
    fn a_logs_tail_is_copied_without_the_tokens_it_carries() {
        let token = "0123456789abcdef0123456789abcdef";
        let log = format!("first\nsecond\nLoading https://127.0.0.1:3345/embraOS?token={token}&kiosk=1\nfailed: https://127.0.0.1:3345/embraOS?kiosk=1&token={token}\ntoken={token} token={token}.\nno secret here");
        let tail = tail_without_tokens(&log, 4);
        assert_eq!(
            tail,
            [
                "Loading https://127.0.0.1:3345/embraOS?token=[not copied]&kiosk=1",
                "failed: https://127.0.0.1:3345/embraOS?kiosk=1&token=[not copied]",
                "token=[not copied] token=[not copied]",
                "no secret here",
            ]
        );
        assert!(tail_without_tokens(&log, 40).iter().all(|line| !line.contains(token)));
        assert_eq!(tail_without_tokens("a\nb\nc", 2), ["b", "c"], "the last lines, in their order");
        // The one place a tail is copied goes through it.
        let source = include_str!("supervisor.rs");
        let dump = source.split("fn dump_log_tail(").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("dump_log_tail's body");
        assert!(dump.contains("tail_without_tokens(&log_content, lines)") && !dump.contains("log_content.lines()"), "{dump}");
    }

    /// A database that does not pass its check is not left running: its
    /// key was not proven in force, and a database without its key answers
    /// every program of the machine. At boot the failed check halts the
    /// boot. A database started again while the OS runs failed the same
    /// check, which was logged, and went on running: the next look found a
    /// live process and took it for the database, for the rest of the boot
    /// (the second look, 2026-12-17). The process is ended and the service
    /// stands as failed, so that it is started and checked again under its
    /// budget.
    #[tokio::test]
    async fn a_database_that_fails_its_check_is_ended_and_not_left_running() {
        use embra_common::tls::test_support::{StandInDatabase, TestCa};
        let _children = test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-database-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca = TestCa::new();
        std::fs::write(dir.join("ca.crt"), &ca.pem).unwrap();
        // What answers at the database's address answers a request without its key.
        let open = StandInDatabase::start(&ca, "wardsondb.localhost", |_, _| (200, "{}".into())).await;
        let mut sup = Supervisor::new();
        sup.trust_dir = dir.clone();
        sup.services.push(ServiceState {
            def: ServiceDef {
                name: "wardsondb".into(),
                binary: "/bin/sh".into(),
                args: vec!["-c".into(), "exec sleep 600".into()],
                env: vec![],
                health_check: HealthCheck::Database { address: open.address, timeout: Duration::from_secs(2) },
                restart_policy: RestartPolicy::default(),
                essential: true,
            },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Stopped,
        });
        let refused = sup.start_service(0).await.expect_err("its key is not in force");
        assert!(refused.to_string().contains("its key file is not in force"), "{refused}");
        assert!(sup.services[0].child.is_none(), "the process was ended");
        assert!(matches!(&sup.services[0].status, ServiceStatus::Failed(why) if why.contains("its key file is not in force")), "and the service stands as failed");
        assert!(!sup.check_service(0).await, "the next look finds no database to take for one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every service that is up as a process and fails its check is ended
    /// and stands as failed, so the next look starts it again. Left to
    /// itself it was taken for a running one from then on: a service that
    /// hung at a restart stayed so, and got its restart budget back.
    #[tokio::test]
    async fn a_service_that_fails_its_check_is_ended_and_started_again() {
        let _children = test_support::CHILDREN.lock().await;
        let mut sup = Supervisor::new();
        sup.services.push(ServiceState {
            def: ServiceDef {
                name: "embra-apid".into(),
                binary: "/bin/sh".into(),
                args: vec!["-c".into(), "exec sleep 600".into()],
                env: vec![],
                // Nothing listens on tcpmux's port.
                health_check: HealthCheck::Grpc { port: 1, timeout: Duration::from_millis(100) },
                restart_policy: RestartPolicy::default(),
                essential: true,
            },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Stopped,
        });
        let why = sup.start_service(0).await.expect_err("it opens no port");
        assert!(why.to_string().contains("gRPC port 1 did not open"), "{why}");
        assert!(sup.services[0].child.is_none(), "the process was ended");
        assert!(matches!(&sup.services[0].status, ServiceStatus::Failed(why) if why.contains("did not open")), "and the service stands as failed");
        assert!(!sup.check_service(0).await, "the next look starts it again");
    }

    /// A service that ended is not waited for until its check's time is
    /// over, and one that was slow to pass its check has run stably for no
    /// longer than since then.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_service_that_ended_is_not_waited_for() {
        let _children = test_support::CHILDREN.lock().await;
        let service = |script: &str, health_check: HealthCheck| ServiceState {
            def: ServiceDef { name: "embra-apid".into(), binary: "/bin/sh".into(), args: vec!["-c".into(), script.into()], env: vec![], health_check, restart_policy: RestartPolicy::default(), essential: true },
            child: None,
            pid: None,
            started_at: None,
            restart_count: 0,
            status: ServiceStatus::Stopped,
        };
        let mut sup = Supervisor::new();
        // It is there for the look after half a second, and ends then. Its
        // check would wait for twenty.
        sup.services.push(service("sleep 1; exit 3", HealthCheck::Grpc { port: 1, timeout: Duration::from_secs(20) }));
        let why = sup.start_service(0).await.expect_err("it ended");
        assert!(why.to_string().contains("embra-apid ended before it passed its check"), "{why}");
        assert!(sup.services[0].child.is_none());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        sup.services.push(service("exec sleep 600", HealthCheck::Grpc { port: listener.local_addr().unwrap().port(), timeout: Duration::from_secs(60) }));
        let begun = Instant::now();
        sup.start_service(1).await.unwrap();
        assert!(sup.services[1].started_at.unwrap() >= begun + Duration::from_millis(500), "it counts from the check it passed");
        let mut child = sup.services[1].child.take().unwrap();
        child.kill().await.unwrap();
    }

    /// At a restart the machine is at work, and a service that is ended
    /// for being slow costs a try of its budget: its check has longer.
    #[test]
    fn a_check_at_a_restart_has_longer_than_the_boots() {
        let boots = Duration::from_secs(30);
        assert_eq!(check_within(boots, 0), boots);
        assert_eq!(check_within(boots, 1), Duration::from_secs(90));
        assert_eq!(check_within(boots, 5), Duration::from_secs(90));
        let code = include_str!("supervisor.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert_eq!(code.matches("let timeout = within(timeout);").count(), 3, "the database's, a gRPC port's and a door's");
    }

    /// The zone every service inherits is a zone's name or nothing: any
    /// other text in the file reaches no environment. A NUL in it was a
    /// panic of PID 1 at every boot, the maintenance boots among them.
    #[test]
    fn the_stored_time_zone_is_a_zones_name_or_none() {
        for name in ["UTC", "Etc/UTC", "Etc/GMT+5", "America/Port-au-Prince", "America/Argentina/ComodRivadavia", "EST5EDT", "GB-Eire", "Asia/Ust-Nera", "America/North_Dakota/New_Salem"] {
            assert_eq!(zone_in(name.as_bytes()), Ok(Some(name.to_string())), "{name}");
            assert_eq!(zone_in(format!("{name}\n").as_bytes()), Ok(Some(name.to_string())), "{name}");
        }
        for empty in ["", "\n", "  "] {
            assert_eq!(zone_in(empty.as_bytes()), Ok(None));
        }
        let long = "A".repeat(65);
        for text in ["UTC\0", "\0", "/etc/shadow", ":/etc/shadow", "../../embra/state/x", "Europe/../x", "<UTC>0", "UTC0,M3.2.0", "a b", long.as_str()] {
            assert!(zone_in(text.as_bytes()).is_err(), "{text:?}");
        }
        assert!(zone_in(b"UTC\xff").is_err());
        // No other text of the file is put into the environment.
        let code = include_str!("supervisor.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert_eq!(code.matches("set_var(\"TZ\"").count(), 1);
        assert!(code.contains("match zone_in(&std::fs::read("), "the file is read through the check");
    }

    /// A database whose key is not in force (its key file fails open: one
    /// it cannot read is no authentication) answers a request without the
    /// key, and its start fails there, which halts the boot; one that
    /// refuses it is up. A server under another name than the database's
    /// is never up.
    #[tokio::test]
    async fn a_database_that_answers_without_its_key_halts_the_boot() {
        use embra_common::tls::test_support::{StandInDatabase, TestCa};
        let dir = std::env::temp_dir().join(format!("embrad-database-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ca = TestCa::new();
        std::fs::write(dir.join("ca.crt"), &ca.pem).unwrap();
        let checked = |address: std::net::SocketAddr| {
            let mut sup = Supervisor::new();
            sup.trust_dir = dir.clone();
            sup.services.push(ServiceState {
                def: ServiceDef { name: "wardsondb".into(), binary: String::new(), args: vec![], env: vec![], health_check: HealthCheck::Database { address, timeout: Duration::from_secs(2) }, restart_policy: RestartPolicy::default(), essential: true },
                child: None,
                pid: None,
                started_at: None,
                restart_count: 0,
                status: ServiceStatus::Starting,
            });
            sup
        };
        let open = StandInDatabase::start(&ca, "wardsondb.localhost", |_, _| (200, "{}".into())).await;
        let refused = checked(open.address).wait_for_health(0).await.expect_err("no key in force");
        assert!(refused.to_string().contains("wardsondb answered a request without its key (200): its key file is not in force"), "{refused}");
        assert_eq!(open.seen(), [("/_health".to_string(), None), ("/".to_string(), None)]);
        let keyed = StandInDatabase::start(&ca, "wardsondb.localhost", |path, _| if path == "/_health" { (200, "{}".into()) } else { (401, "{}".into()) }).await;
        checked(keyed.address).wait_for_health(0).await.expect("its key in force");
        let elsewhere = StandInDatabase::start(&ca, "localhost", |_, _| (200, "{}".into())).await;
        let never = checked(elsewhere.address).wait_for_health(0).await.expect_err("another name");
        assert!(never.to_string().contains("did not respond within"), "{never}");
        assert!(elsewhere.seen().is_empty(), "nothing was asked of it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The brain listens to the machine alone: embra-apid beside it is its
    /// one client.
    #[test]
    fn the_brain_is_told_to_listen_on_loopback_alone() {
        let mut supervisor = Supervisor::new();
        supervisor.register_services();
        let args = supervisor.service_args("embra-brain").expect("the brain is registered");
        let pair = args.windows(2).find(|w| w[0] == "--bind").expect("--bind is passed");
        assert_eq!(pair[1], "127.0.0.1");
        let port = args.windows(2).find(|w| w[0] == "--port").expect("--port is passed");
        assert_eq!(port[1], "50002");
    }
}

#[cfg(test)]
mod display_console_tests {
    use super::*;

    /// Registered on a machine whose kernel lists no display: the tests
    /// read nothing from the host's own `/sys/class/drm`.
    fn registered(cmdline: &str, display_present: bool, kiosk_available: bool) -> Supervisor {
        registered_on(cmdline, display_present, kiosk_available, Path::new("/nonexistent/embrad-test/drm"))
    }

    fn registered_on(cmdline: &str, display_present: bool, kiosk_available: bool, drm: &Path) -> Supervisor {
        let mut sup = Supervisor::with_cmdline(Cmdline::parse(cmdline));
        sup.register_services_with(display_present, kiosk_available, drm);
        sup
    }

    /// A stand-in machine with one card: `/dev/dri/card0` and its render
    /// node, the card's device with its driver and bus, and a connector
    /// with a display connected (`root/dev/dri`, `root/sys/class/drm`).
    #[cfg(unix)]
    fn one_card(name: &str, driver: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("embrad-kiosk-card-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let device = root.join("sys/devices/pci0000:00/0000:c5:00.0");
        std::fs::create_dir_all(&device).unwrap();
        std::os::unix::fs::symlink(root.join("sys/bus/pci/drivers").join(driver), device.join("driver")).unwrap();
        std::os::unix::fs::symlink(root.join("sys/bus/pci"), device.join("subsystem")).unwrap();
        std::fs::create_dir_all(root.join("dev/dri")).unwrap();
        for node in ["card0", "renderD128"] {
            std::fs::write(root.join("dev/dri").join(node), b"").unwrap();
            std::fs::create_dir_all(root.join("sys/class/drm").join(node)).unwrap();
            std::os::unix::fs::symlink(&device, root.join("sys/class/drm").join(node).join("device")).unwrap();
            // The device's own list of its nodes.
            std::fs::create_dir_all(device.join("drm").join(node)).unwrap();
        }
        let connector = root.join("sys/class/drm/card0-HDMI-A-1");
        std::fs::create_dir_all(&connector).unwrap();
        std::fs::write(connector.join("status"), "connected").unwrap();
        std::fs::write(connector.join("modes"), "1920x1080\n").unwrap();
        std::fs::write(connector.join("edid"), b"\x00\xff\xff\xff\xff\xff\xff\x00").unwrap();
        root
    }

    #[cfg(unix)]
    fn registered_with_card(cmdline: &str, root: &Path) -> Supervisor {
        registered_with_card_asking(cmdline, root, embra_boot::virtual_gpu::ask)
    }

    /// [`registered_with_card`], with the question a virtual machine's own
    /// card is asked.
    #[cfg(unix)]
    fn registered_with_card_asking(cmdline: &str, root: &Path, ask: crate::display::Ask) -> Supervisor {
        let mut sup = Supervisor::with_cmdline(Cmdline::parse(cmdline));
        sup.ask_card = ask;
        sup.dev_dri = root.join("dev/dri");
        sup.display_record = root.join("run/display-console");
        let _ = std::fs::remove_file(&sup.display_record);
        sup.register_services_with(true, true, &root.join("sys/class/drm"));
        sup
    }

    /// A machine whose only card has no connector (a compute card: NVIDIA's
    /// A2 in a virtual machine without a display of its own) gets neither
    /// udevd nor the display console, no record of one, and a banner that
    /// says the URL is shown on the consoles alone; a card whose connector
    /// has nothing on it keeps the console.
    #[cfg(unix)]
    #[test]
    fn no_display_console_is_registered_where_no_card_has_a_connector() {
        let compute = one_card("compute", "nvidia");
        std::fs::remove_dir_all(compute.join("sys/class/drm/card0-HDMI-A-1")).unwrap();
        let sup = registered_with_card("embra.web=1", &compute);
        let names: Vec<&str> = sup.services.iter().map(|s| s.def.name.as_str()).collect();
        assert!(names.contains(&"embra-web"), "{names:?}");
        assert!(!names.contains(&"embra-kiosk") && !names.contains(&"udevd"), "{names:?}");
        assert!(!sup.kiosk);
        assert_eq!(display_record(&sup), None, "no record of a console that is not there");
        assert!(banner_token_note(true, sup.kiosk).contains("it is shown here only"));
        let idle = one_card("idle", "i915");
        std::fs::write(idle.join("sys/class/drm/card0-HDMI-A-1/status"), "disconnected").unwrap();
        let sup = registered_with_card("embra.web=1", &idle);
        assert!(sup.kiosk && sup.services.iter().any(|s| s.def.name == "embra-kiosk"), "a card with a connector keeps the console");
        let _ = std::fs::remove_dir_all(&compute);
        let _ = std::fs::remove_dir_all(&idle);
    }

    /// The display console's record as the brain would read it.
    fn display_record(sup: &Supervisor) -> Option<(String, String)> {
        embra_boot::DisplayConsole::read_from(&sup.display_record).map(|r| (r.card, r.drawn))
    }

    fn kiosk_def(sup: &Supervisor) -> &ServiceDef {
        &sup.services.iter().find(|s| s.def.name == "embra-kiosk").expect("the kiosk").def
    }

    fn has_env(def: &ServiceDef, key: &str) -> bool {
        def.env.iter().any(|(k, _)| k == key)
    }

    /// A virtual machine's own card is asked what it offers, and the answer
    /// is on record beside how the console is drawn; a card that could not
    /// be asked, or that has no render node, is drawn in software; a
    /// machine's own card is not asked.
    #[cfg(unix)]
    #[test]
    fn a_virtual_machines_own_card_is_asked_what_it_offers_and_the_record_says_it() {
        let virtio = one_card("virtio", "virtio-pci");
        let sup = registered_with_card("embra.web=1", &virtio);
        // The stand-in's render node is a plain file, which refuses the
        // request: said as unknown, with the node and the reason.
        let offers = sup.kiosk_offers.clone().expect("a virtio-gpu is asked");
        assert!(offers.starts_with("unknown (the card could not be asked: renderD128: "), "{offers}");
        assert_eq!(embra_boot::DisplayConsole::read_from(&sup.display_record).and_then(|r| r.offers), Some(offers));
        assert_eq!(sup.kiosk_profile, Some(Profile::Software(Software::NotAsked)), "nothing is drawn through a card that could not be asked");
        assert_eq!(
            display_record(&sup),
            Some(("card0 (virtio-pci, 0000:c5:00.0)".to_string(), "drawn in software (the card could not be asked what it offers)".to_string()))
        );
        // Without a render node there is nothing to ask.
        std::fs::remove_dir_all(virtio.join("sys/devices/pci0000:00/0000:c5:00.0/drm")).unwrap();
        let sup = registered_with_card("embra.web=1", &virtio);
        assert_eq!(sup.kiosk_offers.as_deref(), Some("no 3D (the card has no render node)"));
        assert_eq!(sup.kiosk_profile, Some(Profile::Software(Software::NoThreeD)));
        let vmware = one_card("vmware", "vmwgfx");
        assert!(registered_with_card("embra.web=1", &vmware).kiosk_offers.is_some(), "VMware's SVGA is asked too");
        // A machine's own card is not asked: the record has no such line.
        let amd = one_card("amd-asked", "amdgpu");
        let sup = registered_with_card("embra.web=1", &amd);
        assert_eq!(sup.kiosk_offers, None);
        assert_eq!(embra_boot::DisplayConsole::read_from(&sup.display_record).map(|r| r.offers), Some(None));
        // No display console, nobody asked.
        assert_eq!(registered_with_card("embra.web=1 embra.kiosk=0", &virtio).kiosk_offers, None);
    }

    /// A virtual machine's own card that offers OpenGL is drawn through the
    /// host's GPU: cog's GLES renderer, Mesa's vendor and backend, neither
    /// software variable, and the record and the banner say Mesa's driver
    /// for it beside what the card offers. One that offers no 3D is drawn in
    /// software, with that reason on record. `embra.kioskgpu=off` draws in
    /// software whatever the card offers, and a console on the GPU that
    /// stops within its trial falls back as on any other card.
    #[cfg(unix)]
    #[test]
    fn a_virtual_machines_card_that_offers_opengl_is_drawn_through_the_hosts_gpu() {
        use embra_boot::virtual_gpu::{Kind, Offer};
        fn opengl(kind: Kind, node: &Path) -> std::io::Result<Offer> {
            assert!(node.ends_with("dev/dri/renderD128"), "{}", node.display());
            Ok(Offer { gl: true, vulkan: kind == Kind::VirtioGpu })
        }
        fn nothing(_: Kind, _: &Path) -> std::io::Result<Offer> {
            Ok(Offer::default())
        }
        let virtio = one_card("virtio-gl", "virtio-pci");
        let sup = registered_with_card_asking("embra.web=1", &virtio, opengl);
        assert_eq!(sup.kiosk_profile, Some(Profile::Gpu(Gl::Mesa("virgl"))));
        let record = embra_boot::DisplayConsole::read_from(&sup.display_record).expect("the record");
        assert_eq!(
            (record.card.as_str(), record.drawn.as_str(), record.offers.as_deref()),
            ("card0 (virtio-pci, 0000:c5:00.0)", "drawn on the GPU by Mesa's virgl", Some("OpenGL through virgl and Vulkan through Venus"))
        );
        assert!(banner_kiosk_line(sup.kiosk_card.as_ref(), sup.kiosk_profile).contains("card0 (virtio-pci, 0000:c5:00.0), drawn on the GPU by Mesa's virgl (embra.kioskgpu=off"));
        let def = kiosk_def(&sup);
        assert!(def.args.iter().any(|a| a == KIOSK_GPU_ARG), "{:?}", def.args);
        let env = |key: &str| def.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!((env("__EGL_VENDOR_LIBRARY_FILENAMES"), env("GBM_BACKEND")), (Some(MESA_EGL_VENDOR), Some("dri")));
        for (key, _) in KIOSK_SOFTWARE_ENV {
            assert!(!has_env(def, key), "{key} is the software path's");
        }

        // VMware's card with 3D on: Mesa's svga.
        let vmware = one_card("vmware-gl", "vmwgfx");
        let sup = registered_with_card_asking("embra.web=1", &vmware, opengl);
        assert_eq!(sup.kiosk_profile, Some(Profile::Gpu(Gl::Mesa("svga"))));
        assert_eq!(sup.kiosk_offers.as_deref(), Some("OpenGL and no Vulkan (3D acceleration is on for this virtual machine)"));

        // No 3D: software, with the reason, and the software path's environment.
        for (root, offers) in [(&virtio, "no 3D (the hypervisor gives this virtio-gpu no virgl)"), (&vmware, "no 3D (3D acceleration is off for this virtual machine)")] {
            let sup = registered_with_card_asking("embra.web=1", root, nothing);
            assert_eq!(sup.kiosk_profile, Some(Profile::Software(Software::NoThreeD)));
            let record = embra_boot::DisplayConsole::read_from(&sup.display_record).expect("the record");
            assert_eq!((record.drawn.as_str(), record.offers.as_deref()), ("drawn in software (the hypervisor gives this card no 3D)", Some(offers)));
            let def = kiosk_def(&sup);
            assert!(!def.args.iter().any(|a| a == KIOSK_GPU_ARG));
            for (key, value) in KIOSK_SOFTWARE_ENV {
                assert_eq!(def.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()), Some(value), "{key}");
            }
        }

        // The knob comes first, and the card's answer is on record all the same.
        let off = registered_with_card_asking("embra.web=1 embra.kioskgpu=off", &virtio, opengl);
        assert_eq!(off.kiosk_profile, Some(Profile::Software(Software::Asked)));
        assert_eq!(off.kiosk_offers.as_deref(), Some("OpenGL through virgl and Vulkan through Venus"));

        // A console on the host's GPU that stops within its trial is drawn in software for the boot.
        let mut sup = registered_with_card_asking("embra.web=1", &virtio, opengl);
        let index = sup.services.iter().position(|s| s.def.name == "embra-kiosk").expect("the kiosk");
        sup.kiosk_exited(index, Some(Duration::from_secs(3)));
        assert_eq!(sup.kiosk_profile, Some(Profile::Software(Software::FellBack)));
        assert!(!kiosk_def(&sup).args.iter().any(|a| a == KIOSK_GPU_ARG));
    }

    /// The GL a console on the GPU draws with is read from the launcher's
    /// log once its renderer has said it, and put on record; it is read
    /// once a run of the launcher, forgotten when that run ends, and never
    /// looked for under a console in software. The words looked for are the
    /// patch's and the image check's.
    #[cfg(unix)]
    #[test]
    fn the_gl_a_console_on_the_gpu_draws_with_is_read_from_its_launchers_log_and_put_on_record() {
        let amd = one_card("renderer", "amdgpu");
        let mut sup = registered_with_card("embra.web=1", &amd);
        sup.kiosk_log = amd.join("embra-kiosk.log");
        let renderer = |sup: &Supervisor| embra_boot::DisplayConsole::read_from(&sup.display_record).and_then(|r| r.renderer);
        // No log yet, then a log whose renderer has not spoken: nothing on record.
        sup.note_kiosk_renderer();
        assert_eq!((sup.kiosk_renderer.clone(), renderer(&sup)), (None, None));
        std::fs::write(&sup.kiosk_log, "(cog:412): Cog-Core-WARNING **: something else\n").unwrap();
        sup.note_kiosk_renderer();
        assert_eq!((sup.kiosk_renderer.clone(), renderer(&sup)), (None, None));
        // The renderer's line: on record, beside the card and the drawing.
        std::fs::write(&sup.kiosk_log, "(cog:412): Cog-DRM-Message: 19:20:16.512: drm: the GLES renderer draws with AMD Radeon Graphics (radeonsi, rembrandt) (AMD; OpenGL ES 3.2 Mesa 26.3.1)\nmore\n").unwrap();
        sup.note_kiosk_renderer();
        let said = "AMD Radeon Graphics (radeonsi, rembrandt) (AMD; OpenGL ES 3.2 Mesa 26.3.1)";
        assert_eq!(sup.kiosk_renderer.as_deref(), Some(said));
        assert_eq!(renderer(&sup).as_deref(), Some(said));
        assert_eq!(display_record(&sup), Some(("card0 (amdgpu, 0000:c5:00.0)".to_string(), "drawn on the GPU by Mesa's radeonsi".to_string())));
        // Read once a run: a log that says something else later changes nothing.
        std::fs::write(&sup.kiosk_log, "drm: the GLES renderer draws with llvmpipe (Mesa; OpenGL ES 3.2)\n").unwrap();
        sup.note_kiosk_renderer();
        assert_eq!(renderer(&sup).as_deref(), Some(said));
        // The launcher ended: the record loses the line, and the next run's is read.
        sup.forget_kiosk_renderer();
        assert_eq!((sup.kiosk_renderer.clone(), renderer(&sup)), (None, None));
        sup.note_kiosk_renderer();
        assert_eq!(renderer(&sup).as_deref(), Some("llvmpipe (Mesa; OpenGL ES 3.2)"));
        // A console in software is not looked at.
        let mut soft = registered_with_card("embra.web=1 embra.kioskgpu=off", &amd);
        soft.kiosk_log = amd.join("embra-kiosk.log");
        soft.note_kiosk_renderer();
        assert_eq!((soft.kiosk_renderer.clone(), renderer(&soft)), (None, None));
        // The log read is the one the launcher's output goes to, and the log of
        // the run before it is the name the brain's tools are refused.
        assert_eq!(service_log_path("embra-kiosk"), KIOSK_LOG);
        let mut kept = std::path::PathBuf::from(KIOSK_LOG).into_os_string();
        kept.push(".prev");
        assert!(embra_boot::web_token::left_by_the_display_console(Path::new(&kept)), "service_log keeps the run before under a name the tools are refused");
        // A log that cannot be read, one with the words and nothing after them, and one that says it twice: the later.
        assert_eq!(log_head(&amd.join("no-such.log")), None);
        assert_eq!(crate::display::renderer_said("drm: the GLES renderer draws with \n"), None);
        assert_eq!(crate::display::renderer_said("x: the GLES renderer draws with one (a; b)\ny\nx: the GLES renderer draws with two (c; d)\n").as_deref(), Some("two (c; d)"));
        // The check of the service is where a running launcher's log is read and an ended launcher's line forgotten.
        let source = include_str!("supervisor.rs");
        let check = source.split("pub async fn check_service").nth(1).and_then(|rest| rest.split("\n    fn ").next()).expect("check_service's body");
        assert!(check.contains("self.note_kiosk_renderer();") && check.contains("self.forget_kiosk_renderer();"), "check_service reads and forgets the renderer's line");
        // The words are the ones the patch says and the image check looks for.
        let tree = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let words = crate::display::RENDERER_WORDS;
        let patches = format!("{tree}/buildroot/patches/cog");
        let saying = std::fs::read_dir(&patches).unwrap().flatten().filter(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(&format!("+    g_message(\"drm: {words}%s (%s; %s)\"")))).count();
        assert_eq!(saying, 1, "one patch of the series says {words:?}");
        assert!(std::fs::read_to_string(format!("{tree}/scripts/lib/image-common.sh")).unwrap().contains(&format!("grep -a -q -F -- '{}' \"$drm\"", words.trim_end())), "the image check looks for the words");
        let _ = std::fs::remove_dir_all(&amd);
    }

    /// A card whose driver has a Mesa driver in the image is drawn with
    /// cog's GLES renderer on Mesa's own driver for it, neither software
    /// variable set; `embra.kioskgpu=off`, and a card without one, keep the
    /// software path. (Both images build the drivers.)
    #[cfg(unix)]
    #[test]
    fn a_card_with_a_mesa_driver_gets_the_gles_renderer_and_its_own_driver_and_the_knob_takes_it_back() {
        let amd = one_card("amd", "amdgpu");
        let sup = registered_with_card("embra.web=1", &amd);
        assert_eq!(sup.kiosk_profile, Some(Profile::Gpu(Gl::Mesa("radeonsi"))));
        assert_eq!(sup.kiosk_card.as_ref().map(|c| c.label()).as_deref(), Some("card0 (amdgpu, 0000:c5:00.0)"));
        // The record the brain reads says what the log line and the banner
        // say: the card, and how the console is drawn there.
        assert_eq!(display_record(&sup), Some(("card0 (amdgpu, 0000:c5:00.0)".to_string(), "drawn on the GPU by Mesa's radeonsi".to_string())));
        assert!(banner_kiosk_line(sup.kiosk_card.as_ref(), sup.kiosk_profile).contains("card0 (amdgpu, 0000:c5:00.0), drawn on the GPU by Mesa's radeonsi"));
        let def = kiosk_def(&sup);
        assert!(def.args.contains(&KIOSK_GPU_ARG.to_string()), "{:?}", def.args);
        for (key, _) in KIOSK_SOFTWARE_ENV {
            assert!(!has_env(def, key), "{key} set on the GPU profile");
        }
        let off = registered_with_card("embra.web=1 embra.kioskgpu=off", &amd);
        assert_eq!(off.kiosk_profile, Some(Profile::Software(Software::Asked)));
        assert_eq!(display_record(&off).map(|(_, drawn)| drawn).as_deref(), Some("drawn in software (embra.kioskgpu=off)"));
        let def = kiosk_def(&off);
        assert!(!def.args.contains(&KIOSK_GPU_ARG.to_string()));
        assert!(KIOSK_SOFTWARE_ENV.iter().all(|(key, _)| has_env(def, key)));
        let none = registered_with_card("embra.web=1 embra.kiosk=0", &amd);
        assert_eq!((none.kiosk_profile, display_record(&none)), (None, None), "no display console, no record");
        let bochs = one_card("bochs", "bochs-drm");
        let soft = registered_with_card("embra.web=1", &bochs);
        assert_eq!(soft.kiosk_profile, Some(Profile::Software(Software::NoDriver)));
        assert_eq!(display_record(&soft).map(|(_, drawn)| drawn).as_deref(), Some("drawn in software (no GPU driver for this card in the image)"));
        assert!(!kiosk_def(&soft).args.contains(&KIOSK_GPU_ARG.to_string()));
        let _ = std::fs::remove_dir_all(&amd);
        let _ = std::fs::remove_dir_all(&bochs);
    }

    /// A console on the GPU that stops within its trial is drawn in software
    /// from its next start, once; one that ran past the trial stays on the
    /// GPU; a console in software never moves.
    #[cfg(unix)]
    #[test]
    fn a_console_on_the_gpu_that_stops_within_its_trial_is_drawn_in_software_for_the_rest_of_the_boot() {
        let amd = one_card("trial", "amdgpu");
        let mut sup = registered_with_card("embra.web=1", &amd);
        let index = sup.services.iter().position(|s| s.def.name == "embra-kiosk").expect("the kiosk");
        sup.kiosk_exited(index, Some(GPU_TRIAL + Duration::from_secs(1)));
        assert_eq!(sup.kiosk_profile, Some(Profile::Gpu(Gl::Mesa("radeonsi"))), "past its trial: an ordinary exit");
        assert!(kiosk_def(&sup).args.contains(&KIOSK_GPU_ARG.to_string()));
        assert_eq!(display_record(&sup).map(|(_, drawn)| drawn).as_deref(), Some("drawn on the GPU by Mesa's radeonsi"));
        sup.kiosk_exited(index, Some(Duration::from_secs(5)));
        assert_eq!(sup.kiosk_profile, Some(Profile::Software(Software::FellBack)));
        assert_eq!(
            display_record(&sup).map(|(_, drawn)| drawn).as_deref(),
            Some("drawn in software for the rest of this boot (the console on the GPU stopped within 30 s)"),
            "the record follows the console to software"
        );
        let def = kiosk_def(&sup).clone();
        assert!(!def.args.contains(&KIOSK_GPU_ARG.to_string()));
        assert!(KIOSK_SOFTWARE_ENV.iter().all(|(key, value)| def.env.contains(&(key.to_string(), value.to_string()))));
        assert!(has_env(&def, KIOSK_URL_ENV), "the rest of the environment stays");
        sup.kiosk_exited(index, Some(Duration::from_secs(1)));
        assert_eq!((&kiosk_def(&sup).args, &kiosk_def(&sup).env), (&def.args, &def.env), "once a boot");
        let _ = std::fs::remove_dir_all(&amd);
    }

    /// Each profile names its EGL vendor and its GBM backend: NVIDIA's on
    /// NVIDIA's card, Mesa's on AMD's, and Mesa's with the software path once
    /// NVIDIA's console has fallen back, on the same nvidia-drm card. The
    /// files named are the ones the image is held to.
    #[cfg(unix)]
    #[test]
    fn each_profile_names_its_egl_vendor_and_gbm_backend_and_software_is_mesas_on_any_card() {
        let env_of = |def: &ServiceDef, key: &str| def.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        let rtx = one_card("rtx", "nvidia");
        let mut sup = registered_with_card("embra.web=1", &rtx);
        assert_eq!(sup.kiosk_profile, Some(Profile::Gpu(Gl::Nvidia)));
        let def = kiosk_def(&sup);
        assert!(def.args.contains(&KIOSK_GPU_ARG.to_string()));
        assert_eq!(env_of(def, "__EGL_VENDOR_LIBRARY_FILENAMES").as_deref(), Some(NVIDIA_EGL_VENDOR));
        assert_eq!(env_of(def, "GBM_BACKEND").as_deref(), Some("nvidia-drm"));
        assert!(KIOSK_SOFTWARE_ENV.iter().all(|(key, _)| !has_env(def, key)));
        let index = sup.services.iter().position(|s| s.def.name == "embra-kiosk").expect("the kiosk");
        sup.kiosk_exited(index, Some(Duration::from_secs(3)));
        let def = kiosk_def(&sup);
        assert_eq!(env_of(def, "__EGL_VENDOR_LIBRARY_FILENAMES").as_deref(), Some(MESA_EGL_VENDOR), "software is Mesa's on NVIDIA's card too");
        assert_eq!(env_of(def, "GBM_BACKEND").as_deref(), Some("dri"));
        assert!(KIOSK_SOFTWARE_ENV.iter().all(|(key, value)| env_of(def, key).as_deref() == Some(*value)));
        assert_eq!(def.env.iter().filter(|(k, _)| k == "GBM_BACKEND").count(), 1, "replaced, not added");
        let amd = one_card("amd-gl", "amdgpu");
        let def = kiosk_def(&registered_with_card("embra.web=1", &amd)).clone();
        assert_eq!(env_of(&def, "__EGL_VENDOR_LIBRARY_FILENAMES").as_deref(), Some(MESA_EGL_VENDOR));
        assert_eq!(env_of(&def, "GBM_BACKEND").as_deref(), Some("dri"));
        let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/lib/image-common.sh")).unwrap();
        for file in [MESA_EGL_VENDOR, NVIDIA_EGL_VENDOR, "/usr/lib/gbm/dri_gbm.so", "/usr/lib/gbm/nvidia-drm_gbm.so"] {
            assert!(script.contains(file.trim_start_matches('/')), "the image check does not hold the rootfs to {file}");
        }
        let _ = std::fs::remove_dir_all(&rtx);
        let _ = std::fs::remove_dir_all(&amd);
    }

    /// The banner names the card and how it is drawn, and on the GPU the
    /// knob that asks for software.
    #[test]
    fn the_banner_names_the_display_consoles_card_and_how_it_is_drawn() {
        let card = crate::display::Card { name: "card1".into(), driver: "amdgpu".into(), pci: Some("0000:c5:00.0".into()), listed: true, display: true, outputs: true };
        let gpu = banner_kiosk_line(Some(&card), Some(Profile::Gpu(Gl::Mesa("radeonsi"))));
        assert!(gpu.contains("card1 (amdgpu, 0000:c5:00.0)") && gpu.contains("radeonsi") && gpu.contains("embra.kioskgpu=off"), "{gpu}");
        let soft = banner_kiosk_line(Some(&card), Some(Profile::Software(Software::Asked)));
        assert!(soft.contains("in software (embra.kioskgpu=off)"), "{soft}");
        assert!(banner_kiosk_line(None, Some(Profile::Software(Software::NoDriver))).starts_with("Display console: a display,"));
    }

    /// A stand-in for the kernel's `/sys/class/drm`: a directory per
    /// connector with its `status` and its `modes`, beside the entries that
    /// are no connectors (`card0`, a render node, `version`). A plain
    /// directory answers no `detect`: the file keeps what was written.
    fn drm_tree(name: &str, connectors: &[(&str, &str, &[&str])]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("embrad-drm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["card0", "renderD128"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("version"), "drm 1.1.0 20060810\n").unwrap();
        for (connector, status, modes) in connectors {
            let dir = root.join(connector);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), format!("{status}\n")).unwrap();
            std::fs::write(dir.join("modes"), modes.iter().map(|m| format!("{m}\n")).collect::<String>()).unwrap();
        }
        root
    }

    fn status_of(root: &Path, connector: &str) -> String {
        std::fs::read_to_string(root.join(connector).join("status")).unwrap()
    }

    fn names(sup: &Supervisor) -> Vec<String> {
        sup.services.iter().map(|s| s.def.name.clone()).collect()
    }

    /// Under the web console, with a display and the launcher in the image,
    /// udevd and the kiosk follow embra-web, both inessential, and nothing
    /// else is inessential; without a display, with the knob off, in an
    /// image without the launcher, or on the serial TUI there is neither.
    #[test]
    fn the_display_console_is_registered_after_the_web_console_and_only_with_a_display() {
        let sup = registered("embra.web=1", true, true);
        let n = names(&sup);
        let web = n.iter().position(|x| x == "embra-web").expect("embra-web registered");
        assert_eq!(&n[web..], ["embra-web", "udevd", "embra-kiosk"]);
        assert!(sup.services[..=web].iter().all(|s| s.def.essential), "everything up to embra-web is essential");
        assert!(sup.services[web + 1..].iter().all(|s| !s.def.essential), "the display console is not");
        assert!(sup.kiosk);
        for (cmdline, display, launcher, why) in [
            ("embra.web=1", false, true, "no display"),
            ("embra.web=1 embra.kiosk=0", true, true, "the knob off"),
            ("embra.web=1", true, false, "no launcher in the image"),
            ("embra.tui=1", true, true, "the serial TUI"),
        ] {
            let sup = registered(cmdline, display, launcher);
            let n = names(&sup);
            assert!(!n.iter().any(|x| x == "udevd" || x == "embra-kiosk"), "{why}: {n:?}");
            assert!(!sup.kiosk, "{why}");
        }
    }

    /// The token reaches the kiosk through COG_URL with the kiosk flag, never
    /// through an argument; the web token's own variable and the Mesa switch
    /// that would break the nested display are absent; the software path is
    /// named.
    #[test]
    fn the_display_console_takes_the_console_url_from_its_environment_and_its_argv_carries_no_token() {
        let sup = registered("embra.web=1 embra.kbd=de", true, true);
        let token = sup.web_token.clone().expect("a token in web mode");
        let kiosk = sup.services.iter().find(|s| s.def.name == "embra-kiosk").expect("the kiosk");
        let env = |k: &str| kiosk.def.env.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        let url = env("COG_URL").expect("COG_URL");
        assert!(url.starts_with("https://127.0.0.1:3345/embraOS?token="), "{url}");
        assert!(url.contains(&format!("token={token}")) && url.ends_with("&kiosk=1"), "{url}");
        assert!(kiosk.def.args.iter().all(|a| !a.contains(&token)), "no token in argv: {:?}", kiosk.def.args);
        assert!(kiosk.def.args.contains(&"--platform=drm".to_string()));
        // A renderer that died is started again on the page the launcher was given.
        assert!(kiosk.def.args.contains(&"--webprocess-failure=restart-home".to_string()), "{:?}", kiosk.def.args);
        assert_eq!(kiosk.def.args.iter().filter(|a| a.starts_with("--webprocess-failure")).count(), 1);
        assert_eq!(env("EMBRA_WEB_TOKEN"), None);
        assert_eq!(env("LIBGL_ALWAYS_SOFTWARE"), None);
        assert_eq!(env("MESA_LOADER_DRIVER_OVERRIDE").as_deref(), Some("kms_swrast"));
        assert_eq!(env("GBM_ALWAYS_SOFTWARE").as_deref(), Some("1"));
        assert_eq!(env("XKB_DEFAULT_LAYOUT").as_deref(), Some("de"));
        assert_eq!(env("XDG_RUNTIME_DIR").as_deref(), Some("/run/user/0"));
    }

    /// 1920x1080 is asked for where every connected display lists it, and
    /// nothing is asked where one does not: cog takes the named mode or none.
    #[test]
    fn the_display_console_asks_for_1920x1080_only_where_every_connected_display_offers_it() {
        let d = |modes: &[&str]| modes.iter().map(|m| m.to_string()).collect::<Vec<_>>();
        let vm = d(&["1280x800", "1920x1080", "1024x768"]);
        let small = d(&["1024x768", "800x600"]);
        assert_eq!(kiosk_video_mode(None, std::slice::from_ref(&vm)), Some((1920, 1080)));
        assert_eq!(kiosk_video_mode(None, std::slice::from_ref(&small)), None, "a display without it keeps its own");
        assert_eq!(kiosk_video_mode(None, &[vm.clone(), small.clone()]), None, "one display without it is enough");
        assert_eq!(kiosk_video_mode(None, &[]), None, "no connected display read: cog decides");
        // the firmware's framebuffer lists the one mode GRUB asked the kernel for
        assert_eq!(kiosk_video_mode(None, &[d(&["1920x1080"])]), Some((1920, 1080)));
        assert_eq!(kiosk_video_mode(None, &[d(&["1920x1080i"])]), None, "an interlaced mode is another name");
    }

    #[test]
    fn embra_kioskmode_names_another_mode_or_the_displays_own() {
        let vm = vec![vec!["1280x800".to_string(), "1920x1080".to_string(), "1600x900".to_string()]];
        assert_eq!(kiosk_video_mode(Some(KioskMode::Size(1600, 900)), &vm), Some((1600, 900)));
        assert_eq!(kiosk_video_mode(Some(KioskMode::Size(2560, 1440)), &vm), None, "not offered: the display's own, never the default");
        assert_eq!(kiosk_video_mode(Some(KioskMode::Native), &vm), None);
    }

    /// The displays are the kernel's list: the connected connectors that
    /// name a mode, in name order; the width is the first mode's.
    #[test]
    fn the_connected_displays_and_their_modes_are_read_from_the_kernels_list() {
        let root = drm_tree("read", &[
            ("card0-HDMI-A-1", "disconnected", &[]),
            ("card0-Virtual-1", "connected", &["2560x1600", "1920x1080"]),
            ("card1-DP-1", "connected", &[]),
        ]);
        assert_eq!(connected_display_modes(&root), vec![vec!["2560x1600".to_string(), "1920x1080".to_string()]]);
        assert_eq!(display_width_px(&root), 2560);
        assert_eq!(connector_dirs(&root).len(), 3, "card0, the render node and version are no connectors");
        let nowhere = Path::new("/nonexistent/embrad-test/drm");
        assert!(connected_display_modes(nowhere).is_empty());
        assert_eq!(display_width_px(nowhere), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `detect` goes to every connector's `status` and to nothing else, and
    /// no file is created.
    #[test]
    fn a_detect_is_asked_of_every_connector_and_of_nothing_else() {
        let root = drm_tree("detect", &[
            ("card0-Virtual-1", "connected", &["1280x800"]),
            ("card0-HDMI-A-1", "disconnected", &[]),
        ]);
        std::fs::create_dir_all(root.join("card1-DP-2")).unwrap(); // a connector that went away: no status
        std::fs::write(root.join("card0/status"), "no connector\n").unwrap();
        redetect_displays(&root);
        assert_eq!(status_of(&root, "card0-Virtual-1"), "detect");
        assert_eq!(status_of(&root, "card0-HDMI-A-1"), "detect");
        assert_eq!(std::fs::read_to_string(root.join("card0-Virtual-1/modes")).unwrap(), "1280x800\n");
        assert!(!root.join("card1-DP-2/status").exists(), "no file is created");
        assert_eq!(status_of(&root, "card0"), "no connector\n", "the card itself is not written");
        assert!(!root.join("renderD128/status").exists());
        assert_eq!(std::fs::read_to_string(root.join("version")).unwrap(), "drm 1.1.0 20060810\n");
        redetect_displays(Path::new("/nonexistent/embrad-test/drm")); // nothing to ask
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The displays are detected again only when the mode asked for is not
    /// in the kernel's list (or the display's own mode is asked for, whose
    /// width sets the device scale), and never on a kernel line that forces
    /// a connector.
    #[test]
    fn the_displays_are_detected_again_only_when_the_mode_is_missing_and_no_connector_is_forced() {
        let mode = |sup: &Supervisor| {
            let kiosk = sup.services.iter().find(|s| s.def.name == "embra-kiosk").expect("the kiosk");
            kiosk.def.env.iter().find(|(k, _)| k == "COG_PLATFORM_DRM_VIDEO_MODE").map(|(_, v)| v.clone())
        };
        // listed: asked for, and nothing is written
        let listed = drm_tree("listed", &[("card0-Virtual-1", "connected", &["1280x800", "1920x1080"])]);
        let sup = registered_on("embra.web=1", true, true, &listed);
        assert_eq!(mode(&sup).as_deref(), Some("1920x1080"));
        assert_eq!(status_of(&listed, "card0-Virtual-1"), "connected\n");
        // missing: a detect is asked for (a plain directory answers none, so the mode stays missing)
        let cut = drm_tree("cut", &[("card0-Virtual-1", "connected", &["1280x800", "1024x768"])]);
        let sup = registered_on("embra.web=1", true, true, &cut);
        assert_eq!(mode(&sup), None);
        assert_eq!(status_of(&cut, "card0-Virtual-1"), "detect");
        // missing on a line that forces a connector: left as it is
        let forced = drm_tree("forced", &[("card0-Virtual-1", "connected", &["1280x800", "1024x768"])]);
        let sup = registered_on("embra.web=1 video=HDMI-A-1:D", true, true, &forced);
        assert_eq!(mode(&sup), None);
        assert_eq!(status_of(&forced, "card0-Virtual-1"), "connected\n");
        // the display's own mode by the knob: read afresh for the device scale
        let native = drm_tree("native", &[("card0-Virtual-1", "connected", &["1280x800", "1920x1080"])]);
        let sup = registered_on("embra.web=1 embra.kioskmode=native", true, true, &native);
        assert_eq!(mode(&sup), None);
        assert_eq!(status_of(&native, "card0-Virtual-1"), "detect");
        for root in [listed, cut, forced, native] {
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    /// The letters that force a connector (`e`, `D`, `d`) count after the
    /// connector's name and before the first comma; a name that carries
    /// them (`eDP-1`, `HDMI-A-1`) forces nothing.
    #[test]
    fn a_video_option_that_forces_a_connector_is_told_from_one_that_does_not() {
        let forces = |line: &str| video_option_forces_a_connector(Cmdline::parse(line).tokens());
        for line in [
            "video=HDMI-A-1:D",
            "video=eDP-1:d",
            "video=VGA-1:1024x768e",
            "video=1024x768e",
            "quiet video=DP-1:1920x1080@60e embra.web=1",
            "video=HDMI-A-1:e,rotate=180",
        ] {
            assert!(forces(line), "{line}");
        }
        for line in [
            "",
            "quiet embra.web=1",
            "video=efifb:1920x1080",
            "video=efifb:1920x1080 video=Virtual-1:1920x1080@60",
            "video=eDP-1:1920x1080",
            "video=DP-1:1280x720M@60,rotate=180",
        ] {
            assert!(!forces(line), "{line}");
        }
        // a firmware-framebuffer option with one of the letters: counted, the cautious side
        assert!(forces("video=efifb:mode=3"));
    }

    /// The page is drawn as WebKit draws it by default: the display console's
    /// environment carries no switch, and `embra.kioskpaint=cpu` asks WebKit
    /// for its CPU painting in the one boot that carries it.
    #[test]
    fn the_display_console_draws_as_webkit_does_by_default_unless_the_line_asks_for_the_cpu_painting() {
        let paint = |line: &str| {
            let sup = registered(line, true, true);
            let kiosk = sup.services.iter().find(|s| s.def.name == "embra-kiosk").expect("the kiosk");
            kiosk.def.env.iter().find(|(k, _)| k == "WEBKIT_SKIA_ENABLE_CPU_RENDERING").map(|(_, v)| v.clone())
        };
        assert_eq!(paint("embra.web=1"), None, "without the knob: WebKit's default, the variable is not there at all");
        assert_eq!(paint("embra.web=1 embra.kioskpaint=cpu").as_deref(), Some("1"));
        assert_eq!(paint("embra.web=1 embra.kioskpaint=gpu"), None);
        assert_eq!(paint("embra.web=1 embra.kioskpaint=fast"), None, "a word that is neither asks nothing");
        assert_eq!(paint("embra.web=1 embra.kioskpaint=gpu embra.kioskpaint=cpu").as_deref(), Some("1"), "the last occurrence");
        assert_eq!(paint("embra.web=1 embra.kioskpaint=cpu embra.kioskpaint=gpu"), None);
        // WebKit reads any value but "0" as the switch: the value given is "1".
        assert_eq!(KIOSK_CPU_PAINT_ENV, "WEBKIT_SKIA_ENABLE_CPU_RENDERING");
        // The other variables are the same either way.
        let names = |p| kiosk_env("t", None, None, p, Profile::Software(Software::NoDriver)).into_iter().map(|(k, _)| k).filter(|k| k != KIOSK_CPU_PAINT_ENV).collect::<Vec<_>>();
        assert_eq!(names(KioskPaint::Cpu), names(KioskPaint::Gpu));
    }

    /// The failure action embrad names is one the launcher of this tree
    /// knows: a patch of the series adds it, and the image build looks for
    /// it, and for the word of every other patch that leaves one, in what it
    /// built.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_failure_action_is_one_the_patched_launcher_knows_and_the_image_build_looks_for_it() {
        let _children = test_support::CHILDREN.blocking_lock();
        use std::process::Command;
        let tree = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let action = kiosk_args(1, Profile::Software(Software::NoDriver)).into_iter().find_map(|a| a.strip_prefix("--webprocess-failure=").map(str::to_string)).expect("a failure action");
        assert_eq!(action, KIOSK_FAILURE_ACTION);
        // The series: one patch adds the action to the launcher's table, and loads the launcher's page.
        let patches = format!("{tree}/buildroot/patches/cog");
        let series: Vec<String> = std::fs::read_dir(&patches).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".patch")).collect();
        let adding: Vec<&String> = series
            .iter()
            .filter(|n| std::fs::read_to_string(format!("{patches}/{n}")).unwrap().contains(&format!("+        {{\"{action}\", WEBPROCESS_FAIL_RESTART_HOME}},")))
            .collect();
        assert_eq!(adding.len(), 1, "one patch of the series adds the action {action}: {series:?}");
        let patch = std::fs::read_to_string(format!("{patches}/{}", adding[0])).unwrap();
        assert!(patch.contains("+        cog_web_view_connect_web_process_terminated_restart_handler_with_uri(web_view, 5, 1000, s_options.home_uri);"), "the action loads the launcher's own page");
        // And one patch makes the GLES renderer say which GL it draws with, in the words the image check looks for.
        let saying = series.iter().filter(|n| std::fs::read_to_string(format!("{patches}/{n}")).unwrap().contains("+    g_message(\"drm: the GLES renderer draws with %s (%s; %s)\"")).count();
        assert_eq!(saying, 1, "one patch of the series makes the GLES renderer say its GL: {series:?}");
        // The image check, on stand-ins for a built target directory.
        let common = format!("{tree}/scripts/lib/image-common.sh");
        let dir = std::env::temp_dir().join(format!("embrad-kiosk-launcher-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = |name: &str, cog: Option<&str>, core: &str, drm: &str| {
            let root = dir.join(name);
            let t = root.join("output/target");
            std::fs::create_dir_all(t.join("usr/bin")).unwrap();
            std::fs::create_dir_all(t.join("usr/lib/cog/modules")).unwrap();
            std::fs::create_dir_all(root.join("output/images")).unwrap();
            if let Some(cog) = cog {
                std::fs::write(t.join("usr/bin/cog"), cog).unwrap();
            }
            std::fs::write(t.join("usr/lib/libcogcore.so.9.2.8"), core).unwrap();
            std::fs::write(t.join("usr/lib/cog/modules/libcogplatform-drm.so"), drm).unwrap();
            std::fs::write(root.join("output/images/embraos.img"), b"the image this build wrote").unwrap();
            root
        };
        let check = |root: &std::path::Path| {
            let out = Command::new("bash")
                .args(["-c", r#"set -euo pipefail; BUILDROOT_DIR="$1"; source "$2"; assert_display_console_launcher "$BUILDROOT_DIR/output/target""#, "_"])
                .arg(root)
                .arg(&common)
                .output()
                .unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned(), root.join("output/images/embraos.img").exists())
        };
        let (cog, core) = (format!("\0error-page\0exit\0restart\0{action}\0"), "\0crashed\0exceeded the memory limit\0terminated by the API\0The launcher ends: its renderer cannot be started again\0");
        // What each patch leaves in the DRM platform, and what the build says of a launcher without it.
        let words = [
            ("Failed to initialize the hardware cursor; the pointer is drawn by the page", "drops the pointer on a card without a cursor plane"),
            ("init_drm: using %s, a card libdrm does not enumerate", "does not open a card that libdrm leaves out"),
            ("init_drm: no card has a display connected, using the first card", "does not look for the card that has a display"),
            ("a page flip was refused (%s): the mode was set again", "does not set the mode again after a refused commit"),
            ("%s: a shm buffer that is not 32-bit ARGB or XRGB is not drawn", "does not draw a web process's software frames"),
            ("init_drm: no encoder drives a CRTC; the connector's encoder %u with CRTC %u", "gives up on an output nothing has lit"),
            ("drm: the GLES renderer draws with %s (%s; %s)", "does not say which GL it draws with"),
        ];
        let platform = |without: Option<usize>| words.iter().enumerate().filter(|(i, _)| Some(*i) != without).map(|(_, (word, _))| format!("\0{word}\0")).collect::<String>();
        let drm = platform(None);
        let (ok, said, err, image) = check(&target("patched", Some(&cog), core, &drm));
        assert!(ok && image, "{err}");
        assert!(said.contains(&format!("the failure action {action}")), "{said}");
        // An image without the launcher has nothing to check.
        let (ok, said, err, image) = check(&target("none", None, "", ""));
        assert!(ok && image && said.is_empty(), "{said}{err}");
        let mut refused = vec![
            ("no-action".to_string(), "\0error-page\0exit\0restart\0".to_string(), core, drm.clone(), "does not know the failure action embrad starts it with (restart-home"),
            ("no-reason".to_string(), cog.clone(), "\0crashed\0", drm.clone(), "does not say why a renderer stopped"),
            ("no-end".to_string(), cog.clone(), "\0crashed\0exceeded the memory limit\0", drm.clone(), "does not end when its renderer cannot be started again"),
        ];
        refused.extend(words.iter().enumerate().map(|(i, (_, why))| (format!("no-word-{i}"), cog.clone(), core, platform(Some(i)), *why)));
        for (name, cog, core, drm, why) in refused {
            let (ok, _, err, image) = check(&target(&name, Some(&cog), core, &drm));
            assert!(!ok, "{name} passed");
            assert!(err.contains(why), "{name}: {err}");
            assert!(!image, "{name}: the image this build wrote is left");
        }
        // A launcher whose library is not there is refused in the same words, not by a listing that finds nothing.
        let bare = target("no-library", Some(&cog), core, &drm);
        std::fs::remove_file(bare.join("output/target/usr/lib/libcogcore.so.9.2.8")).unwrap();
        let (ok, _, err, _) = check(&bare);
        assert!(!ok && err.contains("does not say why a renderer stopped"), "{err}");
        // Each of those words is a patch's.
        for (word, _) in words {
            let adding = series.iter().filter(|n| std::fs::read_to_string(format!("{patches}/{n}")).unwrap().lines().any(|l| l.starts_with('+') && l.contains(word))).count();
            assert_eq!(adding, 1, "one patch of the series adds {word:?}: {series:?}");
        }
        // The check is part of the root filesystem's checks.
        let script = std::fs::read_to_string(&common).unwrap();
        assert!(script.contains("    assert_display_console_launcher \"$BUILDROOT_DIR/output/target\"\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A service's log is root's alone from the moment it is made: a log can
    /// carry what other users must not read (the display console's carries
    /// the web console's token). The native model's server's too, which
    /// embrad opens itself, and the display console's profile.
    #[test]
    fn a_services_log_is_roots_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("embrad-log-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("embra-kiosk.log");
        drop(service_log(&log).unwrap());
        assert_eq!(std::fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
        drop(service_log(&log).unwrap());
        assert_eq!(std::fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600, "the next run's");
        assert_eq!(std::fs::metadata(dir.join("embra-kiosk.log.prev")).unwrap().permissions().mode() & 0o777, 0o600, "the run before, kept");
        // The logs embrad opens by their path, each without following a
        // link: the model server's, which it makes; the same log cut back;
        // the swarm service's, opened again to append. A Wi-Fi card's
        // supplicant has its own, made as a service's is.
        let network = include_str!("net.rs");
        assert!(network.contains("crate::supervisor::new_log(&log_dir.join(format!(\"{card}.log\")))"), "a supplicant's log");
        assert!(!network.contains("File::create("), "and nothing of the network's is made another way");
        let keeper = include_str!("native_model.rs");
        assert!(keeper.contains("crate::supervisor::log_again().create(true).append(true).mode(0o600).open(&self.paths.log)"), "the model server's log");
        assert!(keeper.contains("crate::supervisor::log_again().read(true).append(true).open(log)"), "the log that is cut back");
        assert!(include_str!("swarm.rs").contains("crate::supervisor::log_again().append(true).open(&self.paths.log)"), "the swarm service's log");
        assert!(include_str!("supervisor.rs").contains("new_log(Path::new(\"/embra/ephemeral/embrad.log\"))"), "embrad's own");
        // The display console's profile, which holds what the page stored.
        prepare_kiosk_dirs_in(&dir.join("run-user"), &dir.join("kiosk"));
        for made in ["run-user", "kiosk"] {
            assert_eq!(std::fs::metadata(dir.join(made)).unwrap().permissions().mode() & 0o777, 0o700, "{made}");
        }
        assert!(dir.join("kiosk/data").is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// No program of the OS writes colour codes into its log, which is a
    /// file: `system_logs` matches the raw lines, so a filter on a field
    /// and its value found nothing in a coloured one, a code runs into the
    /// word behind it, and a third of what a member read of such a log was
    /// codes. The databases are the fork's and are told by their
    /// environment.
    #[test]
    fn no_program_of_the_os_writes_colour_codes_into_its_log() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut read = Vec::new();
        for entry in std::fs::read_dir(crates).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(code) = std::fs::read_to_string(entry.path().join("src/main.rs")) else { continue };
            let Some(at) = code.find("tracing_subscriber::fmt").filter(|_| name != "wardsondb") else { continue };
            let made = code[at..].split(".init()").next().unwrap_or_default();
            assert!(made.contains(".with_ansi(false)"), "{name}: {made}");
            read.push(name);
        }
        read.sort();
        assert_eq!(read, ["embra-apid", "embra-brain", "embra-console", "embra-qnmd", "embra-swarmd", "embra-trustd", "embra-web", "embrad"]);
    }

    /// A service that is started again keeps the log of the run before it,
    /// one run back, and starts its own from nothing.
    #[test]
    fn a_restarted_service_keeps_the_log_of_the_run_before() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("embrad-service-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("embra-kiosk.log");
        let prev = dir.join("embra-kiosk.log.prev");
        // The first start: nothing to keep.
        service_log(&log).unwrap().write_all(b"the first run\n").unwrap();
        assert!(!prev.exists());
        // The second: the first run's log is beside it, the new one is empty.
        let mut second = service_log(&log).unwrap();
        assert_eq!(std::fs::read(&prev).unwrap(), b"the first run\n");
        assert_eq!(std::fs::read(&log).unwrap(), b"");
        second.write_all(b"the second run\n").unwrap();
        // The third: one run back and no further.
        drop(service_log(&log).unwrap());
        assert_eq!(std::fs::read(&prev).unwrap(), b"the second run\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        // A log is written at its end: one that was cut back under the
        // service goes on after what is kept, with no hole before it.
        let mut running = service_log(&log).unwrap();
        running.write_all(b"written before the cut\n").unwrap();
        std::fs::write(&log, "what is kept\n").unwrap();
        running.write_all(b"written after it\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "what is kept\nwritten after it\n");
        // A directory that is not there fails as before, at the create.
        assert!(service_log(&dir.join("absent/embra-web.log")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A log is made new at its place and never opened through what is
    /// there. A link that was left at a log's name (the moment after the
    /// log of the run before is moved aside, by a program of another user
    /// where it could write the directory) named the file the service's
    /// output then went into, cut to nothing first. The link is removed,
    /// the file it named keeps its bytes, and the log is a file of its own.
    /// A log that is there is opened again without following a link.
    #[test]
    fn a_log_is_made_new_and_never_through_a_link_left_at_its_name() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("embrad-log-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (victim, log) = (dir.join("soul.sha256"), dir.join("embra-brain.log"));
        std::fs::write(&victim, "the seal\n").unwrap();
        std::os::unix::fs::symlink(&victim, &log).unwrap();
        // The link is no log of a run before: it cannot be kept, and is not followed.
        let mut made = new_log(&log).unwrap();
        made.write_all(b"the run's first line\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "the seal\n", "the file the link named is untouched");
        assert!(std::fs::symlink_metadata(&log).unwrap().file_type().is_file());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "the run's first line\n");

        // Opened again by its path: a link put in its place meanwhile is refused.
        assert!(log_again().append(true).open(&log).is_ok());
        std::fs::remove_file(&log).unwrap();
        std::os::unix::fs::symlink(&victim, &log).unwrap();
        assert!(log_again().append(true).open(&log).is_err(), "no log is opened through a link");
        assert!(log_again().create(true).append(true).open(&log).is_err(), "nor made through one");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "the seal\n");

        // And a service's start goes through both: the link is moved aside as the run before, and the log is new.
        drop(service_log(&log).unwrap());
        assert!(std::fs::symlink_metadata(&log).unwrap().file_type().is_file());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "the seal\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// cog is named a mode only when the display console asks for one, and
    /// the scale follows the mode in use.
    #[test]
    fn the_display_console_names_its_video_mode_to_cog_only_when_it_asks_for_one() {
        let env = |mode| kiosk_env("t", None, mode, KioskPaint::Cpu, Profile::Software(Software::NoDriver)).into_iter().find(|(k, _)| k == "COG_PLATFORM_DRM_VIDEO_MODE").map(|(_, v)| v);
        assert_eq!(env(Some((1920, 1080))).as_deref(), Some("1920x1080"));
        assert_eq!(env(None), None);
        assert_eq!(DEFAULT_KIOSK_MODE, (1920, 1080));
    }

    #[test]
    fn the_device_scale_is_two_from_2560_pixels() {
        assert_eq!(device_scale(0), 1);
        assert_eq!(device_scale(1024), 1);
        assert_eq!(device_scale(1920), 1);
        assert_eq!(device_scale(2559), 1);
        assert_eq!(device_scale(2560), 2);
        assert_eq!(device_scale(3840), 2);
    }

    /// An inessential service that exits at once is logged and the boot
    /// goes on; an essential one that does is the boot's error.
    #[tokio::test]
    async fn a_failing_display_console_never_halts_the_boot() {
        let _children = test_support::CHILDREN.lock().await;
        let def = |name: &str, script: &str, essential: bool| ServiceDef {
            name: name.into(),
            binary: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: vec![],
            health_check: HealthCheck::ProcessAlive,
            restart_policy: RestartPolicy::default(),
            essential,
        };
        // The services' tokens in a directory of the test's own.
        let trust = std::env::temp_dir().join(format!("embrad-display-console-trust-{}", std::process::id()));
        let mut sup = Supervisor::new();
        sup.trust_dir = trust.clone();
        sup.add_service(def("stays", "sleep 30", true));
        sup.add_service(def("embra-kiosk", "exit 1", false));
        assert!(sup.start_all().await.is_ok(), "the boot continues past the inessential failure");
        assert!(matches!(sup.services[1].status, ServiceStatus::Failed(_)));
        assert_eq!(sup.services[0].status, ServiceStatus::Running);
        sup.stop_all().await;

        let mut sup = Supervisor::new();
        sup.trust_dir = trust.clone();
        sup.add_service(def("essential", "exit 1", true));
        assert!(sup.start_all().await.is_err(), "an essential failure is the boot's error");
        let _ = std::fs::remove_dir_all(&trust);
    }

    /// No service starts before every service's token is written: where
    /// they cannot be, the boot stops there and names the directory.
    #[tokio::test]
    async fn no_service_starts_before_the_services_tokens_are_written() {
        let _children = test_support::CHILDREN.lock().await;
        let marker = std::env::temp_dir().join(format!("embrad-before-tokens-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let mut sup = Supervisor::new();
        sup.add_service(ServiceDef {
            name: "first".into(),
            binary: "/bin/sh".into(),
            args: vec!["-c".into(), format!("touch {}; sleep 30", marker.display())],
            env: vec![],
            health_check: HealthCheck::ProcessAlive,
            restart_policy: RestartPolicy::default(),
            essential: true,
        });
        let refused = sup.start_all().await.expect_err("the test build's directory can hold nothing");
        assert!(refused.to_string().contains("tokens for embra-trustd could not be written in /dev/null/embrad-test-trust"), "{refused}");
        assert!(!marker.exists() && sup.services[0].child.is_none(), "no service was started");
    }
}
