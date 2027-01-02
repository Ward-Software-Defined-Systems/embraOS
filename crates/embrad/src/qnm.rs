//! The QNM service's keeper (embraOS-QNM, experimental).
//!
//! The service (`embra-qnmd`) works from the sealed soul. It runs while the
//! operator switched it on (`/qnm on`: the brain writes the settings on
//! STATE, `embra_boot::qnm::SETTINGS_PATH`) and a soul is sealed. This
//! keeper follows both at every tick of the reconcile loop: the settings'
//! content, never the file's time, and what stands in the seal's hash file.
//! With the setting off there is no process and no socket. Switched on
//! before a soul is sealed, the service is not started: it has nothing to
//! work from, and it is started once the hash stands. When the seal
//! changes, what ran for the soul before ends and the service starts
//! again, since it reads its soul once.
//!
//! Like the other keepers it never waits: one tick starts the program, a
//! later one finds it answering. The service is no service of the
//! supervisor's list and never a reason to halt: three exits before it
//! answered leave it alone until the setting or the soul changes.
//!
//! One record comes of it (`embra_boot::qnm::STATUS_PATH`): the state, and
//! while the service runs what it said of itself at the last look. The
//! brain, the web console and the swarm service read it, and none of them
//! dials a service the record says is not there.
//!
//! Every look asks the service how far its arena's invariants have moved.
//! Past the bound the service is stopped and started once more with the
//! word to give up the model it used (`--roll-back once`): the service
//! does that itself, in its own directory. This keeper writes nothing
//! there and hashes nothing. Three such starts in a row, with no look
//! between them that found the service in bounds, leave it stopped.
//!
//! The program is started in one place ([`qnm_program`]): without an
//! environment, under a user and a group of its own
//! (`embra_boot::qnm::SERVICE_ID`), and unable to gain a privilege it was
//! not started with. It takes what the brain and the swarm service send
//! it, and the swarm service relays what other machines said: nothing
//! else of the OS runs under that id, and the service reads nothing of
//! the OS but its own token, the CA's certificate and its own directory.
//! The trust service hands it the soul.

use embra_boot::qnm::{self, Said, ServiceState, Standing, Status};
use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
use embra_common::proto::qnm::v1::{HealthRequest, HealthResponse};
use embra_common::tls;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// How long one look waits for the service's answer.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// How often the service may end before it answered.
const UNREADY_EXITS_MAX: u32 = 3;
/// How often in a row the service may be started again for a failed
/// invariant check.
const ROLL_BACKS_MAX: u32 = 3;
// The service writes what it holds when it is told to end: the grace it is stopped with is
// above the time it says it takes.
const _: () = assert!(qnm::ENDS_WITHIN.as_millis() < crate::supervisor::STOP_GRACE.as_millis());

/// How many looks in a row a service that answered before may leave without an answer.
const MISSED_LOOKS_MAX: u32 = 6;
/// How often in a row the service is started again after it fell: after it ended, or stopped
/// answering, though it had answered. One that falls each time something it is told makes its
/// actor fail would otherwise be started, handed its soul and fall again for as long as the
/// machine runs.
const FALLS_MAX: u32 = 3;
/// How many looks a service has to answer after a start for its falls to be counted anew
/// (ten minutes of embrad's looks; an estimate).
const STEADY_LOOKS: u32 = 120;
/// How many looks a service may leave without its first answer before it is ended, which
/// counts as an end before an answer (five minutes of embrad's looks; an estimate: its start
/// waits for the soul and builds the algebra of the soul's graph, which grows with its size).
const FIRST_ANSWER_LOOKS: u32 = 60;
/// How far the arena's invariants may have moved from where they began.
pub(crate) const PSI_RESIDUAL_MAX: f64 = 1e-7;
/// How much of the service's own sentence goes into the record.
const SAID_CHARS_MAX: usize = 300;

const SWITCHED_OFF: &str = "embraOS-QNM is switched off on the kernel line (embra.qnm=0)";
const BEFORE_THE_SERVICES: &str = "it is started once the services run";
const NO_SOUL_YET: &str = "no soul is sealed yet: the service is started once one is";

/// Where the keeper reads and writes; a test passes its own.
#[derive(Clone, Debug)]
pub(crate) struct Paths {
    pub settings: PathBuf,
    pub status: PathBuf,
    pub log: PathBuf,
    pub program: PathBuf,
    /// The service's directory on STATE: made before a start, and the
    /// service's own. The directory above it is root's, with the
    /// operator's settings in it.
    pub store_dir: PathBuf,
    /// The seal's hash on STATE: whether a soul is sealed, and which.
    pub soul_hash: PathBuf,
    /// The user and the group the service runs as ([`service_id`]); `None`
    /// leaves it embrad's own.
    pub id: Option<u32>,
    /// The loopback port the service answers on, and the keeper asks.
    pub port: u16,
    /// Where the service finds its token and the CA's certificate.
    pub tokens_dir: PathBuf,
    /// The trust service, which mints the service's certificate and hands
    /// it the soul.
    pub trust_addr: SocketAddr,
    /// The copy of the machine's CA certificate the service's name is
    /// verified under (`embra_common::tls::CA_PATH`).
    pub ca: PathBuf,
}

impl Paths {
    pub(crate) fn os() -> Self {
        Paths {
            settings: PathBuf::from(qnm::SETTINGS_PATH),
            status: PathBuf::from(qnm::STATUS_PATH),
            log: PathBuf::from(qnm::LOG_PATH),
            program: PathBuf::from(qnm::PROGRAM),
            store_dir: PathBuf::from(qnm::STORE_DIR),
            soul_hash: PathBuf::from(embra_boot::seal::SOUL_HASH_PATH),
            id: service_id(),
            port: qnm::LOOPBACK_PORT,
            tokens_dir: PathBuf::from(tls::TOKENS_DIR),
            trust_addr: tls::TRUST_ADDRESS,
            ca: PathBuf::from(tls::CA_PATH),
        }
    }
}

/// The user and the group embrad starts the service as: the service's own
/// where embrad is root, as PID 1 is. Any other embrad (a development
/// host's, a test's) has no user to give but its own.
pub(crate) fn service_id() -> Option<u32> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    (unsafe { libc::geteuid() } == 0).then_some(qnm::SERVICE_ID)
}

