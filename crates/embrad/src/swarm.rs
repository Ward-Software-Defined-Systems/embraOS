//! The swarm service's keeper (embraOS-Epoch-Swarm, experimental).
//!
//! The swarm service (`embra-swarmd`) is the one program of the OS that
//! talks to other embraOS instances. It runs only while the operator
//! switched the swarm on: the brain writes the setting on STATE
//! (`embra_boot::swarm::SETTINGS_PATH`), and this keeper follows it at
//! every tick of the reconcile loop. Off means no process and no socket.
//!
//! Like the model server's keeper it never waits: one tick starts the
//! program, a later one finds it answering. It compares the setting's
//! content, never the file's time. The service is no service of the
//! supervisor's list and never a reason to halt: three exits before it
//! answered leave it alone until the setting changes.
//!
//! The program is started in one place ([`swarm_program`]): without an
//! environment, under a user and a group of its own
//! (`embra_boot::swarm::SERVICE_ID`), and unable to gain a privilege it
//! was not started with. It listens to other machines, and it holds an
//! epoch's key in memory: nothing else of the OS runs under that id, so no
//! other process that is not root's can signal or trace it.

use embra_boot::swarm::{self, ServiceState, Status, Switch};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// How long one look waits for the service's port.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// How often the service may end before it answered.
const UNREADY_EXITS_MAX: u32 = 3;

const SWITCHED_OFF: &str = "the swarm is switched off on the kernel line (embra.swarm=0)";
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
/// ports for the bus and the links, trustd beside it, its directory. The
/// links are the one listener of the OS that other machines call besides
/// the web console; the service binds them on every interface itself.
pub(crate) fn swarm_args(paths: &Paths) -> Vec<String> {
    vec![
        "--grpc".to_string(),
        format!("127.0.0.1:{}", paths.port),
        "--link-port".to_string(),
        swarm::LINK_PORT.to_string(),
        "--bus-port".to_string(),
        swarm::BUS_PORT.to_string(),
        "--trustd-url".to_string(),
        "http://127.0.0.1:50001".to_string(),
        "--data-dir".to_string(),
        paths.data_dir.display().to_string(),
    ]
}

/// The service's program: without an environment, as the service's own
/// user and group where embrad is root ([`service_id`]), and with
/// `no_new_privs` set, so that nothing it executes gains a privilege
/// through a set-user-id file.
fn swarm_program(program: &Path, id: Option<u32>) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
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

