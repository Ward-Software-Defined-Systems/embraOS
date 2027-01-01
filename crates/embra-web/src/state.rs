//! Shared axum application state.

use std::sync::{Arc, Mutex};

use crate::activity_feed::ActivityFeed;
use crate::arbiter::Arbiter;
use crate::metrics::CpuSnapshot;
use crate::pty_bridge::PtyBridge;
use crate::tool_feed::ToolFeed;

/// The web console's two doors, each a listener of its own on every
/// interface: the console, and the swarm page (embraOS-Epoch-Swarm,
/// experimental). The console's door is why embra-web runs; the swarm
/// page's is kept as well as it can be, and says here whether it is open.
#[derive(Clone)]
pub struct Doors {
    pub console: u16,
    pub swarm: u16,
    swarm_open: Arc<std::sync::atomic::AtomicBool>,
}

impl Doors {
    pub fn new(console: u16, swarm: u16) -> Self {
        Doors { console, swarm, swarm_open: Arc::default() }
    }

    pub(crate) fn set_swarm_open(&self, open: bool) {
        self.swarm_open.store(open, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the swarm page's door is bound and serving.
    pub fn swarm_open(&self) -> bool {
        self.swarm_open.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[derive(Clone)]
pub struct AppState {
    pub bridge: PtyBridge,
    pub arbiter: Arbiter,
    /// Previous /proc/stat snapshot for CPU% delta. `None` until first poll
    /// — handler returns `cpu_pct: null` then. `std::sync::Mutex` is safe:
    /// the critical section is parse+swap, never spans `.await`.
    pub cpu_snap: Arc<Mutex<Option<CpuSnapshot>>>,
    /// The gateway (apid), reached over TLS under its own name as the web
    /// console itself (`gateway.rs`). Each `/ws/chat` connection opens its
    /// own channel to it — see `ws_chat::handle_chat_socket`.
    ///
    /// apid is embra-web's only door to the brain: chat, sessions, stop,
    /// media, the version and the brain's status all go through it. The
    /// status pills look at other services directly, to see whether they
    /// are up, and ask nothing of them.
    pub gateway: crate::gateway::Gateway,
    /// The brain's activity feed, subscribed once through apid and fanned
    /// out to every `/ws/activity` socket (`activity_feed.rs`).
    pub activity: ActivityFeed,
    /// The brain's tool-call feed, subscribed once through apid, kept as a
    /// bounded backlog and fanned out to every `/ws/tools` socket
    /// (`tool_feed.rs`).
    pub tools: ToolFeed,
    /// The GPUs' last readings (`gpu_meter.rs`), sampled every five
    /// seconds: `system.gpus` of `/api/status`. None in a test.
    pub gpus: crate::gpu_meter::GpuMeter,
    /// The access token (`access.rs`): every request on `:3345`
    /// carries it, in the query once and in a cookie after.
    pub token: Arc<str>,
    /// Where the OS keeps its backups (`backups.rs`): `/embra/data/backups`
    /// in the OS, a temporary directory in a test.
    pub backups_root: Arc<std::path::Path>,
    /// The OS's updater, which an uploaded backup is handed to
    /// (`backups.rs`): `/usr/bin/embra-update` in the OS, a stand-in in a
    /// test.
    pub updater: Arc<std::path::Path>,
    /// Held by the one backup upload that runs: a second one is told so,
    /// and two never take DATA's room between them.
    pub backup_upload: Arc<tokio::sync::Mutex<()>>,
    /// Where the OS keeps the native models' files (`models.rs`,
    /// experimental): `/embra/data/models` in the OS, a temporary directory
    /// in a test.
    pub models_root: Arc<std::path::Path>,
    /// Where the OS keeps the operator's acceptances of the terms a native
    /// model comes with (`models.rs`): on STATE in the OS, a directory with
    /// no record in a test.
    pub model_terms: Arc<std::path::Path>,
    /// Held by the one model upload that runs.
    pub model_upload: Arc<tokio::sync::Mutex<()>>,
    /// The trust service, over TLS: `GET /api/ca.crt` asks it for the CA
    /// certificate (`ca.rs`). Nothing listens there in a test.
    pub trust: crate::tls::TrustLink,
    /// The file that names the machine's theme (`embra_tools_core::theme`).
    pub theme_file: Arc<std::path::Path>,
    /// The file that names the machine's font and size
    /// (`embra_tools_core::font`).
    pub font_file: Arc<std::path::Path>,
    /// The console login (`login.rs`): the record and the lock stamp it
    /// reads, its sessions and the wrong answers it counts.
    pub login: crate::login::Gate,
    /// The two doors' ports, and whether the swarm page's is open.
    pub doors: Doors,
    /// embrad's record of the swarm service (`embra_boot::swarm`), read at
    /// each status poll for the service's pill. No file in a test.
    pub swarm_status: Arc<std::path::Path>,
    /// embrad's record of the swarm's ledger database
    /// (`embra_boot::swarm::LEDGER_STATUS_PATH`), read at each status poll
    /// for its pill. No file in a test.
    pub ledger_status: Arc<std::path::Path>,
    /// embrad's record of mDNS's responder (`embra_boot::mdns`,
    /// experimental), read at each status poll for its pill and by
    /// `/api/console-url` for the URL at the machine's name under `.local`.
    /// No file in a test.
    pub mdns_status: Arc<std::path::Path>,
    /// The swarm service's watch stream, subscribed once on loopback,
    /// folded and fanned out to every `/ws/swarm` socket
    /// (`swarm_feed.rs`). The one feed that does not come through apid:
    /// the service is no part of the brain, and what the operator asks of
    /// the swarm still goes to the brain (`swarm_control.rs`).
    pub swarm: crate::swarm_feed::SwarmFeed,
    /// Held by the one request of the swarm page's that is carried out.
    pub swarm_control: Arc<tokio::sync::Mutex<()>>,
    /// `embra-qnmd`'s loopback address and machine CA certificate path,
    /// probed over verified TLS for the `embra-qnmd` status pill.
    pub qnm_addr: std::net::SocketAddr,
    pub qnm_ca: Arc<std::path::Path>,
}

impl AppState {
    /// A theme file of a test's own, in a directory nothing else writes.
    #[cfg(test)]
    pub(crate) fn scratch_theme_file() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("embra-web-theme-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir.join("theme")
    }

    /// A state with no console, no feed subscriptions and an apid nothing
    /// listens on (`127.0.0.1:1`), for a handler test. The PTY bridge's
    /// input queue comes with it, so a test can read what reached the PTY.
    #[cfg(test)]
    pub(crate) fn stub() -> (Self, tokio::sync::mpsc::Receiver<Vec<u8>>) {
        let (bridge, input_rx) = PtyBridge::stub();
        // The theme's and the font's files, in one directory of the test's own.
        let theme_file = Self::scratch_theme_file();
        let state = AppState {
            bridge,
            arbiter: Arbiter::new(),
            cpu_snap: Arc::new(Mutex::new(None)),
            // A certificate of a test CA, and nothing listening: every call
            // to the gateway fails as one to an apid that is away does.
            gateway: {
                use embra_common::tls::test_support::{TestCa, Usage};
                let ca = TestCa::new();
                let config = embra_common::tls::client_config(&ca.authority(), Some(&ca.service("embra-web", Usage::Client)), embra_common::tls::ALPN_H2).unwrap();
                crate::gateway::Gateway::with("127.0.0.1:1".parse().unwrap(), config)
            },
            activity: ActivityFeed::new(),
            tools: ToolFeed::new(),
            gpus: crate::gpu_meter::GpuMeter::default(),
            token: Arc::from("0123456789abcdef0123456789abcdef"),
            backups_root: Arc::from(std::env::temp_dir().as_path()),
            updater: Arc::from(std::path::Path::new("/nonexistent/embra-update")),
            backup_upload: Arc::new(tokio::sync::Mutex::new(())),
            models_root: Arc::from(std::env::temp_dir().as_path()),
            model_terms: Arc::from(std::path::Path::new("/nonexistent/embra-web-model-terms")),
            model_upload: Arc::new(tokio::sync::Mutex::new(())),
            trust: crate::tls::TrustLink::at("127.0.0.1:1".parse().unwrap()),
            font_file: Arc::from(theme_file.with_file_name("font").as_path()),
            // No record in the test's directory: no passphrase, every request
            // passes. A test of the login writes one there.
            login: crate::login::Gate::new(theme_file.with_file_name("console-login"), theme_file.with_file_name("console-lock")),
            theme_file: Arc::from(theme_file.as_path()),
            doors: Doors::new(embra_boot::web::CONSOLE_PORT, embra_boot::web::SWARM_PORT),
            swarm_status: Arc::from(theme_file.with_file_name("swarm-status").as_path()),
            ledger_status: Arc::from(theme_file.with_file_name("ledger-status").as_path()),
            mdns_status: Arc::from(theme_file.with_file_name("mdns-status").as_path()),
            swarm: crate::swarm_feed::SwarmFeed::new(crate::swarm_bridge::Here::default),
            swarm_control: Arc::new(tokio::sync::Mutex::new(())),
            qnm_addr: "127.0.0.1:1".parse().unwrap(),
            qnm_ca: Arc::from(theme_file.with_file_name("qnm-ca.crt").as_path()),
        };
        (state, input_rx)
    }
}