/// What the service is told: its gRPC on loopback alone, the trust service
/// beside it, where its token is and where its own directory is; and after
/// a failed invariant check, once, the word to give up the model it used.
pub(crate) fn qnm_args(paths: &Paths, roll_back: bool) -> Vec<String> {
    let mut args = vec![
        "--grpc".to_string(),
        format!("127.0.0.1:{}", paths.port),
        "--trust-addr".to_string(),
        paths.trust_addr.to_string(),
        "--tokens-dir".to_string(),
        paths.tokens_dir.display().to_string(),
        "--store-dir".to_string(),
        paths.store_dir.display().to_string(),
    ];
    if roll_back {
        args.extend(["--roll-back".to_string(), "once".to_string()]);
    }
    args
}

/// The service's program: without an environment, with none of embrad's
/// descriptors, as the service's own user and group where embrad is root
/// ([`service_id`]), and with `no_new_privs` set, so that nothing it
/// executes gains a privilege through a set-user-id file.
fn qnm_program(program: &Path, id: Option<u32>) -> Command {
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

/// The service's own directory at DATA's root, made for it as the swarm
/// service's is: the service's alone (0700), and not taken where something
/// else stands by its name, since a link would hand the service whatever
/// it leads to. Only the directory itself is given to the service, never
/// what is in it: the service makes everything below, and root follows no
/// path a program of another user could have laid.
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

struct Service {
    child: Child,
    /// It answered on its port once.
    ready: bool,
    /// The looks it answered since this start.
    answered: u32,
    /// The looks since this start that it left without an answer, while it has answered none.
    unanswered: u32,
}

/// The operator's switch, as it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Setting {
    Refused(String),
    Off,
    On,
}

/// What a tick found: the switch, and what stands in the seal's hash file
/// (`None`: no soul is sealed).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Followed {
    setting: Setting,
    soul: Option<String>,
}

fn refused(reason: &str) -> Status {
    Status::because(ServiceState::Unavailable, format!("the settings were not taken ({reason})"))
}

fn ended_words(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("it ended with status {code}"),
        (None, Some(signal)) => format!("it was ended by signal {signal}"),
        (None, None) => "it ended".to_string(),
    }
}

/// What the service answered to one look; `None` without an answer within
/// the look's bound. Over TLS, the service's own name verified under the
/// copy of the machine's CA; embrad shows no certificate, and the service
/// answers a caller without one its health alone.
async fn health(port: u16, ca: &Path) -> Option<HealthResponse> {
    let config = tls::Authority::from_file(ca).and_then(|authority| tls::client_config(&authority, None, tls::ALPN_H2)).ok()?;
    let ask = async {
        let channel = tls::channel(config, SocketAddr::from(([127, 0, 0, 1], port)), tls::QNM_SERVICE, Some(PROBE_TIMEOUT));
        // A few numbers and a sentence, from a program that runs as another user.
        let mut client = QnmServiceClient::new(channel).max_decoding_message_size(64 * 1024);
        Some(client.get_health_and_invariants(HealthRequest {}).await.ok()?.into_inner())
    };
    tokio::time::timeout(PROBE_TIMEOUT, ask).await.ok().flatten()
}

/// What the service said of itself, for the record: its standing, and the
/// sentence it stands by with, which is another program's and is bounded
/// and stripped of what is no printable character before it is written.
fn said_of(health: &HealthResponse) -> Said {
    let standing = if !health.ready {
        Standing::Standby
    } else if health.degraded_baseline_only {
        Standing::Degraded
    } else if health.model_admitted {
        Standing::Admitted
    } else {
        Standing::Unadmitted
    };
    let reason: String = health.standby_reason.chars().filter(|c| !c.is_control()).take(SAID_CHARS_MAX).collect();
    Said {
        standing,
        reason: (standing == Standing::Standby && !reason.trim().is_empty()).then_some(reason),
        generation: health.active_model_generation,
        ring: health.replay_ring_entries,
        nodes: health.active_graph_nodes,
    }
}

/// Whether the arena's invariants moved past the bound, by the service's
/// own figure. A figure that is no number counts as past it.
fn out_of_bounds(health: &HealthResponse) -> bool {
    health.ready && !(health.psi_residual.is_finite() && health.psi_residual <= PSI_RESIDUAL_MAX)
}

pub(crate) struct Keeper {
    /// The kernel line's word (`Cmdline::qnm`).
    enabled: bool,
    paths: Paths,
    followed: Option<Followed>,
    service: Option<Service>,
    unready_exits: u32,
    last_end: String,
    /// The starts in a row that followed a failed invariant check.
    roll_backs: u32,
    /// The next start carries the word to give up the model in use.
    roll_back_next: bool,
    /// The looks in a row that a service which answered before left without an answer.
    missed_looks: u32,
    /// The falls in a row: each an end, or a silence, of a service that had answered, before
    /// it had answered for `steady_looks` looks.
    falls: u32,
    /// The looks a service answers before its falls are counted anew.
    steady_looks: u32,
    /// The looks a service may leave without its first answer.
    first_answer_looks: u32,
    /// What the service said at the last look that it answered.
    said: Option<Said>,
    published: Option<Status>,
}

impl Keeper {
    pub(crate) fn new(enabled: bool) -> Self {
        Self::with_paths(enabled, Paths::os())
    }

    pub(crate) fn with_paths(enabled: bool, paths: Paths) -> Self {
        Keeper { enabled, paths, followed: None, service: None, unready_exits: 0, last_end: String::new(), roll_backs: 0, roll_back_next: false, missed_looks: 0, falls: 0, steady_looks: STEADY_LOOKS, first_answer_looks: FIRST_ANSWER_LOOKS, said: None, published: None }
    }

    /// The service's process, for the reaper to leave alone.
    pub(crate) fn pids(&self) -> Vec<u32> {
        self.service.iter().filter_map(|service| service.child.id()).collect()
    }

