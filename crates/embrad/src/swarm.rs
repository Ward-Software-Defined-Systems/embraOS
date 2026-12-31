//! The swarm service's keeper (embraOS-Epoch-Swarm, experimental).
//!
//! The swarm service (`embra-swarmd`) is the one program of the OS that
//! talks to other embraOS instances, and the one that answers for mDNS
//! (experimental). It runs while the operator switched the swarm on, or
//! mDNS: the brain writes the swarm's setting on STATE
//! (`embra_boot::swarm::SETTINGS_PATH`) and mDNS's line in the network's
//! settings (`embra_boot::net_settings`, `mdns=on`), and this keeper
//! follows both at every tick of the reconcile loop. It tells the service
//! which (`--swarm on|off`, and while mDNS is on the name the machine
//! answers to), and starts it again when either switch changes or the
//! name does. With both off there is no process and no socket.
//!
//! Like the model server's keeper it never waits: one tick starts the
//! program, a later one finds it answering. It compares the settings'
//! content, never the files' times. The service is no service of the
//! supervisor's list and never a reason to halt: three exits before it
//! answered leave it alone until a setting changes.
//!
//! Two records come of it: the swarm's (`embra_boot::swarm::STATUS_PATH`),
//! which says the swarm's state alone, and so says off while the service
//! runs for mDNS alone; and mDNS's (`embra_boot::mdns::STATUS_PATH`), which
//! says what the service's health check says of its responder.
//!
//! The program is started in one place ([`swarm_program`]): without an
//! environment, under a user and a group of its own
//! (`embra_boot::swarm::SERVICE_ID`), and unable to gain a privilege it
//! was not started with. It listens to other machines, and it holds an
//! epoch's key in memory: nothing else of the OS runs under that id but
//! the ledger's database, started the same way, so no other process that
//! is not root's can signal or trace it.

use embra_boot::swarm::{self, ServiceState, Status, Switch};
use embra_boot::{mdns, names, net_settings, web};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// How long one look waits for the service's port.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// How often the service may end before it answered.
const UNREADY_EXITS_MAX: u32 = 3;
/// How long the making of what the ledger's database is started with may
/// take: its key, and two certificates the trust service mints.
const LEDGER_FILES_WITHIN: Duration = Duration::from_secs(15);

const SWITCHED_OFF: &str = "the swarm is switched off on the kernel line (embra.swarm=0)";
const MDNS_SWITCHED_OFF: &str = "the swarm service, which answers for mDNS, is switched off on the kernel line (embra.swarm=0)";
const BEFORE_THE_SERVICES: &str = "it is started once the services run";

/// Where the keeper reads and writes; a test passes its own.
#[derive(Clone, Debug)]
pub(crate) struct Paths {
    pub settings: PathBuf,
    pub status: PathBuf,
    pub log: PathBuf,
    pub program: PathBuf,
    /// The service's directory on DATA: made before a start, and the
    /// service's own.
    pub data_dir: PathBuf,
    /// The user and the group the service runs as ([`service_id`]); `None`
    /// leaves it embrad's own.
    pub id: Option<u32>,
    /// The loopback port the service answers the brain on, and the keeper
    /// asks.
    pub port: u16,
    /// The network's settings: mDNS's switch and the machine's name.
    pub network: PathBuf,
    /// Where the trust service records its CA key's fingerprint, which
    /// names a machine nobody named (`names::local_name`).
    pub pki: PathBuf,
    /// mDNS's record.
    pub mdns_status: PathBuf,
    /// The copy of the machine's CA certificate the service's loopback is
    /// verified under (`embra_common::tls::CA_PATH`), and the ledger's
    /// database's API.
    pub ca: PathBuf,
    /// The ledger's database, which runs beside the service while the
    /// swarm is on.
    pub ledger: LedgerPaths,
    /// The image's release stamp, whose build the service is told
    /// (`embra_boot::release`).
    pub release: PathBuf,
}

/// The ledger's database (`embra_boot::swarm::LEDGER_*`): the second
/// instance of the database's program, the swarm's own, started as the
/// service's user.
#[derive(Clone, Debug)]
pub(crate) struct LedgerPaths {
    pub program: PathBuf,
    /// Its directory on DATA: made before a start, and its own.
    pub data_dir: PathBuf,
    pub log: PathBuf,
    /// What the keeper made of it, for the brain.
    pub status: PathBuf,
    /// Its API key and its certificates, made before each start.
    pub files: crate::credentials::LedgerFiles,
    /// Its API on loopback, and the port it serves the other members'
    /// databases on.
    pub port: u16,
    pub replication_port: u16,
    /// The engine the image was built with.
    pub engine: &'static str,
    /// The tokens' directory and the trust service: what its certificates
    /// are asked with, and of whom.
    pub trust_dir: PathBuf,
    pub trust: std::net::SocketAddr,
}

impl Paths {
    pub(crate) fn os() -> Self {
        Paths {
            settings: PathBuf::from(swarm::SETTINGS_PATH),
            status: PathBuf::from(swarm::STATUS_PATH),
            log: PathBuf::from(swarm::LOG_PATH),
            program: PathBuf::from(swarm::PROGRAM),
            data_dir: PathBuf::from(swarm::DATA_DIR),
            id: service_id(),
            port: swarm::LOOPBACK_PORT,
            network: PathBuf::from(net_settings::SETTINGS_PATH),
            pki: PathBuf::from(names::PKI_DIR),
            mdns_status: PathBuf::from(mdns::STATUS_PATH),
            ca: PathBuf::from(embra_common::tls::CA_PATH),
            ledger: LedgerPaths {
                program: PathBuf::from(swarm::LEDGER_PROGRAM),
                data_dir: PathBuf::from(swarm::LEDGER_DATA_DIR),
                log: PathBuf::from(swarm::LEDGER_LOG_PATH),
                status: PathBuf::from(swarm::LEDGER_STATUS_PATH),
                files: crate::credentials::LedgerFiles::os(),
                port: swarm::LEDGER_PORT,
                replication_port: swarm::LEDGER_REPLICATION_PORT,
                engine: crate::supervisor::storage_engine(),
                trust_dir: PathBuf::from(embra_common::tls::TOKENS_DIR),
                trust: embra_common::tls::TRUST_ADDRESS,
            },
            release: PathBuf::from(embra_boot::release::PATH),
        }
    }
}

/// The user and the group embrad starts the service as: the service's own
/// where embrad is root, as PID 1 is. Any other embrad (a development
/// host's, a test's) has no user to give but its own.
pub(crate) fn service_id() -> Option<u32> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    (unsafe { libc::geteuid() } == 0).then_some(swarm::SERVICE_ID)
}

/// What the service is told: its gRPC on loopback alone, the contract's
/// ports for the bus and the links, trustd beside it, its directory,
/// whether the swarm is on, and while mDNS is on the name the machine
/// answers to, mDNS's port and the consoles it announces: the web console,
/// and its swarm page while the swarm is on. While the swarm is on it is
/// told the image's build, from the release stamp (`--build`): an epoch's
/// machines all run one build, and a service told none forms, joins and
/// takes up no epoch. The links are a listener of
/// the OS that other machines call, beside the web console and the ledger's
/// database's replication port; the service binds them on every interface
/// itself.
pub(crate) fn swarm_args(paths: &Paths, swarm: bool, local: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--grpc".to_string(),
        format!("127.0.0.1:{}", paths.port),
        "--link-port".to_string(),
        swarm::LINK_PORT.to_string(),
        "--bus-port".to_string(),
        swarm::BUS_PORT.to_string(),
        "--trust-addr".to_string(),
        embra_common::tls::TRUST_ADDRESS.to_string(),
        "--data-dir".to_string(),
        paths.data_dir.display().to_string(),
        "--swarm".to_string(),
        if swarm { "on" } else { "off" }.to_string(),
    ];
    if let Some(name) = local {
        let mut consoles = format!("console:{}:{}", web::CONSOLE_PORT, web::CONSOLE_PATH);
        if swarm {
            consoles.push_str(&format!(",swarm page:{}:{}", web::SWARM_PORT, web::SWARM_PATH));
        }
        args.extend(["--mdns-name".to_string(), name.to_string(), "--mdns-port".to_string(), mdns::PORT.to_string(), "--consoles".to_string(), consoles]);
    }
    if swarm {
        args.extend(ledger_flags(&paths.ledger));
        if let Ok(release) = embra_boot::Release::read_from(&paths.release) {
            args.extend(["--build".to_string(), release.swarm_build()]);
        }
    }
    args
}

/// What the service is told of the ledger's database while the swarm is
/// on: that one runs beside it, where its API is on loopback, the key it
/// is asked with, and the port every member's is read at. The service asks
/// the database at each look, so it is told so whether the database
/// answers yet or not.
pub(crate) fn ledger_flags(ledger: &LedgerPaths) -> Vec<String> {
    vec![
        "--ledger".to_string(),
        "on".to_string(),
        "--ledger-addr".to_string(),
        format!("127.0.0.1:{}", ledger.port),
        "--ledger-key-file".to_string(),
        ledger.files.api_key.display().to_string(),
        "--ledger-replication-port".to_string(),
        ledger.replication_port.to_string(),
    ]
}

/// The address the ledger's database's replication port is bound to: every
/// interface, of both families where the kernel has IPv6 and of IPv4 where
/// it has none.
fn replication_bind() -> &'static str {
    if Path::new("/proc/net/if_inet6").exists() { "::" } else { "0.0.0.0" }
}

/// What the ledger's database is told: the image's engine, its API on
/// loopback alone over TLS with a key on every request, its directory, its
/// replication port on every interface, and its files by their paths. The
/// certificate its API shows is the one its replication port shows; its
/// pullers show the client's. What it says goes to the log embrad opened
/// for it: the log file of its own is the null device. The flags are the
/// fork's (`crates/wardsondb/API.md`).
pub(crate) fn ledger_args(ledger: &LedgerPaths, bind: &str) -> Vec<String> {
    let files = &ledger.files;
    let at = |path: &Path| path.display().to_string();
    [
        ("--storage-engine", ledger.engine.to_string()),
        ("--bind", "127.0.0.1".to_string()),
        ("--port", ledger.port.to_string()),
        ("--data-dir", at(&ledger.data_dir)),
        ("--log-file", "/dev/null".to_string()),
        ("--tls-cert", at(&files.cert)),
        ("--tls-key", at(&files.cert_key)),
        ("--api-key-file", at(&files.api_key)),
        ("--replication-bind", bind.to_string()),
        ("--replication-port", ledger.replication_port.to_string()),
        ("--replication-cert", at(&files.cert)),
        ("--replication-key", at(&files.cert_key)),
        ("--replication-client-cert", at(&files.client_cert)),
        ("--replication-client-key", at(&files.client_cert_key)),
    ]
    .into_iter()
    .flat_map(|(flag, value)| [flag.to_string(), value])
    .chain(["--tls".to_string(), "--replication".to_string()])
    .chain(crate::supervisor::database_options())
    .collect()
}