/// What the setting said at a tick.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Followed {
    Refused(String),
    Off,
    On,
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
        Keeper { enabled, paths, followed: None, service: None, unready_exits: 0, last_end: String::new(), published: None }
    }

    /// The service's process, for the reaper to leave alone.
    pub(crate) fn pids(&self) -> Vec<u32> {
        self.service.as_ref().and_then(|service| service.child.id()).into_iter().collect()
    }

    fn settings(&self) -> Followed {
        match swarm::read_settings(&self.paths.settings) {
            Err(reason) => Followed::Refused(reason),
            Ok(Switch::Off) => Followed::Off,
            Ok(Switch::On) => Followed::On,
        }
    }

    /// The first record of a boot, written before any service starts: what
    /// the setting asks, with nothing started. The brain starts after this
    /// and never takes a missing record for a machine without embrad.
    pub(crate) fn announce(&mut self) {
        if !self.enabled {
            self.publish(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            return;
        }
        match self.settings() {
            Followed::Refused(reason) => self.publish(Status::because(ServiceState::Unavailable, format!("the setting was not taken ({reason})"))),
            Followed::Off => self.publish(Status::of(ServiceState::Off)),
            Followed::On => self.publish(Status::because(ServiceState::Starting, BEFORE_THE_SERVICES)),
        }
    }

    /// One look at the setting and at the service. Never waits for the
    /// service to answer; ending it takes its grace at most.
    pub(crate) async fn tick(&mut self) {
        if !self.enabled {
            self.publish(Status::because(ServiceState::Disabled, SWITCHED_OFF));
            return;
        }
        let followed = self.settings();
        if self.followed.as_ref() != Some(&followed) {
            // Another setting: what ran for the one before ends, and the
            // count begins again.
            self.stop().await;
            self.unready_exits = 0;
            self.last_end.clear();
            self.followed = Some(followed.clone());
        }
        match followed {
            Followed::Refused(reason) => {
                self.publish(Status::because(ServiceState::Unavailable, format!("the setting was not taken ({reason})")));
                return;
            }
            Followed::Off => {
                self.publish(Status::of(ServiceState::Off));
                return;
            }
            Followed::On => {}
        }
        self.look_at_the_service().await;
        crate::native_model::trim_log(&self.paths.log);
        let mut cannot = None;
        if self.service.is_none() && self.unready_exits < UNREADY_EXITS_MAX {
            cannot = self.start().err();
        }
        let status = match (&self.service, cannot) {
            (Some(service), _) if service.ready => Status::of(ServiceState::Running),
            // A start after an exit says how the run before ended.
            (Some(_), _) if self.last_end.is_empty() => Status::of(ServiceState::Starting),
            (Some(_), _) => Status::because(ServiceState::Starting, self.last_end.clone()),
            (None, Some(why)) => Status::because(ServiceState::Unavailable, why),
            (None, None) => Status::because(
                ServiceState::Halted,
                format!("the swarm service ended {} times before it answered ({}); nothing more is tried until the setting changes", self.unready_exits, self.last_end),
            ),
        };
        self.publish(status);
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

    /// Starts the service. The error is the sentence the status carries.
    fn start(&mut self) -> Result<(), String> {
        if !self.paths.program.exists() {
            return Err(format!("this image has no swarm service ({})", self.paths.program.display()));
        }
        // The service's directory on DATA: its own, and nobody else's to
        // read. This one directory is made, never one above it: DATA is
        // there, and a directory above made here would be closed to the
        // service that has to pass it.
        let made = (|| {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            match std::fs::DirBuilder::new().mode(0o700).create(&self.paths.data_dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            // What is there by that name is a directory itself: a link
            // would hand the service whatever it leads to.
            if !std::fs::symlink_metadata(&self.paths.data_dir)?.is_dir() {
                return Err(std::io::Error::other("it is no directory"));
            }
            std::fs::set_permissions(&self.paths.data_dir, std::fs::Permissions::from_mode(0o700))?;
            match self.paths.id {
                Some(id) => std::os::unix::fs::chown(&self.paths.data_dir, Some(id), Some(id)),
                None => Ok(()),
            }
        })();
        if let Err(e) = made {
            return Err(format!("the swarm's directory could not be made ready ({}: {e})", self.paths.data_dir.display()));
        }
        // embrad opens the log and hands it over: the service has no place
        // of its own to write one. The run before is kept beside it, and
        // this one is opened to append, so that it can be cut back while
        // the service writes (`trim_log`): the log is on a tmpfs.
        let log = crate::supervisor::service_log(&self.paths.log).and_then(|_| std::fs::OpenOptions::new().append(true).open(&self.paths.log));
        let (out, err) = match log.and_then(|file| Ok((file.try_clone()?, file))) {
            Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let mut command = swarm_program(&self.paths.program, self.paths.id);
        command.args(swarm_args(&self.paths)).stdin(Stdio::null()).stdout(out).stderr(err).kill_on_drop(true);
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
    /// gets.
    pub(crate) async fn stop(&mut self) {
        if let Some(mut service) = self.service.take() {
            info!("swarm: stopping the swarm service");
            crate::supervisor::stop_one(&mut service.child, "the swarm service", crate::supervisor::STOP_GRACE).await;
        }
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
    /// ports, the trust service beside it, its directory on DATA. No flag
    /// names an address for the gRPC but loopback.
    #[test]
    fn the_swarm_service_is_told_to_serve_this_machine_on_loopback_alone() {
        assert_eq!(
            swarm_args(&Paths::os()),
            ["--grpc", "127.0.0.1:50003", "--link-port", "3347", "--bus-port", "3346", "--trustd-url", "http://127.0.0.1:50001", "--data-dir", "/embra/data/swarm"]
        );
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
            // A port nobody listens on until a test does.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let paths = Paths {
                settings: dir.join("state/swarm/settings"),
                status: dir.join("run/swarm-status"),
                log: dir.join("embra-swarmd.log"),
                program: dir.join("embra-swarmd"),
                data_dir: dir.join("data/swarm"),
                id: None,
                port,
            };
            // DATA is there, as on the OS: the keeper makes the service's directory in it.
            std::fs::create_dir_all(dir.join("data")).unwrap();
            let rig = Rig { dir, paths };
            rig.service_does(behaviour);
            rig
        }

        fn service_does(&self, behaviour: &str) {
            let script =
                format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{dir}/args'\nenv > '{dir}/env'\necho started >> '{dir}/starts'\n{behaviour}\n", dir = self.dir.display());
            std::fs::write(&self.paths.program, script).unwrap();
            std::fs::set_permissions(&self.paths.program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn switch(&self, switch: Switch) {
            swarm::write_settings(&self.paths.settings, switch).unwrap();
        }

        fn keeper(&self) -> Keeper {
            Keeper::with_paths(true, self.paths.clone())
        }

        fn status(&self) -> Status {
            swarm::read_status(&self.paths.status).unwrap().expect("a status was written")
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
        assert_eq!(std::fs::read_to_string(rig.dir.join("args")).unwrap().lines().collect::<Vec<_>>(), swarm_args(&rig.paths));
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
}