    fn follow(&self) -> Followed {
        let setting = match qnm::read_settings(&self.paths.settings) {
            Err(reason) => Setting::Refused(reason),
            Ok(settings) if settings.on => Setting::On,
            Ok(_) => Setting::Off,
        };
        // What stands in the file says which soul is sealed; whether it is
        // the soul's hash is the trust service's to say. A file that cannot
        // be read says nothing: what it said before holds, and a service
        // that runs goes on.
        let soul = match std::fs::read_to_string(&self.paths.soul_hash) {
            Ok(text) => Some(text.trim().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => self.followed.as_ref().and_then(|followed| followed.soul.clone()),
        };
        Followed { setting, soul }
    }

    /// The first record of a boot, written before any service starts: what
    /// the settings ask, with nothing started. The brain starts after this
    /// and never takes a missing record for a machine without embrad.
    pub(crate) fn announce(&mut self) {
        if !self.enabled {
            self.publish(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            return;
        }
        let followed = self.follow();
        self.publish(match (&followed.setting, &followed.soul) {
            (Setting::Refused(reason), _) => refused(reason),
            (Setting::Off, _) => Status::of(ServiceState::Off),
            (Setting::On, None) => Status::because(ServiceState::Waiting, NO_SOUL_YET),
            (Setting::On, Some(_)) => Status::because(ServiceState::Starting, BEFORE_THE_SERVICES),
        });
    }

    /// One look at the settings, the seal and the service. Never waits for
    /// the service to answer longer than one look's bound; ending it takes
    /// its grace at most.
    pub(crate) async fn tick(&mut self) {
        if !self.enabled {
            self.publish(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            return;
        }
        let followed = self.follow();
        if self.followed.as_ref() != Some(&followed) {
            // Another setting, or another soul: what ran for the one
            // before ends, and the counts begin again.
            self.stop().await;
            self.unready_exits = 0;
            self.last_end.clear();
            self.roll_backs = 0;
            self.roll_back_next = false;
            self.missed_looks = 0;
            self.falls = 0;
            self.followed = Some(followed.clone());
        }
        let status = match (&followed.setting, &followed.soul) {
            (Setting::Refused(reason), _) => refused(reason),
            (Setting::Off, _) => Status::of(ServiceState::Off),
            (Setting::On, None) => Status::because(ServiceState::Waiting, NO_SOUL_YET),
            (Setting::On, Some(_)) => self.keep().await,
        };
        self.publish(status);
    }

    /// One look at the service, which runs for what was followed: found
    /// ended, found answering, found out of its bounds, or started. What
    /// it came to, in the record's words.
    async fn keep(&mut self) -> Status {
        self.look_at_the_service();
        crate::native_model::trim_log(&self.paths.log);
        if self.roll_backs > ROLL_BACKS_MAX {
            return Status::because(
                ServiceState::Halted,
                format!("its invariant check failed {ROLL_BACKS_MAX} times in a row, each after it gave up the model it used; nothing more is tried until the setting or the soul changes"),
            );
        }
        if self.falls > FALLS_MAX {
            return Status::because(ServiceState::Halted, self.fell_too_often());
        }
        let mut cannot = None;
        if self.service.is_none() && self.unready_exits < UNREADY_EXITS_MAX {
            cannot = self.start().err();
        }
        let Some(service) = &mut self.service else {
            return match cannot {
                Some(why) => Status::because(ServiceState::Unavailable, why),
                None => Status::because(
                    ServiceState::Halted,
                    format!("the QNM service ended {} times before it answered ({}); nothing more is tried until the setting or the soul changes", self.unready_exits, self.last_end),
                ),
            };
        };
        let was_ready = service.ready;
        let Some(answer) = health(self.paths.port, &self.paths.ca).await else {
            // No answer at this look. One that answered before is not
            // said to be starting for a look it missed; one that leaves
            // look after look without an answer is ended and started
            // again, since its record would say that it runs for good.
            if was_ready {
                self.missed_looks += 1;
                if self.missed_looks > MISSED_LOOKS_MAX {
                    self.falls += 1;
                    warn!(looks = self.missed_looks, in_a_row = self.falls, "qnm: the QNM service stopped answering: it is ended");
                    self.stop().await;
                    self.said = None;
                    self.missed_looks = 0;
                    self.last_end = format!("it stopped answering ({} looks in a row without an answer)", MISSED_LOOKS_MAX + 1);
                    if self.falls > FALLS_MAX {
                        return Status::because(ServiceState::Halted, self.fell_too_often());
                    }
                    return match self.start() {
                        Ok(()) => Status::because(ServiceState::Starting, self.last_end.clone()),
                        Err(why) => Status::because(ServiceState::Unavailable, why),
                    };
                }
            }
            // One that was started and answers no look at all is not said to be starting
            // for good either: it is ended, and that is an end before an answer.
            if !was_ready && let Some(service) = &mut self.service {
                service.unanswered += 1;
                if service.unanswered > self.first_answer_looks {
                    warn!(looks = service.unanswered, "qnm: the QNM service did not answer after its start: it is ended");
                    self.last_end = format!("it did not answer within {} looks of its start", service.unanswered);
                    self.stop().await;
                    self.unready_exits += 1;
                    return Status::because(ServiceState::Starting, self.last_end.clone());
                }
            }
            return match (was_ready, &self.said) {
                (true, Some(said)) => Status::running(said.clone()),
                _ if self.last_end.is_empty() => Status::of(ServiceState::Starting),
                _ => Status::because(ServiceState::Starting, self.last_end.clone()),
            };
        };
        self.missed_looks = 0;
        let Some(service) = &mut self.service else {
            return Status::of(ServiceState::Starting);
        };
        if !service.ready {
            service.ready = true;
            info!(ready = answer.ready, generation = answer.active_model_generation, "qnm: the QNM service answers on its loopback port");
        }
        service.answered = service.answered.saturating_add(1);
        if service.answered >= self.steady_looks {
            // It has answered for long enough: what it fell by before is behind it.
            self.falls = 0;
        }
        if out_of_bounds(&answer) {
            self.roll_backs += 1;
            warn!(
                psi_residual = answer.psi_residual,
                bound = PSI_RESIDUAL_MAX,
                generation = answer.active_model_generation,
                in_a_row = self.roll_backs,
                "qnm: the arena's invariants moved past the bound: the service is started again and gives up the model it used"
            );
            self.stop().await;
            self.said = None;
            self.last_end = format!("its invariant check failed (a drift of {:e} against a bound of {PSI_RESIDUAL_MAX:e})", answer.psi_residual);
            if self.roll_backs > ROLL_BACKS_MAX {
                return Status::because(
                    ServiceState::Halted,
                    format!("its invariant check failed {ROLL_BACKS_MAX} times in a row, each after it gave up the model it used; nothing more is tried until the setting or the soul changes"),
                );
            }
            self.roll_back_next = true;
            return match self.start() {
                Ok(()) => Status::because(ServiceState::Starting, self.last_end.clone()),
                Err(why) => Status::because(ServiceState::Unavailable, why),
            };
        }
        if answer.ready {
            // In bounds while it works: the row of failed checks is over.
            self.roll_backs = 0;
        }
        let said = said_of(&answer);
        self.said = Some(said.clone());
        Status::running(said)
    }

    /// The status's words for a service that is left stopped after its falls.
    fn fell_too_often(&self) -> String {
        format!(
            "it ended or stopped answering again after each of {FALLS_MAX} new starts, each time after it had answered (the last time: {}); nothing more is tried until the setting or the soul changes",
            self.last_end
        )
    }

    fn look_at_the_service(&mut self) {
        let Some(service) = &mut self.service else { return };
        match service.child.try_wait() {
            Ok(Some(status)) => {
                self.last_end = ended_words(status);
                warn!("qnm: the QNM service is gone: {}", self.last_end);
                // One that answered and ended later is started again, and
                // its ends before an answer are counted anew. Its falls
                // are counted too, until it has answered for a while.
                self.unready_exits = if service.ready { 0 } else { self.unready_exits + 1 };
                if service.ready {
                    self.falls += 1;
                }
                self.service = None;
                self.said = None;
            }
            Ok(None) => {}
            Err(e) => warn!("qnm: the QNM service could not be looked at ({e})"),
        }
    }

    /// Starts the service. The error is the sentence the status carries.
    fn start(&mut self) -> Result<(), String> {
        if !self.paths.program.exists() {
            return Err(format!("this image has no QNM service ({})", self.paths.program.display()));
        }
        if let Err(e) = own_directory(&self.paths.store_dir, self.paths.id) {
            return Err(format!("the service's directory could not be made ready ({}: {e})", self.paths.store_dir.display()));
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
        let roll_back = std::mem::take(&mut self.roll_back_next);
        let mut command = qnm_program(&self.paths.program, self.paths.id);
        command.args(qnm_args(&self.paths, roll_back)).stdin(Stdio::null()).stdout(out).stderr(err).kill_on_drop(true);
        match command.spawn() {
            Ok(child) => {
                info!("qnm: started {} (pid {})", self.paths.program.display(), child.id().map_or_else(|| "unknown".to_string(), |pid| pid.to_string()));
                self.service = Some(Service { child, ready: false, answered: 0, unanswered: 0 });
                Ok(())
            }
            Err(e) => {
                self.last_end = format!("it could not be started, {}: {e}", self.paths.program.display());
                warn!("qnm: the QNM service: {}", self.last_end);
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
            info!("qnm: stopping the QNM service");
            crate::supervisor::stop_one(&mut service.child, "the QNM service", crate::supervisor::STOP_GRACE).await;
        }
        self.service = None;
    }

    fn publish(&mut self, status: Status) {
        if self.published.as_ref() == Some(&status) {
            return;
        }
        if let Err(e) = qnm::write_status(&self.paths.status, &status) {
            warn!("qnm: the service's record could not be written to {} ({e})", self.paths.status.display());
        }
        self.published = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_common::proto::qnm::v1::qnm_service_server::{QnmService, QnmServiceServer};
    use embra_common::proto::qnm::v1::{
        CognitiveFrameRequest, CognitiveFrameResponse, ConsolidationRequest, ConsolidationResponse, EpochStateSummary, OutcomeRecord, PreFlightRequest, PreFlightResponse,
        PushWorldDeltasRequest, RecordAck,
    };
    use embra_common::tls::test_support::{TestCa, Usage};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use tonic::{Request, Response};

    struct Rig {
        dir: PathBuf,
        paths: Paths,
    }

    impl Rig {
        /// A stand-in for the service's program, which writes its arguments
        /// and then its process down and then does what `behaviour` says; no
        /// soul sealed and no setting written.
        fn new(tag: &str, behaviour: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("embrad-qnm-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("state")).unwrap();
            std::fs::create_dir_all(dir.join("data")).unwrap();
            // A port nobody listens on until a test does.
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let paths = Paths {
                settings: dir.join("state/qnm/settings"),
                status: dir.join("run/qnm-status"),
                log: dir.join("embra-qnmd.log"),
                program: dir.join("embra-qnmd"),
                store_dir: dir.join("data/qnm"),
                soul_hash: dir.join("state/soul.sha256"),
                id: None,
                port,
                tokens_dir: dir.join("run/trust"),
                trust_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
                ca: dir.join("run/trust/ca.crt"),
            };
            let rig = Rig { dir, paths };
            rig.service_does(behaviour);
            rig
        }

        fn service_does(&self, behaviour: &str) {
            let (traps, rest): (Vec<&str>, Vec<&str>) = behaviour.lines().partition(|line| line.starts_with("trap "));
            let script = format!(
                "#!/bin/sh\n{}\nprintf '%s\\n' \"$@\" > '{dir}/args'\nenv > '{dir}/env'\nprintf '%s\\n' \"$*\" >> '{dir}/starts'\necho $$ >> '{dir}/pids'\n{}\n",
                traps.join("\n"),
                rest.join("\n"),
                dir = self.dir.display()
            );
            std::fs::write(&self.paths.program, script).unwrap();
            std::fs::set_permissions(&self.paths.program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn switch(&self, on: bool) {
            qnm::write_settings(&self.paths.settings, &qnm::Settings { on, ..qnm::Settings::default() }).unwrap();
        }

        fn seal(&self, hash: &str) {
            std::fs::write(&self.paths.soul_hash, format!("{hash}\n")).unwrap();
        }

        fn keeper(&self) -> Keeper {
            Keeper::with_paths(true, self.paths.clone())
        }

        fn status(&self) -> Status {
            qnm::read_status(&self.paths.status).unwrap().expect("the record was written")
        }

        /// What each start was told, in order.
        fn starts(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("starts")).map(|s| s.lines().map(str::to_string).collect()).unwrap_or_default()
        }

        /// Waits until the stand-in said that it started `n` times: a
        /// spawn returns before the program has run a line.
        async fn started(&self, n: usize) {
            while self.starts().len() < n {
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// Waits until every process the keeper holds has written its start
        /// down. A spawn returns before the program has run a line, and a
        /// keeper that stops a stand-in before that line leaves a start that
        /// `starts` never shows: seen once, on a loaded machine.
        async fn written_down(&self, keeper: &Keeper) {
            loop {
                let written = std::fs::read_to_string(self.dir.join("pids")).unwrap_or_default();
                if keeper.pids().iter().all(|pid| written.lines().any(|line| line == pid.to_string())) {
                    return;
                }
                tokio::task::yield_now().await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// Ticks until `done`, which a look or two after a start is. Between
        /// two looks a stand-in that was started gets to write its start down.
        async fn ticked_until(&self, keeper: &mut Keeper, what: &str, done: impl Fn(&Rig, &Keeper) -> bool) {
            for _ in 0..400 {
                keeper.tick().await;
                self.written_down(keeper).await;
                if done(self, keeper) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("{what}: {:?}", self.status());
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A service of the test's own on the keeper's port: it answers the
    /// health the test sets, over TLS under the service's name.
    #[derive(Clone)]
    struct Answers(Arc<Mutex<HealthResponse>>, Arc<std::sync::atomic::AtomicBool>);

    #[tonic::async_trait]
    impl QnmService for Answers {
        async fn push_world_deltas(&self, _: Request<PushWorldDeltasRequest>) -> Result<Response<EpochStateSummary>, tonic::Status> {
            Err(tonic::Status::unimplemented("embrad sends nothing"))
        }
        async fn evaluate_pre_flight(&self, _: Request<PreFlightRequest>) -> Result<Response<PreFlightResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("embrad asks its health alone"))
        }
        async fn query_cognitive_frame(&self, _: Request<CognitiveFrameRequest>) -> Result<Response<CognitiveFrameResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("embrad asks its health alone"))
        }
        async fn record_outcome(&self, _: Request<OutcomeRecord>) -> Result<Response<RecordAck>, tonic::Status> {
            Err(tonic::Status::unimplemented("embrad asks its health alone"))
        }
        async fn get_health_and_invariants(&self, _: Request<HealthRequest>) -> Result<Response<HealthResponse>, tonic::Status> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(tonic::Status::unavailable("it answers nothing now"));
            }
            Ok(Response::new(self.0.lock().unwrap().clone()))
        }
        async fn trigger_consolidation(&self, _: Request<ConsolidationRequest>) -> Result<Response<ConsolidationResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("embrad asks its health alone"))
        }
        async fn health_check(&self, _: Request<embra_common::HealthCheckRequest>) -> Result<Response<embra_common::HealthCheckResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("embrad asks the other call"))
        }
    }

    impl Rig {
        /// Serves `health` on the keeper's port; the returned handle sets
        /// what is answered from then on.
        async fn answering(&self, health: HealthResponse) -> Answers {
            let ca = TestCa::new();
            std::fs::create_dir_all(&self.paths.tokens_dir).unwrap();
            std::fs::write(&self.paths.ca, &ca.pem).unwrap();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.paths.port)).await.unwrap();
            let incoming = tls::serving(listener, &ca.authority(), &ca.service(tls::QNM_SERVICE, Usage::Server), tls::Callers::OneOfOrNone(vec!["embra-brain".into(), "embra-swarmd".into()])).unwrap();
            let answers = Answers(Arc::new(Mutex::new(health)), Arc::default());
            let served = answers.clone();
            tokio::spawn(async move {
                let _ = tonic::transport::Server::builder().add_service(QnmServiceServer::new(served)).serve_with_incoming(incoming).await;
            });
            answers
        }
    }

    fn working(generation: u64, admitted: bool) -> HealthResponse {
        HealthResponse { ready: true, active_model_generation: generation, model_admitted: admitted, psi_residual: 0.0, active_graph_nodes: 180, replay_ring_entries: 14, ..Default::default() }
    }

    /// The service is started in one place, and that place gives it no
    /// environment, the service's own user and group when embrad has them
    /// to give, and no way to a privilege it was not started with. Nothing
    /// in this file reads or writes below the service's directory, and
    /// nothing in it starts another program or samples a device: PID 1
    /// follows two files, asks one question and keeps one child.
    #[test]
    fn the_qnm_service_is_started_in_one_place_as_its_own_user_and_pid_one_does_no_work_for_it() {
        let source = include_str!("qnm.rs");
        let code = source.split("\nmod tests {").next().expect("the code before the tests");
        assert_eq!(code.matches("Command::new(").count(), 1, "one place starts a program here");
        let made = code.split("\nfn qnm_program(program: &Path, id: Option<u32>) -> Command {\n").nth(1).expect("qnm_program").split("\n}\n").next().expect("its body");
        assert!(made.contains("Command::new(program)") && made.contains("command.env_clear();"), "the program, without an environment");
        assert!(made.contains("command.uid(id).gid(id);"), "as the service's own user and group");
        assert!(made.contains("libc::prctl(libc::PR_SET_NO_NEW_PRIVS, set, none, none, none) != 0") && made.contains("return Err(std::io::Error::last_os_error());"), "and a program that could gain a privilege is not started");
        assert_eq!(code.matches("qnm_program(&self.paths.program, self.paths.id)").count(), 1);
        assert_eq!(code.matches(".env(").count(), 0, "no variable is set for it");
        assert!(code.contains("\n            id: service_id(),\n"), "the OS's paths take the id from service_id");
        assert!(code.contains("(unsafe { libc::geteuid() } == 0).then_some(qnm::SERVICE_ID)\n"), "root's embrad gives the service its own id");
        assert_eq!(qnm::SERVICE_ID, 50004);
        assert_ne!(qnm::SERVICE_ID, embra_boot::swarm::SERVICE_ID, "not the swarm service's: that one takes other machines' bytes");
        assert_ne!(qnm::SERVICE_ID, 65534, "and not nobody's: a child the brain starts without privilege runs as nobody and could signal it");
        // What PID 1 does not do for the service.
        for (word, why) in [
            ("gpu_meter", "no device is sampled in the loop"),
            ("Sha256", "nothing is hashed in the loop"),
            ("std::fs::write(", "a record goes through the contract's writer, and nothing is written in the service's directory"),
            ("remove_file", "nothing is removed in the service's directory"),
            ("rename(", "nothing is moved in the service's directory"),
            ("push_world_deltas", "embrad sends the service nothing: it asks its health"),
            ("read_token", "embrad shows the service no token, its own or another's"),
        ] {
            assert!(!code.contains(word), "{word}: {why}");
        }
        assert_eq!(code.matches("std::fs::read_to_string(").count(), 1, "the seal's hash, and no file of the service's");
    }

    /// What embrad passes is what the service's command line takes, and the
    /// word to give up the model in use is passed only when it is meant.
    #[test]
    fn the_flags_embrad_passes_are_the_ones_the_service_takes() {
        let service = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-qnmd/src/config.rs")).expect("embra-qnmd/src/config.rs");
        let known = service.split("let known = [").nth(1).and_then(|rest| rest.split("];").next()).expect("the flags the service knows");
        let plain = qnm_args(&Paths::os(), false);
        assert_eq!(plain, ["--grpc", "127.0.0.1:50004", "--trust-addr", "127.0.0.1:50001", "--tokens-dir", "/run/embra/trust", "--store-dir", "/embra/data/qnm"]);
        let again = qnm_args(&Paths::os(), true);
        assert_eq!(again[plain.len()..], ["--roll-back", "once"]);
        for flag in again.iter().filter(|word| word.starts_with("--")) {
            assert!(known.contains(&format!("\"{flag}\"")), "the service knows no {flag}");
        }
        assert!(service.contains("pub const ROLL_BACK_ONCE: &str = \"once\";"), "the word the flag takes");
    }

    /// With no setting, and with the setting off, nothing is started and
    /// the record says off; `embra.qnm=0` says disabled whatever the
    /// setting is; settings that do not read start nothing and say why.
    #[tokio::test]
    async fn no_setting_is_off_and_the_kernel_lines_switch_is_disabled() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("off", "exec sleep 30");
        rig.seal(&"a".repeat(64));
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.status(), Status::of(ServiceState::Off), "before the services, with no setting");
        keeper.tick().await;
        assert_eq!(rig.status(), Status::of(ServiceState::Off));
        rig.switch(false);
        keeper.tick().await;
        assert_eq!((rig.status().state, rig.starts().len()), (ServiceState::Off, 0));

        rig.switch(true);
        let mut disabled = Keeper::with_paths(false, rig.paths.clone());
        disabled.announce();
        assert_eq!(rig.status(), Status::because(ServiceState::Disabled, SWITCHED_OFF));
        disabled.tick().await;
        assert_eq!((rig.status().state, rig.starts().len()), (ServiceState::Disabled, 0));

        std::fs::write(&rig.paths.settings, "qnm=on\nsteer=on\n").unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.status(), Status::because(ServiceState::Unavailable, "the settings were not taken (steer=on: not a setting this release knows)"));
        assert_eq!(rig.starts().len(), 0, "a record of a later release switches nothing on");
    }