/// A directory on DATA that is a service's own and nobody else's to read:
/// this one directory is made, never one above it (DATA is there, and a
/// directory above made here would be closed to the service that has to
/// pass it), and what is there by that name is a directory itself (a link
/// would hand the service whatever it leads to).
fn own_directory(dir: &Path, id: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::other("it is no directory"));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    match id {
        Some(id) => std::os::unix::fs::chown(dir, Some(id), Some(id)),
        None => Ok(()),
    }
}

/// The service's program: without an environment, with none of embrad's
/// descriptors, as the service's own user and group where embrad is root
/// ([`service_id`]), and with `no_new_privs` set, so that nothing it
/// executes gains a privilege through a set-user-id file.
fn swarm_program(program: &Path, id: Option<u32>) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    embra_boot::exec::stdio_alone(command.as_std_mut());
    if let Some(id) = id {
        // std drops root's supplementary groups with the user.
        command.uid(id).gid(id);
    }
    // SAFETY: the closure runs in the child between the fork and the exec
    // and makes one system call, prctl, which is async-signal-safe; it
    // allocates nothing and takes no lock.
    unsafe {
        command.pre_exec(|| {
            let (set, none): (libc::c_ulong, libc::c_ulong) = (1, 0);
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, set, none, none, none) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

struct Service {
    child: Child,
    /// It answered on its port once.
    ready: bool,
}

/// What the settings said at a tick: the swarm's switch, and mDNS's with
/// the name it answers to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Followed {
    swarm: Swarm,
    mdns: Mdns,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Swarm {
    Refused(String),
    Off,
    On,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mdns {
    Off,
    /// On, for a machine nobody named whose CA key's fingerprint is not
    /// recorded: there is no name to answer to.
    Nameless,
    On(String),
}

impl Followed {
    /// The name mDNS answers to, while it is on and has one.
    fn local(&self) -> Option<&str> {
        match &self.mdns {
            Mdns::On(name) => Some(name),
            Mdns::Off | Mdns::Nameless => None,
        }
    }

    /// Whether the service runs: for the swarm, for mDNS, or for both.
    fn runs(&self) -> bool {
        self.swarm == Swarm::On || self.local().is_some()
    }
}

fn swarm_refused(reason: &str) -> Status {
    Status::because(ServiceState::Unavailable, format!("the setting was not taken ({reason})"))
}

/// mDNS's record.
fn mdns_record(state: mdns::State, name: Option<&str>, reason: Option<String>) -> mdns::Status {
    mdns::Status { state, name: name.map(str::to_string), reason }
}

/// The details of the service's health check; `None` without an answer
/// within one look's bound. Over TLS, the service's own name verified
/// under the copy of the machine's CA (`ca`); embrad shows no certificate,
/// and the service answers a caller without one its health alone.
async fn health_details(port: u16, ca: &Path) -> Option<std::collections::HashMap<String, String>> {
    use embra_common::proto::swarm::swarm_service_client::SwarmServiceClient;
    use embra_common::tls;
    let config = tls::Authority::from_file(ca).and_then(|authority| tls::client_config(&authority, None, tls::ALPN_H2)).ok()?;
    let ask = async {
        let channel = tls::channel(config, std::net::SocketAddr::from(([127, 0, 0, 1], port)), swarm::SERVICE_NAME, Some(PROBE_TIMEOUT));
        // A few short lines, from a program that runs as another user.
        let mut client = SwarmServiceClient::new(channel).max_decoding_message_size(64 * 1024);
        Some(client.health_check(embra_common::HealthCheckRequest {}).await.ok()?.into_inner().details)
    };
    tokio::time::timeout(PROBE_TIMEOUT, ask).await.ok().flatten()
}

pub(crate) struct Keeper {
    /// The kernel line's word (`Cmdline::swarm`).
    enabled: bool,
    paths: Paths,
    followed: Option<Followed>,
    service: Option<Service>,
    unready_exits: u32,
    last_end: String,
    published: Option<Status>,
    published_mdns: Option<mdns::Status>,
    /// The ledger's database, counted and recorded as the service is.
    ledger: Option<Service>,
    ledger_unready: u32,
    ledger_last_end: String,
    published_ledger: Option<Status>,
}

/// What a look at the ledger's database's API found.
enum LedgerSays {
    /// No answer yet.
    Nothing,
    /// Its health, and a refusal of a request without its key.
    Keyed,
    /// An answer to a request without its key: this status code.
    Unkeyed(u16),
}

/// One look at the ledger's database's API over TLS, its own name verified
/// under the copy of the machine's CA: its health, and then a request
/// without its key, which it must refuse. The database's key file fails
/// open (an unreadable one is a warning there and no authentication), and
/// a ledger that answers without its key would take a record from every
/// program of the machine.
async fn ledger_says(port: u16, ca: &Path) -> LedgerSays {
    use embra_common::tls;
    let Ok(config) = tls::Authority::from_file(ca).and_then(|authority| tls::client_config(&authority, None, tls::ALPN_HTTP11)) else {
        return LedgerSays::Nothing;
    };
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let asked = |path: &'static str| {
        let config = config.clone();
        async move { tokio::time::timeout(PROBE_TIMEOUT, tls::http_get(config, address, tls::LEDGER_SERVICE, path, &[])).await }
    };
    if !matches!(asked("/_health").await, Ok(Ok((200, _)))) {
        return LedgerSays::Nothing;
    }
    match asked("/").await {
        Ok(Ok((401, _))) => LedgerSays::Keyed,
        Ok(Ok((code, _))) => LedgerSays::Unkeyed(code),
        _ => LedgerSays::Nothing,
    }
}

/// Whether something answers on the service's port. A connection that
/// reached itself is no service: the kernel can give a client the very
/// port it dials while nobody listens.
async fn answers(port: u16) -> bool {
    let ask = async {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        Some(!crate::supervisor::reached_itself(stream.local_addr().ok(), stream.peer_addr().ok()))
    };
    matches!(tokio::time::timeout(PROBE_TIMEOUT, ask).await, Ok(Some(true)))
}

fn ended_words(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("it ended with status {code}"),
        (None, Some(signal)) => format!("it was ended by signal {signal}"),
        (None, None) => "it ended".to_string(),
    }
}

impl Keeper {
    pub(crate) fn new(enabled: bool) -> Self {
        Self::with_paths(enabled, Paths::os())
    }

    pub(crate) fn with_paths(enabled: bool, paths: Paths) -> Self {
        Keeper {
            enabled,
            paths,
            followed: None,
            service: None,
            unready_exits: 0,
            last_end: String::new(),
            published: None,
            published_mdns: None,
            ledger: None,
            ledger_unready: 0,
            ledger_last_end: String::new(),
            published_ledger: None,
        }
    }

    /// The service's process and the ledger's database's, for the reaper
    /// to leave alone.
    pub(crate) fn pids(&self) -> Vec<u32> {
        [&self.service, &self.ledger].into_iter().flatten().filter_map(|kept| kept.child.id()).collect()
    }

    fn follow(&self) -> Followed {
        let swarm = match swarm::read_settings(&self.paths.settings) {
            Err(reason) => Swarm::Refused(reason),
            Ok(Switch::Off) => Swarm::Off,
            Ok(Switch::On) => Swarm::On,
        };
        // A line of the network's settings that is not taken is the
        // network's to say (its thread logs it). So is a file that cannot be
        // read, which says nothing of mDNS: what it said before holds, and
        // the service that runs goes on.
        let mdns = match net_settings::read(&self.paths.network) {
            Err(_) => self.followed.as_ref().map_or(Mdns::Off, |followed| followed.mdns.clone()),
            Ok((network, _)) if !network.mdns => Mdns::Off,
            Ok((network, _)) => match names::local_name(network.hostname.as_deref(), names::ca_id(&self.paths.pki).as_deref()) {
                Some(name) => Mdns::On(name),
                None => Mdns::Nameless,
            },
        };
        Followed { swarm, mdns }
    }

    /// mDNS's record under `embra.swarm=0`: held off while its switch is
    /// on, and off otherwise, as for any machine that never switched it on.
    /// Settings that cannot be read say nothing of the switch: the record
    /// stays as it is, and at a boot's start it says that it is held off,
    /// which it is whatever the switch says.
    fn held_off(&self) -> mdns::Status {
        match (net_settings::read(&self.paths.network), &self.published_mdns) {
            (Ok((network, _)), _) if !network.mdns => mdns::Status::of(mdns::State::Off),
            (Err(_), Some(said)) => said.clone(),
            _ => mdns_record(mdns::State::Disabled, None, Some(MDNS_SWITCHED_OFF.to_string())),
        }
    }

    /// mDNS's record while there is no name to answer to.
    fn nameless(&self) -> mdns::Status {
        mdns_record(
            mdns::State::Unavailable,
            None,
            Some(format!("this machine has no name, and its CA key's fingerprint is not recorded ({}); /network hostname <name> names it", self.paths.pki.join(names::CA_ID_FILE).display())),
        )
    }

    /// The first records of a boot, written before any service starts: what
    /// the settings ask, with nothing started. The brain starts after this
    /// and never takes a missing record for a machine without embrad.
    pub(crate) fn announce(&mut self) {
        if !self.enabled {
            self.publish(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            self.publish_ledger(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            let record = self.held_off();
            self.publish_mdns(record);
            return;
        }
        let followed = self.follow();
        let record = match &followed.swarm {
            Swarm::Refused(reason) => swarm_refused(reason),
            Swarm::Off => Status::of(ServiceState::Off),
            Swarm::On => Status::because(ServiceState::Starting, BEFORE_THE_SERVICES),
        };
        self.publish(record.clone());
        self.publish_ledger(record);
        let record = match &followed.mdns {
            Mdns::Off => mdns::Status::of(mdns::State::Off),
            Mdns::Nameless => self.nameless(),
            Mdns::On(name) => mdns_record(mdns::State::Starting, Some(name), Some(BEFORE_THE_SERVICES.to_string())),
        };
        self.publish_mdns(record);
    }

    /// One look at the settings and at the service. Never waits for the
    /// service to answer; ending it takes its grace at most.
    pub(crate) async fn tick(&mut self) {
        if !self.enabled {
            self.publish(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            self.publish_ledger(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            let record = self.held_off();
            self.publish_mdns(record);
            return;
        }
        let followed = self.follow();
        if self.followed.as_ref() != Some(&followed) {
            // Other settings, or another name: what ran for the ones before
            // ends, and the count begins again.
            self.stop().await;
            self.unready_exits = 0;
            self.last_end.clear();
            self.ledger_unready = 0;
            self.ledger_last_end.clear();
            self.followed = Some(followed.clone());
        }
        // The ledger's database runs while the swarm is on, and for mDNS
        // alone it does not. It is started before the service, its client
        // (embrad's own look aside); the service is not held back for it,
        // and asks again for as long as it does not answer.
        let ledger = if followed.swarm == Swarm::On { Some(self.keep_ledger().await) } else { None };
        self.publish_ledger(match (&followed.swarm, ledger) {
            (Swarm::Refused(reason), _) => swarm_refused(reason),
            (Swarm::On, Some(status)) => status,
            (Swarm::On | Swarm::Off, _) => Status::of(ServiceState::Off),
        });
        let service = if followed.runs() { Some(self.keep(&followed).await) } else { None };
        // The swarm's record says the swarm's state, never the service's
        // that runs for mDNS alone.
        self.publish(match (&followed.swarm, &service) {
            (Swarm::Refused(reason), _) => swarm_refused(reason),
            (Swarm::On, Some(status)) => status.clone(),
            (Swarm::On | Swarm::Off, _) => Status::of(ServiceState::Off),
        });
        let record = match (&followed.mdns, &service) {
            (Mdns::Off, _) => Some(mdns::Status::of(mdns::State::Off)),
            (Mdns::Nameless, _) => Some(self.nameless()),
            (Mdns::On(name), Some(status)) => match status.state {
                ServiceState::Running => self.responder_says(name).await,
                ServiceState::Starting => Some(mdns_record(mdns::State::Starting, Some(name), status.reason.clone())),
                _ => Some(mdns_record(mdns::State::Unavailable, Some(name), status.reason.clone())),
            },
            (Mdns::On(_), None) => None,
        };
        if let Some(record) = record {
            self.publish_mdns(record);
        }
    }

    /// mDNS's record from what the service's health check says of its
    /// responder. `None` when the service did not answer this look: the
    /// record stays what it was.
    async fn responder_says(&self, name: &str) -> Option<mdns::Status> {
        let details = health_details(self.paths.port, &self.paths.ca).await?;
        Some(match details.get("mdns").and_then(|word| mdns::State::parse(word)) {
            Some(state @ (mdns::State::Probing | mdns::State::Running | mdns::State::Conflict)) => mdns_record(state, Some(name), None),
            // It has said nothing yet, or what is no state of the record
            // (stopped, as the service ends).
            _ => mdns_record(mdns::State::Starting, Some(name), None),
        })
    }

    /// One look at the service, which runs for `followed`: found ended,
    /// found answering, or started. What it came to, in the swarm's words.
    async fn keep(&mut self, followed: &Followed) -> Status {
        self.look_at_the_service().await;
        crate::native_model::trim_log(&self.paths.log);
        let mut cannot = None;
        if self.service.is_none() && self.unready_exits < UNREADY_EXITS_MAX {
            cannot = self.start(followed).err();
        }
        match (&self.service, cannot) {
            (Some(service), _) if service.ready => Status::of(ServiceState::Running),
            // A start after an exit says how the run before ended.
            (Some(_), _) if self.last_end.is_empty() => Status::of(ServiceState::Starting),
            (Some(_), _) => Status::because(ServiceState::Starting, self.last_end.clone()),
            (None, Some(why)) => Status::because(ServiceState::Unavailable, why),
            (None, None) => Status::because(
                ServiceState::Halted,
                format!("the swarm service ended {} times before it answered ({}); nothing more is tried until the setting changes", self.unready_exits, self.last_end),
            ),
        }
    }

    async fn look_at_the_service(&mut self) {
        let Some(service) = &mut self.service else { return };
        match service.child.try_wait() {
            Ok(Some(status)) => {
                self.last_end = ended_words(status);
                warn!("swarm: the swarm service is gone: {}", self.last_end);
                // One that answered and ended later is started again and
                // counted anew.
                self.unready_exits = if service.ready { 0 } else { self.unready_exits + 1 };
                self.service = None;
            }
            Ok(None) => {
                if !service.ready && answers(self.paths.port).await {
                    service.ready = true;
                    info!("swarm: the swarm service answers on its loopback port");
                }
            }
            Err(e) => warn!("swarm: the swarm service could not be looked at ({e})"),
        }
    }

    /// Starts the service for what the settings ask. The error is the
    /// sentence the status carries.
    fn start(&mut self, followed: &Followed) -> Result<(), String> {
        if !self.paths.program.exists() {
            return Err(format!("this image has no swarm service ({})", self.paths.program.display()));
        }
        if let Err(e) = own_directory(&self.paths.data_dir, self.paths.id) {
            return Err(format!("the swarm's directory could not be made ready ({}: {e})", self.paths.data_dir.display()));
        }
        // embrad opens the log and hands it over: the service has no place
        // of its own to write one. The run before is kept beside it, and
        // this one is opened to append, so that it can be cut back while
        // the service writes (`trim_log`): the log is on a tmpfs.
        let log = crate::supervisor::service_log(&self.paths.log).and_then(|_| crate::supervisor::log_again().append(true).open(&self.paths.log));
        let (out, err) = match log.and_then(|file| Ok((file.try_clone()?, file))) {
            Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let mut command = swarm_program(&self.paths.program, self.paths.id);
        command.args(swarm_args(&self.paths, followed.swarm == Swarm::On, followed.local())).stdin(Stdio::null()).stdout(out).stderr(err).kill_on_drop(true);
        match command.spawn() {
            Ok(child) => {
                info!("swarm: started {} (pid {})", self.paths.program.display(), child.id().map_or_else(|| "unknown".to_string(), |pid| pid.to_string()));
                self.service = Some(Service { child, ready: false });
                Ok(())
            }
            Err(e) => {
                self.last_end = format!("it could not be started, {}: {e}", self.paths.program.display());
                warn!("swarm: the swarm service: {}", self.last_end);
                self.unready_exits += 1;
                Err(self.last_end.clone())
            }
        }
    }

    /// Ends the service, if it runs: SIGTERM, then the grace every service
    /// gets. In place: a tick that is dropped while this waits (the loop
    /// answers a shutdown signal at once) leaves the child with the keeper,
    /// and the shutdown's own stop gives it the rest of its grace. A child
    /// taken out first was dropped with the tick, which kills it.
    pub(crate) async fn stop(&mut self) {
        if let Some(service) = self.service.as_mut() {
            info!("swarm: stopping the swarm service");
            crate::supervisor::stop_one(&mut service.child, "the swarm service", crate::supervisor::STOP_GRACE).await;
        }
        self.service = None;
        // After the service, which is its one client; in place as well.
        if let Some(ledger) = self.ledger.as_mut() {
            info!("swarm: stopping the ledger's database");
            crate::supervisor::stop_one(&mut ledger.child, "the ledger's database", crate::supervisor::STOP_GRACE).await;
        }
        self.ledger = None;
    }

    /// One look at the ledger's database, which runs while the swarm is
    /// on: found ended, found answering with its key in force, or started.
    /// What it came to, in the words its record carries.
    async fn keep_ledger(&mut self) -> Status {
        self.look_at_the_ledger().await;
        crate::native_model::trim_log(&self.paths.ledger.log);
        let mut cannot = None;
        if self.ledger.is_none() && self.ledger_unready < UNREADY_EXITS_MAX {
            cannot = self.start_ledger().await.err();
        }
        match (&self.ledger, cannot) {
            (Some(ledger), _) if ledger.ready => Status::of(ServiceState::Running),
            (Some(_), _) if self.ledger_last_end.is_empty() => Status::of(ServiceState::Starting),
            (Some(_), _) => Status::because(ServiceState::Starting, self.ledger_last_end.clone()),
            (None, Some(why)) => Status::because(ServiceState::Unavailable, why),
            (None, None) => Status::because(
                ServiceState::Halted,
                format!("the ledger's database ended {} times before it answered ({}); nothing more is tried until the setting changes", self.ledger_unready, self.ledger_last_end),
            ),
        }
    }

    async fn look_at_the_ledger(&mut self) {
        let Some(ledger) = &mut self.ledger else { return };
        match ledger.child.try_wait() {
            Ok(Some(status)) => {
                self.ledger_last_end = ended_words(status);
                warn!("swarm: the ledger's database is gone: {}", self.ledger_last_end);
                self.ledger_unready = if ledger.ready { 0 } else { self.ledger_unready + 1 };
                self.ledger = None;
            }
            Ok(None) if !ledger.ready => match ledger_says(self.paths.ledger.port, &self.paths.ca).await {
                LedgerSays::Keyed => {
                    ledger.ready = true;
                    info!("swarm: the ledger's database answers on its loopback port, and refuses a request without its key");
                }
                // Not left running: ended in place, and counted as a start
                // that did not answer.
                LedgerSays::Unkeyed(code) => {
                    self.ledger_last_end = format!("it answered a request without its key ({code}): its key file is not in force");
                    warn!("swarm: the ledger's database: {}", self.ledger_last_end);
                    crate::supervisor::stop_one(&mut ledger.child, "the ledger's database", crate::supervisor::STOP_GRACE).await;
                    self.ledger = None;
                    self.ledger_unready += 1;
                }
                LedgerSays::Nothing => {}
            },
            Ok(None) => {}
            Err(e) => warn!("swarm: the ledger's database could not be looked at ({e})"),
        }
    }

    /// Starts the ledger's database: its directory, its key and its
    /// certificates new for this start, its log, and the program as the
    /// service's user. The error is the sentence its record carries.
    async fn start_ledger(&mut self) -> Result<(), String> {
        let ledger = &self.paths.ledger;
        if !ledger.program.exists() {
            return Err(format!("this image has no database program ({})", ledger.program.display()));
        }
        if let Err(e) = own_directory(&ledger.data_dir, self.paths.id) {
            return Err(format!("the ledger's directory could not be made ready ({}: {e})", ledger.data_dir.display()));
        }
        let made = tokio::time::timeout(LEDGER_FILES_WITHIN, crate::credentials::prepare_ledger(&ledger.trust_dir, ledger.trust, &ledger.files, self.paths.id.is_some())).await;
        let cannot = match made {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("what it is started with could not be made: {e:#}")),
            Err(_) => Some(format!("what it is started with was not made within {LEDGER_FILES_WITHIN:?}")),
        };
        if let Some(why) = cannot {
            return Err(self.ledger_not_started(why));
        }
        let ledger = &self.paths.ledger;
        // As the service's: embrad opens the log and hands it over, the run
        // before kept beside it, opened to append so that it can be cut
        // back while the database writes.
        let log = crate::supervisor::service_log(&ledger.log).and_then(|_| crate::supervisor::log_again().append(true).open(&ledger.log));
        let (out, err) = match log.and_then(|file| Ok((file.try_clone()?, file))) {
            Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let mut command = swarm_program(&self.paths.ledger.program, self.paths.id);
        // No colour codes in its log, which is a file.
        command.env("NO_COLOR", "1").args(ledger_args(ledger, replication_bind())).stdin(Stdio::null()).stdout(out).stderr(err).kill_on_drop(true);
        match command.spawn() {
            Ok(child) => {
                info!("swarm: started the ledger's database, {} (pid {})", ledger.program.display(), child.id().map_or_else(|| "unknown".to_string(), |pid| pid.to_string()));
                self.ledger = Some(Service { child, ready: false });
                Ok(())
            }
            Err(e) => {
                let why = format!("it could not be started, {}: {e}", ledger.program.display());
                Err(self.ledger_not_started(why))
            }
        }
    }

    /// A start of the ledger's database that came to nothing: counted, and
    /// its reason kept.
    fn ledger_not_started(&mut self, why: String) -> String {
        warn!("swarm: the ledger's database: {why}");
        self.ledger_last_end = why;
        self.ledger_unready += 1;
        self.ledger_last_end.clone()
    }

    /// Writes the ledger's database's record when it is not what was
    /// written last.
    fn publish_ledger(&mut self, status: Status) {
        if self.published_ledger.as_ref() == Some(&status) {
            return;
        }
        if let Err(e) = swarm::write_status(&self.paths.ledger.status, &status) {
            warn!("swarm: the ledger's database's record could not be written to {} ({e})", self.paths.ledger.status.display());
        }
        self.published_ledger = Some(status);
    }

    /// Writes the status when it is not what was written last.
    fn publish(&mut self, status: Status) {
        if self.published.as_ref() == Some(&status) {
            return;
        }
        if let Err(e) = swarm::write_status(&self.paths.status, &status) {
            warn!("swarm: the status could not be written to {} ({e})", self.paths.status.display());
        }
        self.published = Some(status);
    }

    /// Writes mDNS's record when it is not what was written last.
    fn publish_mdns(&mut self, status: mdns::Status) {
        if self.published_mdns.as_ref() == Some(&status) {
            return;
        }
        if let Err(e) = mdns::write_status(&self.paths.mdns_status, &status) {
            warn!("swarm: mDNS's record could not be written to {} ({e})", self.paths.mdns_status.display());
        }
        self.published_mdns = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The swarm service is started in one place, and that place gives it
    /// no environment, the service's own user and group when embrad has
    /// them to give, and no way to a privilege it was not started with.
    /// What the kernel makes of the three is the kernel's, shown in a VM
    /// with the image; as the tests' user the stand-ins below start
    /// through the same place.
    #[test]
    fn the_swarm_service_is_started_in_one_place_without_root_and_without_an_environment() {
        let source = include_str!("swarm.rs");
        let code = source.split("\nmod tests {").next().expect("the code before the tests");
        assert_eq!(code.matches("Command::new(").count(), 1, "one place starts a program here");
        let made = code.split("\nfn swarm_program(program: &Path, id: Option<u32>) -> Command {\n").nth(1).expect("swarm_program").split("\n}\n").next().expect("its body");
        assert!(made.contains("Command::new(program)") && made.contains("command.env_clear();"), "the program, without an environment");
        assert!(made.contains("command.uid(id).gid(id);"), "as the service's own user and group");
        assert!(made.contains("libc::prctl(libc::PR_SET_NO_NEW_PRIVS, set, none, none, none) != 0") && made.contains("return Err(std::io::Error::last_os_error());"), "and a program that could gain a privilege is not started");
        assert_eq!(code.matches("swarm_program(&self.paths.program, self.paths.id)").count(), 1);
        // The ledger's database is started through the same place, as the
        // same user.
        assert_eq!(code.matches("swarm_program(&self.paths.ledger.program, self.paths.id)").count(), 1);
        // One variable is set, for the database: its log is a file, and
        // the program writes colour codes unless it is told not to.
        assert_eq!(code.matches(".env(").count(), 1);
        assert!(code.contains("command.env(\"NO_COLOR\", \"1\").args(ledger_args("), "the ledger's database writes no colour codes");
        assert_eq!(code.matches("swarm_program(").count(), 3, "the place itself, the service and the ledger's database");
        // On the OS embrad is root, and the id is the service's own.
        assert!(code.contains("\n            id: service_id(),\n"), "the OS's paths take the id from service_id");
        assert!(code.contains("(unsafe { libc::geteuid() } == 0).then_some(swarm::SERVICE_ID)\n"), "root's embrad gives the service its own id");
        assert_eq!(swarm::SERVICE_ID, 3346);
        assert_ne!(swarm::SERVICE_ID, 65534, "and it is not nobody's: a child the brain starts without privilege runs as nobody and could signal it");
    }

    /// What the kernel made of the start, read back from the service's
    /// own process: no privilege can be gained, and where this test is
    /// root's (CI's is), the user and the group are the service's own with
    /// no other group, and its directory is its own to write. As any other
    /// user the test shows the first alone.
    #[tokio::test]
    async fn the_started_service_can_gain_no_privilege_and_is_its_own_user_where_embrad_is_root() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        // The stand-in says who it is in the directory it was told is its own.
        let mut rig = Rig::new(
            "who",
            "while [ $# -gt 1 ]; do [ \"$1\" = --data-dir ] && dir=\"$2\"; shift; done\n{ id -u; id -g; id -G; grep NoNewPrivs /proc/self/status; } > \"$dir/who.tmp\" && mv \"$dir/who.tmp\" \"$dir/who\"\nexec sleep 30",
        );
        rig.paths.id = service_id();
        rig.switch(Switch::On);
        let mut keeper = rig.keeper();
        keeper.tick().await;
        let who = rig.paths.data_dir.join("who");
        for _ in 0..5_000 {
            if who.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let said = std::fs::read_to_string(&who).unwrap_or_else(|e| panic!("the stand-in wrote nothing into its directory ({e}); its log: {:?}", std::fs::read_to_string(&rig.paths.log)));
        let said: Vec<&str> = said.lines().collect();
        assert_eq!(said.len(), 4, "{said:?}");
        assert_eq!(said[3].split_whitespace().collect::<Vec<_>>(), ["NoNewPrivs:", "1"], "the service can gain no privilege");
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(&rig.paths.data_dir).unwrap().uid();
        match service_id() {
            Some(id) => {
                let id = id.to_string();
                assert_eq!(said[..3], [id.as_str(), id.as_str(), id.as_str()], "its user, its group, and no other group");
                assert_eq!(owner.to_string(), id, "its directory is its own");
            }
            // SAFETY: geteuid has no preconditions and cannot fail.
            None => assert_eq!(said[0], unsafe { libc::geteuid() }.to_string(), "not root's embrad: the service is this user's"),
        }
        keeper.stop().await;
    }

    /// The service's arguments: its gRPC on loopback alone, the contract's
    /// ports, the trust service beside it, its directory on DATA, whether
    /// the swarm is on, and while mDNS is on its name, its port and the
    /// consoles it announces, the swarm page only while the swarm is on. No
    /// flag names an address for the gRPC but loopback. While the swarm is
    /// on it is told of the ledger's database: on loopback, with the key
    /// embrad wrote for it, and the port every member's is read at. Every
    /// flag is one the service knows.
    #[test]
    fn the_swarm_service_is_told_to_serve_this_machine_on_loopback_alone() {
        let common = ["--grpc", "127.0.0.1:50003", "--link-port", "3347", "--bus-port", "3346", "--trust-addr", "127.0.0.1:50001", "--data-dir", "/embra/data/swarm"];
        let ledger = ["--ledger", "on", "--ledger-addr", "127.0.0.1:8092", "--ledger-key-file", "/run/embra/ledger/api.key", "--ledger-replication-port", "3348"];
        // The build is the stamp's, told in its own test.
        let unstamped = Paths { release: PathBuf::from("/nonexistent/embraos-release"), ..Paths::os() };
        let args = |swarm: bool, local: Option<&str>| {
            let args = swarm_args(&unstamped, swarm, local);
            assert_eq!(args[..10], common);
            args[10..].to_vec()
        };
        assert_eq!(args(true, None), [&["--swarm", "on"][..], &ledger].concat());
        assert_eq!(args(false, Some("orrery.local")), ["--swarm", "off", "--mdns-name", "orrery.local", "--mdns-port", "5353", "--consoles", "console:3345:/embraOS"]);
        assert_eq!(
            args(true, Some("orrery.local")),
            [&["--swarm", "on", "--mdns-name", "orrery.local", "--mdns-port", "5353", "--consoles", "console:3345:/embraOS,swarm page:3346:/embraOS_Epoch_Swarm"][..], &ledger].concat()
        );
        assert_eq!(ledger_flags(&Paths::os().ledger), ledger);
        // The ledger's database is the one embrad starts, and its key the one embrad writes.
        let database = ledger_args(&Paths::os().ledger, "::");
        let told = |flag: &str| database.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1].clone()).unwrap_or_else(|| panic!("{flag}"));
        assert_eq!((told("--port").as_str(), told("--api-key-file").as_str(), told("--replication-port").as_str()), ("8092", "/run/embra/ledger/api.key", "3348"));
        assert_eq!(embra_common::tls::LEDGER_API_KEY, "/run/embra/ledger/api.key");
        // Every flag is the service's own.
        let service = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-swarmd/src/config.rs")).expect("the service's flags");
        let known = service.lines().find(|line| line.trim_start().starts_with("let known = [")).expect("the list of the service's flags");
        let stamped = std::env::temp_dir().join(format!("embrad-stamp-{}", std::process::id()));
        std::fs::write(&stamped, "VERSION=0.36.0-phase2\nBUILD_ID=0a1b2c3d4e\nARCH=x86_64\nENGINE=fjall\nBUILT=2026-12-21T15:40:00Z\n").unwrap();
        let all = swarm_args(&Paths { release: stamped.clone(), ..Paths::os() }, true, Some("orrery.local"));
        let _ = std::fs::remove_file(&stamped);
        let flags: Vec<&String> = all.iter().filter(|word| word.starts_with("--")).collect();
        assert_eq!(flags.len(), 14, "{flags:?}");
        for flag in flags {
            assert!(known.contains(&format!("\"{flag}\"")), "the service knows no {flag}");
        }
    }

    /// The service is told the image's build while the swarm is on: the
    /// version and the commit the release stamp names, with the time of
    /// the build where no commit names the image whole. An epoch's
    /// machines all run one build (`embra_swarm::builds`). Off, the service
    /// answers for mDNS alone and is told none; without a stamp it is told
    /// none and forms, joins and takes up no epoch.
    #[test]
    fn the_swarm_service_is_told_the_images_build_while_the_swarm_is_on() {
        let dir = std::env::temp_dir().join(format!("embrad-build-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths { release: dir.join("embraos-release"), ..Paths::os() };
        let build = |swarm: bool| swarm_args(&paths, swarm, None).windows(2).find(|pair| pair[0] == "--build").map(|pair| pair[1].clone());
        assert_eq!(build(true), None, "no stamp, no build");
        let stamp = |build_id: &str| std::fs::write(&paths.release, format!("VERSION=0.36.0-phase2\nBUILD_ID={build_id}\nARCH=aarch64\nENGINE=rocksdb\nBUILT=2026-12-21T15:40:00Z\n")).unwrap();
        stamp("0a1b2c3d4e");
        assert_eq!(build(true).as_deref(), Some("0.36.0-phase2 0a1b2c3d4e"));
        assert_eq!(build(false), None, "the swarm off: mDNS alone");
        stamp("0a1b2c3d4e-dirty");
        assert_eq!(build(true).as_deref(), Some("0.36.0-phase2 0a1b2c3d4e-dirty 2026-12-21T15:40:00Z"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scratch directory with a stand-in service and the keeper's paths
    /// in it. The stand-in writes its arguments and its environment down,
    /// then does what `behaviour` says.
    struct Rig {
        dir: PathBuf,
        paths: Paths,
    }

    impl Rig {
        fn new(tag: &str, behaviour: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("embrad-swarm-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            // Two ports nobody listens on until a test does: the service's
            // and the ledger's database's.
            let free = || {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                listener.local_addr().unwrap().port()
            };
            let (port, ledger_port) = (free(), free());
            let paths = Paths {
                settings: dir.join("state/swarm/settings"),
                status: dir.join("run/swarm-status"),
                log: dir.join("embra-swarmd.log"),
                program: dir.join("embra-swarmd"),
                data_dir: dir.join("data/swarm"),
                id: None,
                port,
                network: dir.join("state/network/settings"),
                pki: dir.join("state/pki"),
                mdns_status: dir.join("run/mdns-status"),
                ca: dir.join("run/trust/ca.crt"),
                // No database program is there until a test makes one:
                // the ledger's database is then not started, and says so.
                ledger: LedgerPaths {
                    program: dir.join("wardsondb"),
                    data_dir: dir.join("data/ledger"),
                    log: dir.join("wardsondb-ledger.log"),
                    status: dir.join("run/ledger-status"),
                    files: crate::credentials::LedgerFiles::named(&dir.join("run/ledger")),
                    port: ledger_port,
                    replication_port: 3348,
                    engine: "fjall",
                    trust_dir: dir.join("run/trust"),
                    trust: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
                },
                // No stamp is there until a test writes one: the service is
                // then told no build.
                release: dir.join("etc/embraos-release"),
            };
            // DATA is there, as on the OS: the keeper makes the service's directory in it.
            std::fs::create_dir_all(dir.join("data")).unwrap();
            let rig = Rig { dir, paths };
            rig.service_does(behaviour);
            rig
        }

        fn service_does(&self, behaviour: &str) {
            let (traps, rest) = Self::traps_first(behaviour);
            let script = format!(
                "#!/bin/sh\n{traps}\nprintf '%s\\n' \"$@\" > '{dir}/args'\nenv > '{dir}/env'\necho service >> '{dir}/order'\necho started >> '{dir}/starts'\n{rest}\n",
                dir = self.dir.display()
            );
            std::fs::write(&self.paths.program, script).unwrap();
            std::fs::set_permissions(&self.paths.program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn switch(&self, switch: Switch) {
            swarm::write_settings(&self.paths.settings, switch).unwrap();
        }

        /// A stand-in for the database's program, which writes its
        /// arguments down and then does what `behaviour` says, and a trust
        /// service that mints what the ledger's database is started with.
        async fn with_ledger(&mut self, behaviour: &str) -> embra_common::tls::test_support::StandInTrust {
            use embra_common::tls::test_support::{StandInTrust, TestCa};
            let trust_dir = self.paths.ledger.trust_dir.clone();
            std::fs::create_dir_all(&trust_dir).unwrap();
            let token = "0123456789abcdef0123456789abcdef";
            let trust = StandInTrust::start(TestCa::new(), &trust_dir, &[(embra_common::tls::LEDGER_SERVICE, token)]).await;
            std::fs::write(embra_common::tls::token_path(&trust_dir, embra_common::tls::LEDGER_SERVICE), format!("{token}\n")).unwrap();
            self.paths.ledger.trust = trust.address;
            self.ledger_does(behaviour);
            trust
        }

        fn ledger_does(&self, behaviour: &str) {
            let (traps, rest) = Self::traps_first(behaviour);
            let script = format!(
                "#!/bin/sh\n{traps}\nprintf '%s\\n' \"$@\" > '{dir}/ledger-args'\necho ledger >> '{dir}/order'\necho started >> '{dir}/ledger-starts'\n{rest}\n",
                dir = self.dir.display()
            );
            std::fs::write(&self.paths.ledger.program, script).unwrap();
            std::fs::set_permissions(&self.paths.ledger.program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn ledger_status(&self) -> Status {
            swarm::read_status(&self.paths.ledger.status).unwrap().expect("the ledger's database's record was written")
        }

        fn ledger_starts(&self) -> usize {
            std::fs::read_to_string(self.dir.join("ledger-starts")).map(|s| s.lines().count()).unwrap_or(0)
        }

        /// What the two stand-ins said, in the order they said it.
        fn order(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("order")).map(|s| s.lines().map(str::to_string).collect()).unwrap_or_default()
        }

        /// A stand-in that says when it is told to end, and ends. Its trap
        /// is set before the marks a test waits for ([`Rig::traps_first`]).
        fn says_its_end(&self, name: &str) -> String {
            format!("trap 'echo \"{name} ended\" >> {dir}/order; exit 0' TERM\nwhile :; do sleep 0.02; done", dir = self.dir.display())
        }

        /// A behaviour's traps, and the rest of it. A stand-in sets its traps
        /// first and writes its marks after them, so that one a test saw
        /// start hears the SIGTERM that ends it: a shell told to end before
        /// its trap is set ends without a word.
        fn traps_first(behaviour: &str) -> (String, String) {
            let (traps, rest): (Vec<&str>, Vec<&str>) = behaviour.lines().partition(|line| line.starts_with("trap "));
            (traps.join("\n"), rest.join("\n"))
        }

        fn keeper(&self) -> Keeper {
            Keeper::with_paths(true, self.paths.clone())
        }

        fn status(&self) -> Status {
            swarm::read_status(&self.paths.status).unwrap().expect("a status was written")
        }

        /// The network's settings: mDNS's switch and the machine's name.
        fn network(&self, mdns: bool, hostname: Option<&str>) {
            let settings = net_settings::Settings { hostname: hostname.map(str::to_string), mdns, ..Default::default() };
            std::fs::create_dir_all(self.paths.network.parent().unwrap()).unwrap();
            std::fs::write(&self.paths.network, settings.to_text()).unwrap();
        }

        /// The trust service's record of its CA key's fingerprint.
        fn ca_id(&self, id: &str) {
            std::fs::create_dir_all(&self.paths.pki).unwrap();
            std::fs::write(self.paths.pki.join(names::CA_ID_FILE), format!("{id}\n")).unwrap();
        }

        fn mdns_status(&self) -> mdns::Status {
            mdns::read_status(&self.paths.mdns_status).unwrap().expect("mDNS's record was written")
        }

        /// What the stand-in was started with, the last time.
        fn args(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("args")).unwrap().lines().map(str::to_string).collect()
        }

        fn starts(&self) -> usize {
            std::fs::read_to_string(self.dir.join("starts")).map(|s| s.lines().count()).unwrap_or(0)
        }

        /// Waits until the stand-in has written its files: its start is
        /// not the keeper's to await.
        async fn started(&self, count: usize) {
            for _ in 0..2_000 {
                if self.starts() >= count && self.dir.join("env").exists() {
                    return;
                }
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the stand-in service did not start {count} times");
        }

        /// Ticks until `done` says so. What is waited for is the stand-in's
        /// doing, found by a look, never a length of time: the count of
        /// looks is the bound of a test that would not end.
        async fn ticked_until(&self, keeper: &mut Keeper, what: &str, done: impl Fn(&Rig, &Keeper) -> bool) {
            for _ in 0..20_000 {
                keeper.tick().await;
                if done(self, keeper) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("{what}");
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// What the ledger's database is told: the image's engine, its API on
    /// loopback alone over TLS with its key's file, its directory, its
    /// replication port on every interface, the certificate its ports show
    /// and the one its pullers show, each by its path, and the null device
    /// for a log of its own. Every flag is one the fork's program takes.
    #[test]
    fn the_ledgers_database_is_told_its_ports_its_files_and_the_images_engine() {
        let args = ledger_args(&Paths::os().ledger, "::");
        let expected = [
            ("--storage-engine", crate::supervisor::storage_engine()),
            ("--bind", "127.0.0.1"),
            ("--port", "8092"),
            ("--data-dir", "/embra/data/ledger"),
            ("--log-file", "/dev/null"),
            ("--tls-cert", "/run/embra/ledger/server.crt"),
            ("--tls-key", "/run/embra/ledger/server.key"),
            ("--api-key-file", "/run/embra/ledger/api.key"),
            ("--replication-bind", "::"),
            ("--replication-port", "3348"),
            ("--replication-cert", "/run/embra/ledger/server.crt"),
            ("--replication-key", "/run/embra/ledger/server.key"),
            ("--replication-client-cert", "/run/embra/ledger/client.crt"),
            ("--replication-client-key", "/run/embra/ledger/client.key"),
        ];
        let flat: Vec<&str> = expected.iter().flat_map(|(flag, value)| [*flag, *value]).chain(["--tls", "--replication", "--no-bitmap", "--min-free-mb", "128"]).collect();
        assert_eq!(args, flat);
        // A kernel without IPv6 is given IPv4's every interface.
        assert!(["::", "0.0.0.0"].contains(&replication_bind()));
        assert!(ledger_args(&Paths::os().ledger, "0.0.0.0").windows(2).any(|pair| pair == ["--replication-bind", "0.0.0.0"]));
        // The knowledge graph's database is another process: another port,
        // another directory, other files.
        let ledger = Paths::os().ledger;
        assert_ne!(ledger.port, embra_common::tls::DATABASE_ADDRESS.port());
        assert_ne!(ledger.data_dir, Path::new(crate::supervisor::DATABASE_DIR));
        assert_eq!(ledger.program, Path::new("/usr/bin/wardsondb"));
        for file in [embra_common::tls::DATABASE_API_KEY, embra_common::tls::DATABASE_CERT, embra_common::tls::DATABASE_CERT_KEY] {
            assert!(!args.iter().any(|arg| arg == file), "{file}");
        }
        // The fork's own flags, read from its configuration.
        let fork = include_str!("../../wardsondb/src/config.rs");
        for flag in args.iter().filter(|arg| arg.starts_with("--")) {
            let field = flag.trim_start_matches("--").replace('-', "_");
            assert!(fork.contains(&format!("    pub {field}: ")), "{flag} is no flag of the database's program");
        }
    }

    /// The ledger's database runs while the swarm is on: started before
    /// the service, through the same place, with a key and certificates
    /// made for that start, in a directory of its own. Its record says
    /// starting until it answers with its key in force, and running then.
    /// For mDNS alone it does not run, and when the swarm is switched off
    /// it is ended after the service.
    #[tokio::test]
    async fn the_ledgers_database_runs_while_the_swarm_is_on_and_is_started_before_the_service() {
        use embra_common::tls::test_support::StandInDatabase;
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let mut rig = Rig::new("ledger", "exec sleep 30");
        rig.service_does(&rig.says_its_end("service"));
        let behaviour = rig.says_its_end("ledger");
        let trust = rig.with_ledger(&behaviour).await;
        // What stands in for its API answers nothing until the test says so.
        let up = std::sync::Arc::new(AtomicBool::new(false));
        let said = up.clone();
        let api = StandInDatabase::start(&trust.ca, "wardsondb-ledger.localhost", move |path, _| match (said.load(Ordering::SeqCst), path) {
            (false, _) => (503, "{}".into()),
            (true, "/_health") => (200, "{}".into()),
            (true, _) => (401, "{}".into()),
        })
        .await;
        rig.paths.ledger.port = api.address.port();

        // mDNS alone: the service, and no database.
        rig.network(true, Some("orrery"));
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.ledger_status(), Status::of(ServiceState::Off));
        keeper.tick().await;
        rig.started(1).await;
        assert_eq!((rig.ledger_starts(), rig.ledger_status(), keeper.pids().len()), (0, Status::of(ServiceState::Off), 1));

        // The swarm on: the service that ran for mDNS ends, then the
        // database is started, then the service.
        rig.switch(Switch::On);
        keeper.tick().await;
        rig.started(2).await;
        rig.ticked_until(&mut keeper, "the ledger's database was not started", |rig, _| rig.order().len() >= 4).await;
        assert_eq!(rig.order(), ["service", "service ended", "ledger", "service"]);
        assert_eq!(rig.ledger_status(), Status::of(ServiceState::Starting));
        assert_eq!(keeper.pids().len(), 2);
        let args: Vec<String> = std::fs::read_to_string(rig.dir.join("ledger-args")).unwrap().lines().map(str::to_string).collect();
        assert_eq!(args, ledger_args(&rig.paths.ledger, replication_bind()));
        let files = &rig.paths.ledger.files;
        for file in [&files.api_key, &files.cert, &files.cert_key, &files.client_cert, &files.client_cert_key] {
            assert_eq!(std::fs::metadata(file).unwrap().mode() & 0o7777, 0o440, "{}", file.display());
        }
        assert_eq!(std::fs::metadata(&rig.paths.ledger.data_dir).unwrap().mode() & 0o7777, 0o700, "its directory is its own");
        assert_eq!(trust.asked().len(), 2, "a server's certificate and a client's");

        // It answers, and refuses a request without its key: running.
        up.store(true, Ordering::SeqCst);
        rig.ticked_until(&mut keeper, "the ledger's database was not found running", |rig, _| rig.ledger_status() == Status::of(ServiceState::Running)).await;
        assert_eq!(api.seen.lock().unwrap().last().map(|(path, key)| (path.as_str(), key.is_none())), Some(("/", true)), "asked without its key");
        assert_eq!(rig.ledger_starts(), 1);

        // Switched off: the service ends, then the database, and the
        // service is started again for mDNS alone.
        rig.switch(Switch::Off);
        keeper.tick().await;
        rig.started(3).await;
        assert_eq!(rig.order()[4..], ["service ended", "ledger ended", "service"]);
        assert_eq!((rig.ledger_status(), keeper.pids().len()), (Status::of(ServiceState::Off), 1));
        // On again: files made anew for the new start. The stop waits for
        // the service as well, which the same look started after the
        // database: stopped before it was seen to start, it could end
        // before its trap was set, without a word.
        let first_key = std::fs::read(&files.api_key).unwrap();
        rig.switch(Switch::On);
        rig.ticked_until(&mut keeper, "the ledger's database and the service were not started again", |rig, _| rig.ledger_starts() == 2 && rig.starts() == 4).await;
        assert_ne!(std::fs::read(&files.api_key).unwrap(), first_key);
        keeper.stop().await;
        assert!(keeper.pids().is_empty());
        assert_eq!(rig.order().iter().rev().take(2).map(String::as_str).collect::<Vec<_>>(), ["ledger ended", "service ended"], "the database after the service");
    }

    /// A ledger's database that answers a request without its key is not
    /// left running: it is ended, counted as a start that did not answer,
    /// and after three such starts nothing more is tried. The service is
    /// not held back by it.
    #[tokio::test]
    async fn a_ledgers_database_that_answers_without_its_key_is_ended_and_tried_three_times() {
        use embra_common::tls::test_support::StandInDatabase;
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let mut rig = Rig::new("ledger-open", "exec sleep 30");
        let behaviour = rig.says_its_end("ledger");
        let trust = rig.with_ledger(&behaviour).await;
        let open = StandInDatabase::start(&trust.ca, "wardsondb-ledger.localhost", |_, _| (200, "{}".into())).await;
        rig.paths.ledger.port = open.address.port();
        rig.switch(Switch::On);
        let mut keeper = rig.keeper();
        rig.ticked_until(&mut keeper, "the ledger's database was not given up", |rig, _| rig.ledger_status().state == ServiceState::Halted).await;
        let said = rig.ledger_status().reason.unwrap_or_default();
        assert!(said.contains("the ledger's database ended 3 times before it answered") && said.contains("it answered a request without its key (200): its key file is not in force"), "{said}");
        assert_eq!(rig.ledger_starts(), 3);
        assert_eq!(rig.order().iter().filter(|line| *line == "ledger ended").count(), 3, "each was ended");
        assert_eq!(keeper.pids().len(), 1, "the service runs");
        rig.started(1).await;
        // Nothing more is tried until the setting changes.
        keeper.tick().await;
        keeper.tick().await;
        assert_eq!(rig.ledger_starts(), 3);
        rig.switch(Switch::Off);
        keeper.tick().await;
        rig.switch(Switch::On);
        rig.ticked_until(&mut keeper, "the count did not begin again", |rig, _| rig.ledger_starts() == 4).await;
        keeper.stop().await;
    }

    /// Where what the ledger's database is started with cannot be made
    /// (the trust service does not answer, or its token is not there), the
    /// database is not started and its record says why; an image without
    /// the program says that, at every look. The service is started all
    /// the same.
    #[tokio::test]
    async fn without_its_files_the_ledgers_database_is_not_started_and_the_service_is() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("ledger-none", "exec sleep 30");
        rig.switch(Switch::On);
        let mut keeper = rig.keeper();
        for _ in 0..5 {
            keeper.tick().await;
            let record = rig.ledger_status();
            assert_eq!(record.state, ServiceState::Unavailable);
            assert!(record.reason.as_deref().is_some_and(|why| why.starts_with("this image has no database program (")), "{record:?}");
        }
        rig.started(1).await;
        // The program is there, and nothing mints its files.
        rig.ledger_does("exec sleep 30");
        keeper.tick().await;
        let record = rig.ledger_status();
        assert_eq!(record.state, ServiceState::Unavailable);
        assert!(record.reason.as_deref().is_some_and(|why| why.starts_with("what it is started with could not be made: ")), "{record:?}");
        rig.ticked_until(&mut keeper, "it was tried without end", |rig, _| rig.ledger_status().state == ServiceState::Halted).await;
        assert_eq!(rig.ledger_starts(), 0, "the program was never started");
        assert!(std::fs::metadata(&rig.paths.ledger.data_dir).is_ok_and(|dir| dir.is_dir()), "its directory was made");
        assert_eq!((rig.starts(), keeper.pids().len()), (1, 1));
        // A link in its directory's place is refused.
        let rig = Rig::new("ledger-link", "exec sleep 30");
        rig.ledger_does("exec sleep 30");
        std::fs::create_dir_all(rig.dir.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(rig.dir.join("elsewhere"), &rig.paths.ledger.data_dir).unwrap();
        rig.switch(Switch::On);
        let mut linked = rig.keeper();
        linked.tick().await;
        let record = rig.ledger_status();
        assert!(record.reason.as_deref().is_some_and(|why| why.starts_with("the ledger's directory could not be made ready (") && why.contains("it is no directory")), "{record:?}");
        assert_eq!(std::fs::read_dir(rig.dir.join("elsewhere")).unwrap().count(), 0);
        keeper.stop().await;
        linked.stop().await;
    }

    /// Under `embra.swarm=0`, and with a setting that does not read, the
    /// ledger's database's record says what the swarm's says.
    #[tokio::test]
    async fn the_ledgers_databases_record_says_disabled_and_refused_as_the_swarms_does() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("ledger-record", "exec sleep 30");
        rig.ledger_does("exec sleep 30");
        rig.switch(Switch::On);
        let mut disabled = Keeper::with_paths(false, rig.paths.clone());
        disabled.announce();
        assert_eq!(rig.ledger_status(), Status::because(ServiceState::Disabled, SWITCHED_OFF));
        disabled.tick().await;
        assert_eq!((rig.ledger_status().state, rig.ledger_starts()), (ServiceState::Disabled, 0));
        // A look says so by itself, where nothing was announced before it.
        std::fs::remove_file(&rig.paths.ledger.status).unwrap();
        let mut looked = Keeper::with_paths(false, rig.paths.clone());
        looked.tick().await;
        assert_eq!(rig.ledger_status(), Status::because(ServiceState::Disabled, SWITCHED_OFF));
        std::fs::write(&rig.paths.settings, "swarm=sideways\n").unwrap();
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.ledger_status(), rig.status());
        assert_eq!(rig.ledger_status().state, ServiceState::Unavailable);
        keeper.tick().await;
        assert_eq!((rig.ledger_status(), rig.ledger_starts()), (rig.status(), 0));
        rig.switch(Switch::On);
        let mut on = rig.keeper();
        on.announce();
        assert_eq!(rig.ledger_status(), Status::because(ServiceState::Starting, BEFORE_THE_SERVICES));
    }

    /// The swarm service and the ledger's database, which take other
    /// machines' connections, hold none of embrad's descriptors.
    #[tokio::test]
    async fn the_swarm_service_is_handed_none_of_embrads_descriptors() {
        use crate::supervisor::test_support::{CHILDREN, Passing, passes_on};
        let _children = CHILDREN.lock().await;
        let passing = Passing::new();
        assert!(passes_on(Command::new("/bin/sh"), passing.0).await, "it goes through an exec");
        assert!(!passes_on(swarm_program(Path::new("/bin/sh"), None), passing.0).await);
    }

    /// The keeper stops its service in place. A tick that is dropped while
    /// the stop waits for the service to end (a shutdown signal arrived
    /// meanwhile) leaves the child with the keeper, and the shutdown's own
    /// stop gives it the rest of its grace. Taken out of the keeper first,
    /// the child was dropped with the tick and killed at once, and what
    /// its store had not written yet was lost (the second look,
    /// 2026-12-17).
    #[tokio::test]
    async fn a_stop_that_is_dropped_midway_leaves_the_service_its_grace() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-swarm-stop-midway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ended = dir.join("ended");
        // A service that takes a moment to end on SIGTERM, and says that it ended by itself.
        let script = format!("trap 'sleep 0.4; echo by-itself > {}; exit 0' TERM; echo ready; while :; do sleep 0.05; done", ended.display());
        let mut child = Command::new("/bin/sh").arg("-c").arg(script).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(said.next_line().await.unwrap().as_deref(), Some("ready"));
        let mut keeper = Keeper::with_paths(true, Paths::os());
        keeper.service = Some(Service { child, ready: true });

        // The tick is dropped a moment into the stop.
        assert!(tokio::time::timeout(Duration::from_millis(100), keeper.stop()).await.is_err(), "the service takes longer than that to end");
        assert!(keeper.service.is_some(), "the child is the keeper's still");
        // The shutdown's own stop.
        keeper.stop().await;
        assert!(keeper.service.is_none());
        assert_eq!(std::fs::read_to_string(&ended).unwrap_or_default().trim(), "by-itself", "it ended by itself, inside its grace");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With no setting, and with the setting off, nothing is started and
    /// the status says off; `embra.swarm=0` says disabled whatever the
    /// setting is; a setting that does not read starts nothing and says
    /// why.
    #[tokio::test]
    async fn no_setting_is_off_and_the_kernel_lines_switch_is_disabled() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("off", "exec sleep 30");
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
        rig.switch(Switch::Off);
        keeper.tick().await;
        assert_eq!((rig.status().state, rig.starts()), (ServiceState::Off, 0));

        rig.switch(Switch::On);
        let mut disabled = Keeper::with_paths(false, rig.paths.clone());
        disabled.announce();
        assert_eq!(rig.status(), Status::because(ServiceState::Disabled, SWITCHED_OFF));
        disabled.tick().await;
        assert_eq!((rig.status().state, rig.starts()), (ServiceState::Disabled, 0));

        std::fs::write(&rig.paths.settings, "swarm=perhaps\n").unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.status(), Status::because(ServiceState::Unavailable, "the setting was not taken (swarm=perhaps: neither on nor off)"));
        assert_eq!(rig.starts(), 0);
    }

    /// Switched on, the service is started with its arguments and without
    /// an environment, its directory made first and its own; a later look
    /// finds it answering. Switched off, it is ended.
    #[tokio::test]
    async fn the_service_is_started_when_the_swarm_is_on_and_ended_when_it_is_off() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("on", "exec sleep 30");
        rig.switch(Switch::On);
        // A secret in this process's environment, as embrad's has.
        // SAFETY: the tests that spawn children hold one lock; no other thread reads the environment meanwhile.
        unsafe { std::env::set_var("EMBRA_SWARM_TEST_SECRET", "sk-never") };
        let mut keeper = rig.keeper();
        keeper.tick().await;
        rig.started(1).await;
        unsafe { std::env::remove_var("EMBRA_SWARM_TEST_SECRET") };
        assert_eq!(rig.status(), Status::of(ServiceState::Starting));
        assert_eq!(rig.args(), swarm_args(&rig.paths, true, None));
        let env = std::fs::read_to_string(rig.dir.join("env")).unwrap();
        assert!(!env.contains("EMBRA_SWARM_TEST_SECRET") && !env.contains("sk-never"), "{env}");
        assert!(!env.lines().any(|line| line.starts_with("HOME=") || line.starts_with("PATH=/")), "nothing is handed on: {env}");
        assert_eq!(std::fs::metadata(&rig.paths.data_dir).unwrap().permissions().mode() & 0o777, 0o700, "the service's directory is its own");
        assert_eq!(keeper.pids().len(), 1, "the reaper leaves it to its keeper");

        keeper.tick().await;
        assert_eq!(rig.status().state, ServiceState::Starting, "nothing answers on its port yet");
        let _listening = std::net::TcpListener::bind(("127.0.0.1", rig.paths.port)).unwrap();
        keeper.tick().await;
        assert_eq!(rig.status(), Status::of(ServiceState::Running));
        // The same setting written again starts nothing.
        rig.switch(Switch::On);
        keeper.tick().await;
        assert_eq!((rig.starts(), rig.status().state), (1, ServiceState::Running));

        rig.switch(Switch::Off);
        keeper.tick().await;
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
        assert!(keeper.pids().is_empty(), "the service was ended");
        assert_eq!(rig.starts(), 1);
    }

    /// A service that ends before it answered is started again, three
    /// times in all, and then left until the setting changes. The status
    /// says how it ended.
    #[tokio::test]
    async fn a_service_that_ends_before_it_answers_is_tried_three_times_and_then_left() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("exits", "exit 3");
        rig.switch(Switch::On);
        let mut keeper = rig.keeper();
        // Each end is found by a look, and the same look starts the next.
        rig.ticked_until(&mut keeper, "the service was not left after its third end", |rig, keeper| rig.starts() == 3 && keeper.service.is_none()).await;
        for _ in 0..3 {
            keeper.tick().await;
        }
        assert_eq!(rig.starts(), 3, "nothing more is tried");
        assert_eq!(
            rig.status(),
            Status::because(ServiceState::Halted, "the swarm service ended 3 times before it answered (it ended with status 3); nothing more is tried until the setting changes")
        );
        // The setting changes: tried again, from the first count.
        rig.switch(Switch::Off);
        keeper.tick().await;
        rig.service_does("exec sleep 30");
        rig.switch(Switch::On);
        keeper.tick().await;
        rig.started(4).await;
        assert_eq!(rig.status().state, ServiceState::Starting);
        keeper.stop().await;
    }

    /// A service that answered and ended later is started again and the
    /// count begins anew; an image without the program says so and starts
    /// nothing.
    #[tokio::test]
    async fn a_service_that_ends_after_it_answered_is_started_again() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("again", "exit 0");
        // Each run of the stand-in goes on until the test says it may end.
        rig.service_does(&format!("n=$(($(wc -l < '{dir}/starts')))\nwhile [ ! -e \"{dir}/end-$n\" ]; do sleep 0.01; done", dir = rig.dir.display()));
        rig.switch(Switch::On);
        let listening = std::net::TcpListener::bind(("127.0.0.1", rig.paths.port)).unwrap();
        let mut keeper = rig.keeper();
        // More runs than a service may end before it answered: each of
        // these answered, so each end is the first again.
        for run in 1..=(UNREADY_EXITS_MAX as usize + 2) {
            rig.ticked_until(&mut keeper, "the service was not started again and found answering", |rig, keeper| {
                rig.starts() == run && keeper.service.as_ref().is_some_and(|service| service.ready)
            })
            .await;
            assert_eq!(rig.status().state, ServiceState::Running, "run {run} answered");
            std::fs::write(rig.dir.join(format!("end-{run}")), b"").unwrap();
        }
        keeper.stop().await;
        drop(listening);

        std::fs::remove_file(&rig.paths.program).unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.status(), Status::because(ServiceState::Unavailable, format!("this image has no swarm service ({})", rig.paths.program.display())));
    }

    /// The keeper makes the service's directory and none above it, and
    /// hands the service nothing that is not a directory of that name: a
    /// link there would be made the service's own with whatever it leads
    /// to. Either way nothing is started, and the status says why.
    #[tokio::test]
    async fn the_services_directory_is_made_alone_and_a_link_in_its_place_is_refused() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("dir", "exec sleep 30");
        rig.switch(Switch::On);
        // A link where the directory is to be: to a directory that is not the service's.
        let elsewhere = rig.dir.join("state");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &rig.paths.data_dir).unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        let status = rig.status();
        assert_eq!(status.state, ServiceState::Unavailable);
        assert!(status.reason.as_deref().is_some_and(|why| why.starts_with("the swarm's directory could not be made ready (") && why.ends_with("it is no directory)")), "{status:?}");
        assert_eq!(rig.starts(), 0);
        assert_eq!(std::fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o755, "what the link leads to is left as it was");

        // DATA is not there: the keeper makes no directory above the service's.
        std::fs::remove_file(&rig.paths.data_dir).unwrap();
        std::fs::remove_dir(rig.dir.join("data")).unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().state, ServiceState::Unavailable);
        assert!(!rig.dir.join("data").exists() && rig.starts() == 0);

        // With DATA there the next look makes the directory and starts the service.
        std::fs::create_dir_all(rig.dir.join("data")).unwrap();
        keeper.tick().await;
        rig.started(1).await;
        assert_eq!(rig.status().state, ServiceState::Starting);
        keeper.stop().await;
    }

    /// The first record of a boot is written before the services start
    /// and starts nothing: the brain, which starts after it, never takes a
    /// missing record for a machine without embrad.
    #[tokio::test]
    async fn the_first_record_of_a_boot_is_written_before_the_services_and_starts_nothing() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("announce", "exec sleep 30");
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
        rig.switch(Switch::On);
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.status(), Status::because(ServiceState::Starting, BEFORE_THE_SERVICES));
        assert!(ServiceState::Starting.is_coming());
        assert_eq!(rig.starts(), 0);
        // `main` writes it before `start_all`.
        let main = include_str!("main.rs");
        let (announce, start) = (main.find("supervisor.announce_swarm();").expect("the announce"), main.find("supervisor.start_all()").expect("the services' start"));
        assert!(announce < start, "the swarm's first record comes before the services");
    }

    /// A stand-in for the service's loopback gRPC on the rig's port: its
    /// health check says of mDNS what the test sets, and nothing else is
    /// answered.
    #[derive(Clone, Default)]
    struct Health(std::sync::Arc<std::sync::Mutex<Option<&'static str>>>);

    impl Health {
        /// Served over TLS under a CA of the test's own, whose certificate is
        /// written where the rig's keeper reads the machine's CA; the
        /// service takes the brain, the web console, and a caller without a
        /// certificate, as the swarm service does.
        async fn serve(port: u16, ca_at: &Path) -> Health {
            use embra_common::proto::swarm::swarm_service_server::SwarmServiceServer;
            use embra_common::tls::test_support::{TestCa, Usage};
            let ca = TestCa::new();
            std::fs::create_dir_all(ca_at.parent().unwrap()).unwrap();
            std::fs::write(ca_at, &ca.pem).unwrap();
            let health = Health::default();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            let served = SwarmServiceServer::new(health.clone());
            let callers = embra_common::tls::Callers::OneOfOrNone(vec!["embra-brain".into(), "embra-web".into()]);
            let connections = embra_common::tls::serving(listener, &ca.authority(), &ca.service("embra-swarmd", Usage::Server), callers).unwrap();
            tokio::spawn(embra_common::tonic::transport::Server::builder().add_service(served).serve_with_incoming(connections));
            health
        }

        fn says(&self, word: Option<&'static str>) {
            *self.0.lock().unwrap() = word;
        }
    }

    #[embra_common::tonic::async_trait]
    impl embra_common::proto::swarm::swarm_service_server::SwarmService for Health {
        type AttachStream = embra_common::tonic::codegen::BoxStream<embra_common::proto::swarm::BrainDown>;
        type WatchStream = embra_common::tonic::codegen::BoxStream<embra_common::proto::swarm::WatchFrame>;

        async fn attach(&self, _: Request<embra_common::tonic::Streaming<embra_common::proto::swarm::BrainUp>>) -> Reply<Self::AttachStream> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn send(&self, _: Request<embra_common::proto::swarm::SendRequest>) -> Reply<embra_common::proto::swarm::SendReply> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn control(&self, _: Request<embra_common::proto::swarm::ControlRequest>) -> Reply<embra_common::proto::swarm::ControlReply> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn read(&self, _: Request<embra_common::proto::swarm::ReadRequest>) -> Reply<embra_common::proto::swarm::ReadReply> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn status(&self, _: Request<embra_common::proto::swarm::StatusRequest>) -> Reply<embra_common::proto::swarm::Snapshot> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn ledger(&self, _: Request<embra_common::proto::swarm::LedgerAsk>) -> Reply<embra_common::proto::swarm::LedgerAnswer> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn watch(&self, _: Request<embra_common::proto::swarm::WatchRequest>) -> Reply<Self::WatchStream> {
            Err(GrpcStatus::unimplemented("a stand-in"))
        }
        async fn health_check(&self, _: Request<embra_common::HealthCheckRequest>) -> Reply<embra_common::HealthCheckResponse> {
            let mut details = std::collections::HashMap::from([("phase".to_string(), "off".to_string())]);
            if let Some(word) = *self.0.lock().unwrap() {
                details.insert("mdns".to_string(), word.to_string());
                details.insert("mdns_name".to_string(), "orrery.local".to_string());
            }
            Ok(embra_common::tonic::Response::new(embra_common::HealthCheckResponse { details, ..Default::default() }))
        }
    }

    use embra_common::tonic::{Request, Status as GrpcStatus};
    type Reply<T> = Result<embra_common::tonic::Response<T>, GrpcStatus>;

    /// The service runs while the swarm or mDNS is on, and is told which:
    /// mDNS's name is the operator's for the machine, or for a machine
    /// nobody named `embraos-` and four digits of its CA key's fingerprint,
    /// and without either there is no name and nothing starts for mDNS. A
    /// change of either switch or of the name starts the service again with
    /// what it is to do; both off end it.
    #[tokio::test]
    async fn the_service_runs_while_the_swarm_or_mdns_is_on_and_is_told_which() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("which", "exec sleep 30");
        let mut keeper = rig.keeper();
        // mDNS on, the swarm off, a machine nobody named, and no fingerprint yet.
        rig.network(true, None);
        keeper.tick().await;
        assert_eq!(rig.starts(), 0, "no name to answer to");
        let record = rig.mdns_status();
        assert_eq!((record.state, record.name.as_deref()), (mdns::State::Unavailable, None));
        assert!(record.reason.as_deref().is_some_and(|why| why.contains("ca.id") && why.contains("/network hostname <name>")), "{record:?}");
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
        // The fingerprint names it.
        rig.ca_id(&"1a2b3c4d".repeat(8));
        keeper.tick().await;
        rig.started(1).await;
        assert_eq!(rig.args(), swarm_args(&rig.paths, false, Some("embraos-1a2b.local")));
        assert_eq!(rig.args()[10..], ["--swarm", "off", "--mdns-name", "embraos-1a2b.local", "--mdns-port", "5353", "--consoles", "console:3345:/embraOS"]);
        // The same settings again start nothing.
        keeper.tick().await;
        assert_eq!(rig.starts(), 1);
        // The swarm switched on as well: started again, told both, and its page announced.
        rig.switch(Switch::On);
        keeper.tick().await;
        rig.started(2).await;
        assert_eq!(
            rig.args()[10..18],
            ["--swarm", "on", "--mdns-name", "embraos-1a2b.local", "--mdns-port", "5353", "--consoles", "console:3345:/embraOS,swarm page:3346:/embraOS_Epoch_Swarm"]
        );
        assert_eq!(rig.args()[18..], ledger_flags(&rig.paths.ledger), "and of the ledger's database");
        // The operator names the machine: started again, answering to the name.
        rig.network(true, Some("orrery"));
        keeper.tick().await;
        rig.started(3).await;
        assert_eq!(rig.args()[12..14], ["--mdns-name", "orrery.local"]);
        // The settings cannot be read (a link that leads to itself): that is
        // no change of a switch, and what runs goes on.
        std::fs::remove_file(&rig.paths.network).unwrap();
        std::os::unix::fs::symlink(rig.paths.network.file_name().unwrap(), &rig.paths.network).unwrap();
        keeper.tick().await;
        assert_eq!((rig.starts(), keeper.follow().local()), (3, Some("orrery.local")));
        std::fs::remove_file(&rig.paths.network).unwrap();
        // mDNS off: the swarm's alone.
        rig.network(false, Some("orrery"));
        keeper.tick().await;
        rig.started(4).await;
        assert_eq!(rig.args()[10..12], ["--swarm", "on"]);
        assert_eq!(rig.args()[12..], ledger_flags(&rig.paths.ledger));
        assert_eq!(rig.mdns_status(), mdns::Status::of(mdns::State::Off));
        // Both off: ended, and nothing more is started.
        rig.switch(Switch::Off);
        keeper.tick().await;
        assert!(keeper.pids().is_empty(), "the service was ended");
        assert_eq!((rig.starts(), rig.status()), (4, Status::of(ServiceState::Off)));
    }

    /// While the service runs for mDNS alone the swarm's record says off: it
    /// says the swarm's state, never the service's. mDNS's record says what
    /// the service's health check says of the responder once it answers.
    #[tokio::test]
    async fn the_swarms_record_says_off_while_the_service_runs_for_mdns_alone() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("alone", "exec sleep 30");
        rig.network(true, Some("orrery"));
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
        assert_eq!(rig.mdns_status(), mdns_record(mdns::State::Starting, Some("orrery.local"), Some(BEFORE_THE_SERVICES.to_string())));
        keeper.tick().await;
        rig.started(1).await;
        assert_eq!(rig.status(), Status::of(ServiceState::Off), "the swarm is off");
        assert_eq!(rig.mdns_status(), mdns_record(mdns::State::Starting, Some("orrery.local"), None));
        // The service answers; its health says what the responder does.
        let health = Health::serve(rig.paths.port, &rig.paths.ca).await;
        for (word, state) in [(Some("probing"), mdns::State::Probing), (Some("running"), mdns::State::Running), (Some("conflict"), mdns::State::Conflict), (None, mdns::State::Starting)] {
            health.says(word);
            rig.ticked_until(&mut keeper, "mDNS's record did not follow the service's health", |rig, _| rig.mdns_status().state == state).await;
            assert_eq!(rig.mdns_status(), mdns_record(state, Some("orrery.local"), None), "{word:?}");
            assert_eq!(rig.status(), Status::of(ServiceState::Off), "the swarm's record says the swarm's state alone");
        }
        // A service that cannot start: mDNS's record says why.
        keeper.stop().await;
        std::fs::remove_file(&rig.paths.program).unwrap();
        keeper.tick().await;
        let record = rig.mdns_status();
        assert_eq!((record.state, record.name.as_deref()), (mdns::State::Unavailable, Some("orrery.local")));
        assert_eq!(record.reason, Some(format!("this image has no swarm service ({})", rig.paths.program.display())));
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
    }

    /// `embra.swarm=0` holds mDNS off with the swarm: the responder is part
    /// of the service, which does not start for either, and while mDNS is
    /// switched on its record says why from the first record of the boot
    /// on; switched off, it says off.
    #[tokio::test]
    async fn embra_swarm_0_starts_no_service_and_the_responders_record_says_so() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("held", "exec sleep 30");
        rig.network(true, Some("orrery"));
        rig.switch(Switch::On);
        let mut keeper = Keeper::with_paths(false, rig.paths.clone());
        keeper.tick().await;
        assert_eq!(rig.mdns_status(), mdns_record(mdns::State::Disabled, None, Some(MDNS_SWITCHED_OFF.to_string())));
        assert_eq!((rig.status().state, rig.starts()), (ServiceState::Disabled, 0));
        std::fs::remove_file(&rig.paths.mdns_status).unwrap();
        Keeper::with_paths(false, rig.paths.clone()).announce();
        assert_eq!(rig.mdns_status(), mdns_record(mdns::State::Disabled, None, Some(MDNS_SWITCHED_OFF.to_string())), "from the first record of the boot on");
        assert_eq!(rig.starts(), 0);
        // Settings that cannot be read do not say that it is switched off.
        std::fs::remove_file(&rig.paths.network).unwrap();
        std::fs::create_dir(&rig.paths.network).unwrap();
        keeper.tick().await;
        assert_eq!(rig.mdns_status().state, mdns::State::Disabled, "what was said before holds");
        Keeper::with_paths(false, rig.paths.clone()).announce();
        assert_eq!(rig.mdns_status().state, mdns::State::Disabled, "and at a boot it is held off, whatever they say");
        std::fs::remove_dir(&rig.paths.network).unwrap();
        // mDNS switched off: off, as on any machine that never switched it on.
        rig.network(false, Some("orrery"));
        keeper.tick().await;
        assert_eq!(rig.mdns_status(), mdns::Status::of(mdns::State::Off));
        Keeper::with_paths(false, rig.paths.clone()).announce();
        assert_eq!(rig.mdns_status(), mdns::Status::of(mdns::State::Off));
    }
}