    /// Switched on before a soul is sealed, the service is not started: it
    /// waits, and the record says for what. Once the seal's hash stands it
    /// is started, and when the hash changes what ran for the soul before
    /// ends and the service is started again. Switched off, it ends.
    #[tokio::test]
    async fn switched_on_it_waits_for_a_soul_and_starts_again_when_the_seal_changes() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("soul", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        let mut keeper = rig.keeper();
        keeper.announce();
        assert_eq!(rig.status(), Status::because(ServiceState::Waiting, NO_SOUL_YET));
        keeper.tick().await;
        keeper.tick().await;
        assert_eq!((rig.status().state, rig.starts().len()), (ServiceState::Waiting, 0), "nothing to work from, nothing started");

        rig.seal(&"a".repeat(64));
        keeper.tick().await;
        rig.started(1).await;
        assert_eq!(rig.status().state, ServiceState::Starting);
        let first = keeper.pids();
        keeper.tick().await;
        assert_eq!(keeper.pids(), first, "the same soul: the same process");

        rig.seal(&"b".repeat(64));
        keeper.tick().await;
        // Asked of the keeper before the wait for the new process's first line: where the
        // seal's change went unseen that line never comes.
        assert_ne!(keeper.pids(), first, "another soul: the service reads its soul once, and is started again");
        rig.started(2).await;

        std::fs::remove_file(&rig.paths.soul_hash).unwrap();
        keeper.tick().await;
        assert_eq!((rig.status().state, keeper.pids().len()), (ServiceState::Waiting, 0), "the seal is gone: so is the service");

        rig.seal(&"b".repeat(64));
        keeper.tick().await;
        rig.started(3).await;
        rig.switch(false);
        keeper.tick().await;
        assert_eq!((rig.status(), keeper.pids().len()), (Status::of(ServiceState::Off), 0));
    }

    /// A service that ends before it answered is started again at the next
    /// looks, three times in all, and then left until the setting or the
    /// soul changes: the record says how it ended.
    #[tokio::test]
    async fn a_service_that_ends_before_it_answered_is_left_after_three_times() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("ends", "exit 3");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let mut keeper = rig.keeper();
        rig.ticked_until(&mut keeper, "the service was not given up", |rig, _| rig.status().state == ServiceState::Halted).await;
        assert_eq!(rig.starts().len(), UNREADY_EXITS_MAX as usize);
        assert_eq!(rig.status().reason.as_deref(), Some("the QNM service ended 3 times before it answered (it ended with status 3); nothing more is tried until the setting or the soul changes"));
        for _ in 0..3 {
            keeper.tick().await;
        }
        assert_eq!(rig.starts().len(), UNREADY_EXITS_MAX as usize, "nothing more is tried");

        // Another soul: the count begins again.
        rig.seal(&"b".repeat(64));
        rig.ticked_until(&mut keeper, "the service was not tried again for another soul", |rig, _| rig.starts().len() == 2 * UNREADY_EXITS_MAX as usize && rig.status().state == ServiceState::Halted).await;

        // An image without the program says so and starts nothing.
        std::fs::remove_file(&rig.paths.program).unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.status(), Status::because(ServiceState::Unavailable, format!("this image has no QNM service ({})", rig.paths.program.display())));
    }

    /// While the service answers, the record carries what it said of
    /// itself: standing by with its reason, working without an admitted
    /// model, working with one. The reason is another program's sentence:
    /// bounded, on one line, and without a control character.
    #[tokio::test]
    async fn the_record_carries_what_the_service_said_of_itself() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("said", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let long = format!("the sealed soul is a flat document,\n\u{1b}[31mand embraOS-QNM works from a graph soul {}", "x".repeat(600));
        let answers = rig.answering(HealthResponse { ready: false, degraded_baseline_only: true, standby_reason: long, ..Default::default() }).await;
        let mut keeper = rig.keeper();
        rig.ticked_until(&mut keeper, "the service was not found answering", |rig, _| rig.status().state == ServiceState::Running).await;
        let said = rig.status().said.expect("what it said");
        assert_eq!((said.standing, said.generation), (Standing::Standby, 0));
        let reason = said.reason.expect("why it stands by");
        assert!(reason.starts_with("the sealed soul is a flat document,[31mand embraOS-QNM works from a graph soul x"), "{reason}");
        assert!(reason.chars().count() <= SAID_CHARS_MAX && !reason.chars().any(char::is_control), "{reason}");
        assert!(!rig.status().admitted());

        *answers.0.lock().unwrap() = working(0, false);
        keeper.tick().await;
        assert_eq!(rig.status(), Status::running(Said { standing: Standing::Unadmitted, reason: None, generation: 0, ring: 14, nodes: 180 }));
        *answers.0.lock().unwrap() = working(3, true);
        keeper.tick().await;
        assert_eq!(rig.status(), Status::running(Said { standing: Standing::Admitted, reason: None, generation: 3, ring: 14, nodes: 180 }));
        assert!(rig.status().admitted());
        *answers.0.lock().unwrap() = HealthResponse { degraded_baseline_only: true, ..working(0, false) };
        keeper.tick().await;
        assert_eq!(rig.status().said.map(|said| said.standing), Some(Standing::Degraded));
        assert_eq!(rig.starts().len(), 1, "one process through all of it");
        keeper.stop().await;
    }

    /// A service whose arena moved past the bound, or whose figure is no
    /// number, is stopped and started once more with the word to give up
    /// the model it used; a start that is in bounds again ends the row, and
    /// three such starts in a row leave the service stopped. embrad touches
    /// nothing in the service's directory for it.
    #[tokio::test]
    async fn a_failed_invariant_check_starts_the_service_again_with_the_word_to_give_up_its_model() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("drift", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let answers = rig.answering(working(2, true)).await;
        let mut keeper = rig.keeper();
        rig.ticked_until(&mut keeper, "the service was not found answering", |rig, _| rig.status().state == ServiceState::Running).await;
        assert_eq!(rig.starts(), ["--grpc 127.0.0.1:".to_string() + &rig.paths.port.to_string() + " --trust-addr 127.0.0.1:1 --tokens-dir " + &rig.paths.tokens_dir.display().to_string() + " --store-dir " + &rig.paths.store_dir.display().to_string()]);
        let kept = rig.paths.store_dir.join("kept-by-the-service");
        std::fs::write(&kept, b"the service's own").unwrap();

        *answers.0.lock().unwrap() = HealthResponse { psi_residual: 5e-6, ..working(2, true) };
        keeper.tick().await;
        rig.started(2).await;
        assert!(rig.starts()[1].ends_with(" --roll-back once"), "{:?}", rig.starts());
        assert_eq!(rig.status().state, ServiceState::Starting);
        assert!(rig.status().reason.is_some_and(|why| why.starts_with("its invariant check failed (a drift of 5e-6")));

        // In bounds again: the row is over, and the next start carries no word.
        *answers.0.lock().unwrap() = working(1, true);
        keeper.tick().await;
        assert_eq!((rig.status().state, keeper.roll_backs), (ServiceState::Running, 0));

        // No number at all counts as past the bound, at every look: three
        // starts with the word, and then none.
        *answers.0.lock().unwrap() = HealthResponse { psi_residual: f64::NAN, ..working(1, true) };
        rig.ticked_until(&mut keeper, "the service was not left after three failed checks in a row", |rig, _| rig.status().state == ServiceState::Halted).await;
        assert_eq!(rig.starts().len(), 2 + ROLL_BACKS_MAX as usize);
        assert!(rig.starts()[2..].iter().all(|told| told.ends_with(" --roll-back once")), "{:?}", rig.starts());
        assert_eq!(keeper.pids().len(), 0);
        assert_eq!(rig.status().reason.as_deref(), Some("its invariant check failed 3 times in a row, each after it gave up the model it used; nothing more is tried until the setting or the soul changes"));
        for _ in 0..3 {
            keeper.tick().await;
        }
        assert_eq!(rig.starts().len(), 2 + ROLL_BACKS_MAX as usize, "nothing more is tried");
        assert_eq!(std::fs::read(&kept).unwrap(), b"the service's own", "what is in the service's directory is the service's");
    }

    /// The keeper stops its service in place. A tick that is dropped while
    /// the stop waits for the service to end (a shutdown signal arrived
    /// meanwhile) leaves the child with the keeper, and the shutdown's own
    /// stop gives it the rest of its grace.
    #[tokio::test]
    async fn a_stop_that_is_dropped_midway_leaves_the_service_its_grace() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-qnm-stop-midway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ended = dir.join("ended");
        // A service that takes a moment to end on SIGTERM, and says that it ended by itself.
        let script = format!("trap 'sleep 0.4; echo by-itself > {}; exit 0' TERM; echo ready; while :; do sleep 0.05; done", ended.display());
        let mut child = Command::new("/bin/sh").arg("-c").arg(script).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(said.next_line().await.unwrap().as_deref(), Some("ready"));
        let mut keeper = Keeper::with_paths(true, Paths::os());
        keeper.service = Some(Service { child, ready: true, answered: 0, unanswered: 0 });

        // The tick is dropped a moment into the stop.
        assert!(tokio::time::timeout(Duration::from_millis(100), keeper.stop()).await.is_err(), "the service takes longer than that to end");
        assert!(keeper.service.is_some(), "the child is the keeper's still");
        // The shutdown's own stop.
        keeper.stop().await;
        assert!(keeper.service.is_none());
        assert_eq!(std::fs::read_to_string(&ended).unwrap_or_default().trim(), "by-itself", "it ended by itself, inside its grace");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A service that answered and then answers no look is said to run for
    /// a few looks, and is then ended and started again: a record that says
    /// "running" is not left standing for a process that answers nothing.
    /// One that ends after it answered is started again as well. After
    /// three new starts that each ended so, it is left stopped with the
    /// reason: a service whose actor fails on something it is told again at
    /// each start would otherwise fall for as long as the machine runs.
    #[tokio::test]
    async fn a_service_that_falls_after_it_answered_is_started_again_three_times_and_then_left() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("falls", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let answers = rig.answering(working(0, false)).await;
        let silent = |on: bool| answers.1.store(on, std::sync::atomic::Ordering::SeqCst);
        let mut keeper = rig.keeper();
        let silence = "it stopped answering (7 looks in a row without an answer)";
        for round in 1..=(FALLS_MAX as usize + 1) {
            rig.ticked_until(&mut keeper, "the service did not come to run", |rig, _| rig.status().state == ServiceState::Running).await;
            // The process's own first line, which it writes in its own time.
            rig.started(round).await;
            let running = keeper.pids();
            let last = round > FALLS_MAX as usize;
            if round % 2 == 1 {
                // It falls silent.
                silent(true);
                for look in 1..=MISSED_LOOKS_MAX {
                    keeper.tick().await;
                    assert_eq!((rig.status().state, keeper.pids() == running), (ServiceState::Running, true), "round {round}, look {look}: a look it missed is no end");
                }
                keeper.tick().await;
                silent(false);
                if !last {
                    let status = rig.status();
                    assert_eq!((status.state, status.reason.as_deref()), (ServiceState::Starting, Some(silence)), "round {round}");
                    assert_ne!(keeper.pids(), running, "round {round}: another process");
                }
            } else {
                // It ends, by a signal nobody of embrad sent.
                // SAFETY: a signal to a process this test started and still holds.
                assert_eq!(unsafe { libc::kill(running[0] as libc::pid_t, libc::SIGKILL) }, 0);
                rig.ticked_until(&mut keeper, "the end was not seen", |_, keeper| keeper.pids() != running).await;
                if !last {
                    // The look that saw the end started another, which the stand-in answers for.
                    assert_eq!(keeper.pids().len(), 1, "round {round}: another process: {:?}", rig.status());
                }
            }
            assert_eq!(keeper.falls as usize, round, "round {round}: each is counted");
        }
        let status = rig.status();
        assert_eq!(status.state, ServiceState::Halted, "{status:?}");
        let reason = status.reason.expect("a reason");
        assert!(reason.starts_with("it ended or stopped answering again after each of 3 new starts, each time after it had answered (the last time: ") && reason.ends_with("); nothing more is tried until the setting or the soul changes"), "{reason}");
        assert_eq!((keeper.pids().len(), rig.starts().len()), (0, FALLS_MAX as usize + 1));
        keeper.tick().await;
        assert_eq!((rig.status().state, keeper.pids().len()), (ServiceState::Halted, 0), "nothing more is tried");
        // The operator's switch begins anew.
        rig.switch(false);
        keeper.tick().await;
        rig.switch(true);
        rig.ticked_until(&mut keeper, "the service did not come to run again", |rig, _| rig.status().state == ServiceState::Running).await;
        keeper.stop().await;
    }

    /// A service that is started and answers no look at all is not said to be
    /// starting for good: after its looks it is ended, which counts as an end
    /// before an answer, and after three of those it is left stopped with
    /// the reason.
    #[tokio::test]
    async fn a_service_that_never_answers_is_ended_and_left_after_three_such_starts() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("mute", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let mut keeper = rig.keeper();
        keeper.first_answer_looks = 2;
        for round in 1..=UNREADY_EXITS_MAX as usize {
            keeper.tick().await;
            rig.started(round).await;
            let running = keeper.pids();
            assert_eq!((rig.status().state, running.len()), (ServiceState::Starting, 1), "round {round}");
            keeper.tick().await;
            assert_eq!(keeper.pids(), running, "round {round}: within its looks it is left to start");
            keeper.tick().await;
            assert!(keeper.pids().is_empty(), "round {round}: past them it is ended");
            let status = rig.status();
            assert_eq!((status.state, status.reason.as_deref()), (ServiceState::Starting, Some("it did not answer within 3 looks of its start")), "round {round}");
        }
        keeper.tick().await;
        let status = rig.status();
        assert_eq!(status.state, ServiceState::Halted, "{status:?}");
        assert_eq!(status.reason.as_deref(), Some("the QNM service ended 3 times before it answered (it did not answer within 3 looks of its start); nothing more is tried until the setting or the soul changes"));
        assert_eq!((keeper.pids().len(), rig.starts().len()), (0, UNREADY_EXITS_MAX as usize));
    }

    /// A service that has answered for a while after a start has its falls
    /// behind it: the next one is the first again. Without that, three ends
    /// in a month would leave a service stopped that runs well.
    #[tokio::test]
    async fn a_service_that_answered_for_a_while_has_its_falls_counted_anew() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("steady", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let _answers = rig.answering(working(0, false)).await;
        let mut keeper = rig.keeper();
        keeper.steady_looks = 3;
        for round in 1..=(2 * FALLS_MAX as usize + 2) {
            rig.ticked_until(&mut keeper, "the service did not come to run", |rig, _| rig.status().state == ServiceState::Running).await;
            rig.started(round).await;
            // It answers for as long as makes it steady, and ends then.
            for _ in 0..keeper.steady_looks {
                keeper.tick().await;
            }
            assert_eq!(keeper.falls, 0, "round {round}: what it fell by is behind it");
            let running = keeper.pids();
            // SAFETY: a signal to a process this test started and still holds.
            assert_eq!(unsafe { libc::kill(running[0] as libc::pid_t, libc::SIGKILL) }, 0);
            rig.ticked_until(&mut keeper, "the end was not seen", |_, keeper| keeper.pids() != running).await;
            assert_eq!((keeper.falls, keeper.pids().len()), (1, 1), "round {round}: started again, as after a first fall: {:?}", rig.status());
        }
        keeper.stop().await;
    }

    /// The keeper makes the service's directory the service's own, on
    /// another partition than the operator's settings. A link where it is to
    /// be is refused, and nothing is started: a link there would be made the
    /// service's own with whatever it leads to.
    #[tokio::test]
    async fn the_services_directory_is_its_own_and_a_link_in_its_place_is_refused() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("dir", "trap 'exit 0' TERM\nwhile :; do sleep 0.02; done");
        rig.switch(true);
        rig.seal(&"a".repeat(64));
        let elsewhere = rig.dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &rig.paths.store_dir).unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        let status = rig.status();
        assert_eq!(status.state, ServiceState::Unavailable);
        assert!(status.reason.as_deref().is_some_and(|why| why.starts_with("the service's directory could not be made ready (") && why.ends_with("it is no directory)")), "{status:?}");
        assert_eq!(rig.starts().len(), 0);
        assert_eq!(std::fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o755, "what the link leads to is left as it was");

        std::fs::remove_file(&rig.paths.store_dir).unwrap();
        keeper.tick().await;
        rig.started(1).await;
        let mode = |path: &Path| std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&rig.paths.store_dir), 0o700);
        // In the OS the settings are on STATE and the service's directory at DATA's root: the service writes nothing near the settings.
        let os = Paths::os();
        assert!(os.settings.starts_with("/embra/state") && os.store_dir.parent() == Some(Path::new("/embra/data")), "{os:?}");
        keeper.stop().await;
    }
}
