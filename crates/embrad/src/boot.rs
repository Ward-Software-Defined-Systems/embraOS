//! The A/B boot as embrad sees it: the status file `system_status` and
//! `/update status` take the state from (`/run/embra/boot-status`), and the
//! one write embrad makes to the EFI System Partition, once every service is
//! healthy: a trial boot confirmed, or a slot marked that was started
//! without a trial and came up whole.
//!
//! GRUB boots a staged slot with `embra.trial=1` on the kernel line while
//! the slot has tries left (`grub.cfg.in`). A boot that halts before the
//! confirmation consumes a try, which is the point; a boot that reaches it
//! makes the slot the default from then on, unless the operator rolled it
//! back while it came up. An ordinary boot, of a slot that is marked, reads
//! the block for the status and writes nothing.

use embra_boot::{BootMode, BootState, Cmdline, Release, esp, partitions, slot};
use std::fmt;
use std::io;
use std::path::Path;
use tracing::{error, info, warn};

/// The status file: the boot crate's path, which every reader opens and the
/// updater rewrites.
pub const STATUS_PATH: &str = embra_boot::status::STATUS_PATH;

/// The database's engine marker inside its data directory.
pub const ENGINE_MARKER: &str = ".engine";

/// Removes an empty engine marker, and says whether it did.
///
/// WardSONDB writes `<data dir>/.engine` on the first boot of a DATA
/// partition with one `fs::write` and no fsync, so a stop before the page
/// cache reached the disk (the VM killed within half a minute of its first
/// boot; the first headless boot test of 2026-11-05 did exactly that) leaves
/// the file created and empty, and the database refuses to open: "created
/// with engine '' but 'fjall' was requested". An empty marker guards
/// nothing, so it is removed and the database writes it again. A marker
/// with content, a missing one and a missing directory are left alone.
pub fn remove_empty_engine_marker(data_dir: &Path) -> io::Result<bool> {
    let marker = data_dir.join(ENGINE_MARKER);
    let meta = match std::fs::metadata(&marker) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || meta.len() != 0 {
        return Ok(false);
    }
    std::fs::remove_file(&marker)?;
    Ok(true)
}

/// What a boot made of the console login's record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginReset {
    /// The kernel line does not ask for it: the record stays.
    NotAsked,
    /// The record is gone: the next console is asked to set a passphrase.
    Removed,
    /// Asked for, and there was no record.
    NoneThere,
    /// Asked for, and the record could not be removed (why).
    Failed(String),
}

/// Removes the console login's record when the kernel line says
/// `embra.loginreset=1`: the way back for a forgotten passphrase, from the
/// boot menu's Diagnostics submenu. Called before any service starts, so no
/// console reads the record that is being removed.
pub fn forget_console_login(cmdline: &Cmdline, dir: &Path) -> LoginReset {
    if !cmdline.login_reset() {
        return LoginReset::NotAsked;
    }
    match embra_boot::console_login::remove(dir) {
        Ok(true) => LoginReset::Removed,
        Ok(false) => LoginReset::NoneThere,
        Err(e) => LoginReset::Failed(e.to_string()),
    }
}

/// The line both consoles are shown for a reset, or none when none was
/// asked for.
pub fn login_reset_line(outcome: &LoginReset) -> Option<String> {
    match outcome {
        LoginReset::NotAsked => None,
        LoginReset::Removed => Some(
            "the console passphrase is forgotten (embra.loginreset=1): the first console that attaches is asked to set a new one".to_string(),
        ),
        LoginReset::NoneThere => Some("embra.loginreset=1: no console passphrase was set on this machine; nothing to forget".to_string()),
        LoginReset::Failed(why) => Some(format!("embra.loginreset=1: the console passphrase could not be forgotten ({why}); it stays as it was")),
    }
}

/// Where the confirmation stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Confirmed {
    /// The services are not up yet.
    Pending,
    /// A trial boot, confirmed: the slot is the default now.
    Yes,
    /// Not a trial boot (or a boot without a slot): nothing to confirm.
    NotNeeded,
    /// A trial boot the operator rolled back before every service was
    /// healthy: the slot before it is the default.
    RolledBack,
    /// A trial boot whose confirmation could not be written; GRUB retries
    /// while tries last, then falls back.
    Failed(String),
}

impl fmt::Display for Confirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Confirmed::Pending => write!(f, "pending"),
            Confirmed::Yes => write!(f, "yes"),
            Confirmed::NotNeeded => write!(f, "not-needed"),
            Confirmed::RolledBack => write!(f, "rolled-back"),
            Confirmed::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

/// The status file's text: `key=value` lines. The slot is `-` on a boot
/// without one; the grubenv fields appear once the block was read.
pub fn status_text(
    cmdline: &Cmdline,
    mode: BootMode,
    confirmed: &Confirmed,
    state: Option<&BootState>,
    release: Option<&Release>,
) -> String {
    let mut out = String::new();
    let slot = cmdline.slot().ok().flatten().map(|s| s.to_string()).unwrap_or_else(|| "-".into());
    out.push_str(&format!("slot={slot}\n"));
    out.push_str(&format!("trial={}\n", u8::from(cmdline.trial())));
    out.push_str(&format!("mode={}\n", mode.name()));
    out.push_str(&format!("confirmed={confirmed}\n"));
    if let Some(r) = release {
        out.push_str(&format!("version={}\nbuild_id={}\narch={}\nengine={}\nbuilt={}\n", r.version, r.build_id, r.arch, r.engine, r.built));
    }
    if let Some(st) = state {
        out.push_str(&embra_boot::status::state_lines(st));
    }
    out
}

/// Write the status file whole (the updater rewrites its A/B lines in a
/// running boot, so a write is never seen in part); a failure is logged,
/// never fatal.
pub fn write_status(cmdline: &Cmdline, mode: BootMode, confirmed: &Confirmed, state: Option<&BootState>, release: Option<&Release>) {
    let text = status_text(cmdline, mode, confirmed, state, release);
    if let Err(e) = embra_boot::status::write_whole(Path::new(STATUS_PATH), &text) {
        warn!("boot status could not be written to {STATUS_PATH}: {e}");
    }
}

/// What a boot says of its disk on a machine that holds more than one with
/// the layout; nothing on a machine with one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskNote {
    /// The boot menu named its disk, and the partitions in use are that disk's.
    Told(String),
    /// The partitions in use were taken by name, from the one such disk that
    /// was there when the initramfs looked, or are those of a disk with a
    /// copy beside it: either may not be the one that was started.
    Untold(String),
}

/// `menu_disk` is the disk that holds the partition the boot menu named
/// (`embra.esp=`), when the line names one and one disk holds it; `root` the
/// disk the root filesystem is on; `carrying` every disk with a partition
/// named like the ESP.
pub fn disk_note(menu_disk: Option<&str>, root: Option<&str>, carrying: &[String]) -> Option<DiskNote> {
    let root = root?;
    if carrying.len() < 2 {
        return None;
    }
    let all = carrying.join(", ");
    Some(if menu_disk == Some(root) {
        DiskNote::Told(format!(
            "{} disks here carry the embraOS layout ({all}); this boot's partitions are {root}'s, the disk its boot menu was read from",
            carrying.len()
        ))
    } else {
        DiskNote::Untold(format!(
            "{} disks here carry the embraOS layout ({all}), and this boot could not tell which one it was started from: its partitions are {root}'s. {}",
            carrying.len(),
            partitions::MENU_REMEDY
        ))
    })
}

/// [`disk_note`] of this machine, into the log.
fn say_of_the_disk(cmdline: &Cmdline) {
    use partitions::BootDisk;
    let menu_disk = cmdline.boot_partition().and_then(|identifier| {
        match partitions::boot_disk_in(Path::new(partitions::SYS_CLASS_BLOCK), Path::new(partitions::SYS_BLOCK), identifier) {
            BootDisk::Named(disk) => Some(disk),
            // A copy of the disk beside it, or no such partition: the menu's word names no one disk.
            BootDisk::NamedOnSeveral { .. } | BootDisk::NotFound => None,
        }
    });
    match disk_note(menu_disk.as_deref(), partitions::root_disk().as_deref(), &partitions::disks_with(slot::ESP_PARTITION)) {
        Some(DiskNote::Told(line)) => info!("{line}"),
        Some(DiskNote::Untold(line)) => warn!("{line}"),
        None => {}
    }
}

/// The kernel's two switches that leave a record when a program dies of a
/// fault, under `/proc/sys`. `kernel/print-fatal-signals` is every
/// architecture's: a line with the signal, the program and the thread, and
/// the registers, for a signal that would dump core. `debug/exception-trace`
/// names the fault and the library it happened in; x86 has it on, arm64 has
/// it off, and without it the kernel of an Arm machine says nothing at all
/// when a process is lost to a trap or a bad address.
pub const FATAL_SIGNAL_SWITCHES: [&str; 2] = ["kernel/print-fatal-signals", "debug/exception-trace"];

/// Both switches turned on under `proc_sys`. What comes back is each switch
/// that could not be written, with the reason: a kernel without one of the
/// files is a record that is not kept, never a boot that fails.
pub fn record_fatal_signals_in(proc_sys: &Path) -> Vec<(&'static str, io::Error)> {
    FATAL_SIGNAL_SWITCHES
        .iter()
        .filter_map(|name| std::fs::write(proc_sys.join(name), "1\n").err().map(|e| (*name, e)))
        .collect()
}

/// The kernel's link protections, under `/proc/sys`, each with the value
/// it is given. In a directory every user may write that has the sticky
/// bit (`/tmp`, `/dev/shm`): a link is followed only by its owner or when
/// it is the directory owner's (`protected_symlinks`), and a file or a
/// FIFO another user made there is not opened with `O_CREAT`
/// (`protected_regular`, `protected_fifos`; 2 covers a directory a group
/// may write as well). Everywhere: a hard link is made only to a file its
/// maker owns or may read and write (`protected_hardlinks`). The kernel's
/// own default for all four is off; a distribution's sysctl files turn
/// them on, and this image has none.
pub const LINK_PROTECTIONS: [(&str, &str); 4] =
    [("fs/protected_symlinks", "1"), ("fs/protected_hardlinks", "1"), ("fs/protected_fifos", "2"), ("fs/protected_regular", "2")];

/// The protections turned on under `proc_sys`. What comes back is each
/// that could not be written, with the reason.
pub fn protect_links_in(proc_sys: &Path) -> Vec<(&'static str, io::Error)> {
    LINK_PROTECTIONS
        .iter()
        .filter_map(|(name, value)| std::fs::write(proc_sys.join(name), format!("{value}\n")).err().map(|e| (*name, e)))
        .collect()
}

/// PID 1's own call, once at boot, before any service: root writes
/// nothing through a link, and opens no file, that a program of another
/// user left in a directory every user may write.
pub fn protect_links() {
    let failed = protect_links_in(Path::new("/proc/sys"));
    for (name, e) in &failed {
        warn!("the kernel's link protections: /proc/sys/{name} could not be set ({e})");
    }
    if failed.is_empty() {
        info!("the kernel follows no link and opens no file that another user left in a directory every user may write");
    }
}

/// Ctrl+Alt+Del at the machine's keyboard comes to PID 1. Left to itself
/// the kernel restarts the machine on the spot, whatever is being written.
/// With this call it sends PID 1 a SIGINT, which is an orderly restart once
/// the services run (`reconcile`): they are stopped first. Until then,
/// and in a maintenance boot, nothing waits for that signal and the kernel
/// drops it, so no job is cut.
pub fn take_ctrl_alt_del() {
    if std::process::id() != 1 {
        return;
    }
    // SAFETY: reboot(2) with the command that switches the keys over and
    // nothing else; it takes no argument and returns.
    if unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_CAD_OFF) } != 0 {
        warn!("Ctrl+Alt+Del still restarts the machine at once ({})", io::Error::last_os_error());
    }
}

/// The kernel's switch that passes a route by whose card has no link, for
/// IPv4 and for IPv6, under `/proc/sys`; `all` is every card, one that
/// comes later among them. Off, which is the kernel's default, the route of
/// a card whose cable was pulled goes on taking what the next best card
/// would carry.
pub const DEAD_LINK_SWITCHES: [&str; 2] = ["net/ipv4/conf/all/ignore_routes_with_linkdown", "net/ipv6/conf/all/ignore_routes_with_linkdown"];

/// Both turned on under `proc_sys`; each that could not be, with the reason.
pub fn pass_dead_links_by_in(proc_sys: &Path) -> Vec<(&'static str, io::Error)> {
    DEAD_LINK_SWITCHES.iter().filter_map(|name| std::fs::write(proc_sys.join(name), "1\n").err().map(|e| (*name, e))).collect()
}

/// PID 1's own call, once at boot, before any card is set up.
pub fn pass_dead_links_by() {
    for (name, e) in pass_dead_links_by_in(Path::new("/proc/sys")) {
        warn!("routes over a card without a link: /proc/sys/{name} could not be set ({e})");
    }
}

/// PID 1's own call, once at boot, before any service: the display
/// console's renderer died on a machine and nothing on it said of what
/// (the kernel's log is where the tools read it, `system_logs`).
pub fn record_fatal_signals() {
    let failed = record_fatal_signals_in(Path::new("/proc/sys"));
    for (name, e) in &failed {
        warn!("the kernel's record of fatal signals: /proc/sys/{name} could not be set ({e})");
    }
    if failed.len() < FATAL_SIGNAL_SWITCHES.len() {
        info!("a program that dies of a fault leaves a line in the kernel's log ({} of {} switches set)", FATAL_SIGNAL_SWITCHES.len() - failed.len(), FATAL_SIGNAL_SWITCHES.len());
    }
}

/// The ports embraOS's own services listen on, each on this machine: the
/// web console (3345), the swarm's page and bus (3346), its links (3347)
/// and the ledger's database's replication port (3348), the database
/// (8090), the ledger's database's API (8092), mDNS's (5353, the swarm
/// service's responder, `embra_boot::mdns::PORT`), apid's REST port (8443),
/// apid, trustd and the brain (50000, 50001, 50002), and the swarm service's
/// loopback port (50003). The native models' server has none: it listens on
/// a socket's file (`embra_boot::native_model::SOCKET_PATH`). The last four lie in the
/// kernel's range of the ports it gives a client's connection (32768 to
/// 60999 unless the machine says otherwise). A client that dials one of
/// them while its service is not listening can be given that very port as
/// its own: the connection reaches itself, and once closed it keeps the
/// port for a minute (TIME_WAIT), in which the service is refused it. A
/// restarted brain was refused 50002 that way, `Address already in use`
/// for a minute, while embrad's health check dialled it. The kernel gives a
/// reserved port to no client.
pub const LISTENED_PORTS: [u16; 13] = [
    embra_boot::web::CONSOLE_PORT,
    embra_boot::web::SWARM_PORT,
    embra_boot::swarm::LINK_PORT,
    embra_boot::swarm::LEDGER_REPLICATION_PORT,
    embra_boot::mdns::PORT,
    8090,
    embra_boot::swarm::LEDGER_PORT,
    8443,
    50000,
    50001,
    50002,
    embra_boot::swarm::LOOPBACK_PORT,
    embra_common::tls::QNM_PORT,
];

/// The kernel's list of the ports it gives no client, under `/proc/sys`.
pub const RESERVED_PORTS: &str = "net/ipv4/ip_local_reserved_ports";

/// The directories on DATA no user but root reads: the database's files,
/// and the backups, each of which carries STATE and with it the CA's key.
/// The database and the updater make them with the default mode, which
/// every user may read.
pub const CLOSED_DIRS: [&str; 2] = [crate::supervisor::DATABASE_DIR, "/embra/data/backups"];

/// One directory made root's alone: made 0700 when absent (its parent is
/// there), and closed to 0700, root's where embrad is root, when it is. A
/// link in its place is refused, and what it leads to is left as it was.
pub(crate) fn close_dir(dir: &Path, as_root: bool) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("it is no directory: a link in its place is refused"));
    }
    if as_root {
        std::os::unix::fs::chown(dir, Some(0), Some(0))?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// PID 1's call, at every boot before any service: [`CLOSED_DIRS`] made
/// root's alone. One that cannot be closed is said; the boot goes on.
pub fn close_private_dirs() {
    for dir in CLOSED_DIRS {
        match close_dir(Path::new(dir), true) {
            Ok(()) => {}
            Err(e) => warn!("{dir} could not be closed to every user but root ({e}): a process of another user may read it"),
        }
    }
}

/// The services' ports reserved under `proc_sys`, one list.
pub fn reserve_listened_ports_in(proc_sys: &Path) -> io::Result<()> {
    let list: Vec<String> = LISTENED_PORTS.iter().map(u16::to_string).collect();
    std::fs::write(proc_sys.join(RESERVED_PORTS), format!("{}\n", list.join(",")))
}

/// PID 1's own call, once at boot, before any service: a client that dials
/// a service before it listens never takes the service's port.
pub fn reserve_listened_ports() {
    match reserve_listened_ports_in(Path::new("/proc/sys")) {
        Ok(()) => info!("the services' ports are given to no client's connection: {LISTENED_PORTS:?}"),
        Err(e) => warn!("the services' ports could not be reserved (/proc/sys/{RESERVED_PORTS}: {e}): a client that dials one while its service is down can take it"),
    }
}

/// The staging this trial belongs to, from GRUB's block on this boot's ESP
/// (mounted read-only for the read): what the trial's snapshot is taken
/// for. `None` when the block names none (its slot was staged by a release
/// from before stagings) or cannot be read, which is logged.
pub fn staging_of_this_trial() -> Option<String> {
    let Some(dev) = partitions::find_partition_beside_root(slot::ESP_PARTITION) else {
        warn!("the trial's staging is not known: no partition named {}", slot::ESP_PARTITION);
        return None;
    };
    match esp::with_env(&dev, BootState::from_env) {
        Ok(state) => state.staging,
        Err(e) => {
            warn!("the trial's staging is not known: grubenv on {} could not be read: {e}", dev.display());
            None
        }
    }
}

/// Whether the updater is asked to put this slot's boot menu on the ESP
/// (`embra-update boot-menu`): a boot through GRUB that needed no
/// confirmation or got it. The updater itself reads whether the slot is the
/// default one and leaves the ESP alone when it is not.
pub fn menu_is_due(cmdline: &Cmdline, confirmed: &Confirmed) -> bool {
    cmdline.slot().ok().flatten().is_some() && matches!(confirmed, Confirmed::Yes | Confirmed::NotNeeded)
}

/// After every service is healthy. On a trial boot the block on the ESP is
/// rewritten with the booted slot active and the trial cleared, and left as
/// it is where the operator rolled the trial back meanwhile; on any other
/// boot with a slot the block is read for the status, and written only
/// where it does not say yet that a boot of this slot came up whole
/// ([`BootState::came_up`]); a boot without a slot has nothing to read. The
/// outcome goes to the status file.
pub fn after_services_healthy(cmdline: &Cmdline, mode: BootMode) -> Confirmed {
    // What the services wrote while they came up — the first boot's engine
    // marker, the sealed soul, the configuration — is on disk before the
    // slot that produced it is confirmed, and before an operator's stop of
    // the machine can lose it (the page cache holds a write for up to
    // 30 s). SAFETY: sync(2) takes no arguments and cannot fail.
    unsafe { libc::sync() };
    let release = Release::read().ok();
    let Some(booted) = cmdline.slot().ok().flatten() else {
        let c = Confirmed::NotNeeded;
        write_status(cmdline, mode, &c, None, release.as_ref());
        return c;
    };
    say_of_the_disk(cmdline);
    // The ESP of the disk this boot's root filesystem is on: a second disk
    // with the layout has an ESP of the same name, and its block is another
    // installation's.
    let Some(dev) = partitions::find_partition_beside_root(slot::ESP_PARTITION) else {
        let c = if cmdline.trial() {
            error!("slot {booted} cannot be confirmed: no partition named {}", slot::ESP_PARTITION);
            Confirmed::Failed(format!("no partition named {}", slot::ESP_PARTITION))
        } else {
            warn!("boot status without the ESP: no partition named {}", slot::ESP_PARTITION);
            Confirmed::NotNeeded
        };
        write_status(cmdline, mode, &c, None, release.as_ref());
        return c;
    };
    if cmdline.trial() {
        let written = esp::with_env_mut(&dev, |env| {
            let mut st = BootState::from_env(env);
            let confirmed = st.confirm(booted);
            st.apply(env).map(|()| (confirmed, st))
        });
        let (c, state) = match written {
            Ok(Ok((true, st))) => {
                info!("slot {booted} confirmed: the default from now on (grubenv on {})", dev.display());
                (Confirmed::Yes, Some(st))
            }
            Ok(Ok((false, st))) => {
                warn!("slot {booted} came up and is not confirmed: it was rolled back meanwhile, and slot {} is the default (grubenv on {})", st.slot_active, dev.display());
                (Confirmed::RolledBack, Some(st))
            }
            Ok(Err(e)) => (Confirmed::Failed(e.to_string()), None),
            Err(e) => (Confirmed::Failed(e.to_string()), None),
        };
        if let Confirmed::Failed(reason) = &c {
            error!("slot {booted} could not be confirmed: {reason}; GRUB retries while tries last, then falls back to the previous slot");
        }
        write_status(cmdline, mode, &c, state.as_ref(), release.as_ref());
        c
    } else {
        let mut state = match esp::with_env(&dev, BootState::from_env) {
            Ok(st) => Some(st),
            Err(e) => {
                warn!("grubenv on {} could not be read for the boot status: {e}", dev.display());
                None
            }
        };
        if state.as_ref().is_some_and(|st| st.clone().came_up(booted)) {
            let written = esp::with_env_mut(&dev, |env| {
                let mut st = BootState::from_env(env);
                st.came_up(booted);
                st.apply(env).map(|()| st)
            });
            match written {
                Ok(Ok(st)) => {
                    info!("slot {booted}, started without a trial, came up whole: marked so (grubenv on {})", dev.display());
                    state = Some(st);
                }
                Ok(Err(e)) => warn!("slot {booted} came up whole and could not be marked so: {e}"),
                Err(e) => warn!("slot {booted} came up whole and could not be marked so (grubenv on {}): {e}", dev.display()),
            }
        }
        let c = Confirmed::NotNeeded;
        write_status(cmdline, mode, &c, state.as_ref(), release.as_ref());
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's four link protections are turned on, each in its own
    /// file with its own value; one the kernel does not have is named, and
    /// the others are written all the same.
    #[test]
    fn the_kernels_link_protections_are_turned_on() {
        let dir = std::env::temp_dir().join(format!("embrad-link-protections-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fs")).unwrap();
        for (name, _) in LINK_PROTECTIONS {
            std::fs::write(dir.join(name), "0\n").unwrap();
        }
        assert!(protect_links_in(&dir).is_empty());
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(
            LINK_PROTECTIONS.map(|(name, _)| (name, read(name))),
            [
                ("fs/protected_symlinks", "1\n".to_string()),
                ("fs/protected_hardlinks", "1\n".to_string()),
                ("fs/protected_fifos", "2\n".to_string()),
                ("fs/protected_regular", "2\n".to_string()),
            ]
        );
        // A directory in a switch's place: it cannot be written, and is named.
        std::fs::remove_file(dir.join("fs/protected_fifos")).unwrap();
        std::fs::create_dir(dir.join("fs/protected_fifos")).unwrap();
        std::fs::write(dir.join("fs/protected_regular"), "0\n").unwrap();
        assert_eq!(protect_links_in(&dir).iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["fs/protected_fifos"]);
        assert_eq!(read("fs/protected_regular"), "2\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Ctrl+Alt+Del is a signal to PID 1 and no reset by the kernel, asked
    /// for before embrad mounts, runs or starts anything.
    #[test]
    fn ctrl_alt_del_is_handed_to_pid_1_before_anything_runs() {
        let code = include_str!("boot.rs").split("\n#[cfg(test)]\n").next().unwrap();
        let body = code.split("\npub fn take_ctrl_alt_del() {\n").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("its body");
        assert!(body.contains("if std::process::id() != 1 {\n        return;\n    }"), "no other process asks the kernel for it");
        assert!(body.contains("libc::reboot(libc::LINUX_REBOOT_CMD_CAD_OFF)"));
        let main = include_str!("main.rs");
        let at = |text: &str| main.find(text).unwrap_or_else(|| panic!("main.rs has no `{text}`"));
        assert!(at("boot::take_ctrl_alt_del();") < at("prepare(pid)"), "before the mounts, the maintenance jobs and the services");
        assert_eq!(main.matches("boot::take_ctrl_alt_del();").count(), 1);
    }

    /// Both of the kernel's switches are turned on, each in its own file;
    /// a kernel without one of them is a record that is not kept and is
    /// said, and the other is written all the same.
    #[test]
    fn a_program_that_dies_of_a_fault_is_recorded_by_the_kernel() {
        let dir = std::env::temp_dir().join(format!("embrad-fatal-signals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["kernel", "debug"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("kernel/print-fatal-signals"), "0\n").unwrap();
        std::fs::write(dir.join("debug/exception-trace"), "0\n").unwrap();
        assert!(record_fatal_signals_in(&dir).is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("kernel/print-fatal-signals")).unwrap(), "1\n");
        assert_eq!(std::fs::read_to_string(dir.join("debug/exception-trace")).unwrap(), "1\n");
        // A kernel that has no exception trace: the other switch is set, and the miss is named.
        std::fs::remove_dir_all(dir.join("debug")).unwrap();
        std::fs::write(dir.join("kernel/print-fatal-signals"), "0\n").unwrap();
        let failed = record_fatal_signals_in(&dir);
        assert_eq!(failed.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["debug/exception-trace"]);
        assert_eq!(std::fs::read_to_string(dir.join("kernel/print-fatal-signals")).unwrap(), "1\n");
        assert_eq!(FATAL_SIGNAL_SWITCHES, ["kernel/print-fatal-signals", "debug/exception-trace"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The database's files and the backups are closed to every user but
    /// root at every boot, before any service: one there with the default
    /// mode is closed, one not there yet is made closed (the database and
    /// the updater take a directory that is there).
    #[test]
    fn the_databases_directory_and_the_backups_are_closed_to_every_other_user_before_any_service() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("embrad-closed-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("wardsondb")).unwrap();
        std::fs::set_permissions(dir.join("wardsondb"), std::fs::Permissions::from_mode(0o755)).unwrap();
        close_dir(&dir.join("wardsondb"), false).unwrap();
        close_dir(&dir.join("backups"), false).unwrap();
        for name in ["wardsondb", "backups"] {
            assert_eq!(std::fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777, 0o700, "{name}");
        }
        assert_eq!(CLOSED_DIRS, ["/embra/data/wardsondb", "/embra/data/backups"]);
        // PID 1 closes them in its early boot, before any service is registered.
        let main = include_str!("main.rs");
        let block = main.split("    if pid == 1 {\n        supervisor::scrub_boot_environment();\n").nth(1).expect("PID 1's own block").split("\n    }\n").next().unwrap();
        assert!(block.contains("boot::close_private_dirs();"), "{block}");
        assert!(main.find("boot::close_private_dirs();").unwrap() < main.find("supervisor.register_services();").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A link in the place of a closed directory is refused, and what it
    /// leads to is left as it was.
    #[test]
    fn a_link_in_place_of_a_closed_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("embrad-closed-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::fs::set_permissions(dir.join("elsewhere"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("backups")).unwrap();
        let refused = close_dir(&dir.join("backups"), false).unwrap_err();
        assert!(refused.to_string().contains("a link in its place is refused"), "{refused}");
        assert_eq!(std::fs::metadata(dir.join("elsewhere")).unwrap().permissions().mode() & 0o777, 0o755);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The services' ports go to the kernel as one list, which replaces the
    /// one it had.
    #[test]
    fn the_listened_ports_are_written_as_one_list_for_the_kernel() {
        let dir = std::env::temp_dir().join(format!("embrad-reserved-ports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("net/ipv4")).unwrap();
        std::fs::write(dir.join(RESERVED_PORTS), "\n").unwrap();
        reserve_listened_ports_in(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(RESERVED_PORTS)).unwrap(), "3345,3346,3347,3348,5353,8090,8092,8443,50000,50001,50002,50003,50004\n");
        std::fs::remove_dir_all(&dir).unwrap();
        // A kernel without the file: an error, which the boot logs and goes on.
        assert!(reserve_listened_ports_in(&dir).is_err());
    }

    /// A card whose cable was pulled leaves its traffic to the next best
    /// one: the kernel is told once, by PID 1, before any card is set up.
    #[test]
    fn a_route_over_a_card_without_a_link_is_passed_by() {
        let dir = std::env::temp_dir().join(format!("embrad-dead-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for name in DEAD_LINK_SWITCHES {
            let file = dir.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "0
").unwrap();
        }
        assert!(pass_dead_links_by_in(&dir).is_empty());
        for name in DEAD_LINK_SWITCHES {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "1
", "{name}");
        }
        std::fs::remove_dir_all(dir.join("net/ipv6")).unwrap();
        assert_eq!(pass_dead_links_by_in(&dir).iter().map(|(name, _)| *name).collect::<Vec<_>>(), [DEAD_LINK_SWITCHES[1]], "a kernel without the file: said, and the boot goes on");
        std::fs::remove_dir_all(&dir).unwrap();
        let main = include_str!("main.rs");
        let at = |text: &str| main.find(text).unwrap_or_else(|| panic!("{text}"));
        assert!(at("    if pid == 1 {
        supervisor::scrub_boot_environment();
") < at("        boot::pass_dead_links_by();
"));
        assert!(at("        boot::pass_dead_links_by();
") < at("    let cmdline = Cmdline::read();
"), "in PID 1's block of the early boot");
    }

    /// The record is turned on by PID 1 alone (a development host's kernel
    /// is not this program's to set), and before the kernel line is read
    /// and any service is registered: the first service to start is covered.
    #[test]
    fn pid_1_turns_the_record_on_before_any_service() {
        let main = include_str!("main.rs");
        let block = "    if pid == 1 {\n        supervisor::scrub_boot_environment();\n";
        let start = main.find(block).expect("PID 1's own block of the early boot");
        let end = start + main[start..].find("\n    }\n").expect("the block's end");
        let call = main.find("        boot::record_fatal_signals();\n").expect("the call");
        assert!(start < call && call < end, "the call is inside PID 1's block");
        let read = main.find("    let cmdline = Cmdline::read();\n").expect("the kernel line's read");
        assert!(end < read, "the block comes before the kernel line is read");
        assert_eq!(main.matches("record_fatal_signals()").count(), 1, "called once");
    }
    use embra_boot::{Slot, SlotStatus};

    /// A boot that was no trial marks its slot, where it is not marked: in
    /// the block as it is read for the write, and only then. A rollback
    /// returns to no slot without the mark, and an ordinary boot, whose slot
    /// has it, writes nothing to the ESP.
    #[test]
    fn a_boot_that_was_no_trial_marks_its_slot_where_the_mark_is_missing() {
        let src = include_str!("boot.rs");
        let healthy = &src[src.find("pub fn after_services_healthy(").expect("the function")..];
        let healthy = &healthy[..healthy.find("\n}\n").unwrap()];
        let ordinary = healthy.split("    if cmdline.trial() {\n        let written").nth(1).expect("the trial's branch").split("\n    } else {\n").nth(1).expect("the other branch");
        let asked = ordinary.find("if state.as_ref().is_some_and(|st| st.clone().came_up(booted)) {").expect("asked of the block that was read");
        let written = ordinary.find("esp::with_env_mut(&dev, |env| {").expect("the write");
        let marked = ordinary.find("st.came_up(booted);\n                st.apply(env)").expect("the mark, in the write");
        assert!(asked < written && written < marked, "{ordinary}");
        assert_eq!(ordinary.matches("with_env_mut(").count(), 1, "no other write");
    }

    #[test]
    fn the_boot_status_file_names_the_slot_the_trial_and_the_mode() {
        let cmdline = Cmdline::parse("console=ttyS0 embra.slot=b embra.trial=1 embra.web=1");
        let mut state = BootState::default();
        state.stage(Slot::B, "0123456789abcdef".into());
        state.confirm(Slot::B);
        let release = Release::parse("VERSION=0.24.0-phase2\nBUILD_ID=abc\nARCH=x86_64\nENGINE=fjall\nBUILT=2026-11-05T00:00:00Z\n").unwrap();
        let text = status_text(&cmdline, BootMode::Normal, &Confirmed::Yes, Some(&state), Some(&release));
        let want = "slot=b\ntrial=1\nmode=normal\nconfirmed=yes\nversion=0.24.0-phase2\nbuild_id=abc\narch=x86_64\nengine=fjall\nbuilt=2026-11-05T00:00:00Z\nactive=b\ntry=-\ntries_left=0\nslot_a_status=\nslot_b_status=ok\n";
        assert_eq!(text, want);
        assert_eq!(state.status_of(Slot::B), SlotStatus::Ok);

        let slotless = Cmdline::parse("console=ttyS0 root=/dev/vda2 ro quiet");
        let text = status_text(&slotless, BootMode::Update, &Confirmed::Failed("no esp".into()), None, None);
        assert_eq!(text, "slot=-\ntrial=0\nmode=update\nconfirmed=failed: no esp\n");
        assert_eq!(Confirmed::Pending.to_string(), "pending");
        assert_eq!(Confirmed::NotNeeded.to_string(), "not-needed");
        assert_eq!(Confirmed::RolledBack.to_string(), "rolled-back");
    }

    #[test]
    fn an_empty_engine_marker_is_removed_and_a_written_one_is_kept() {
        let dir = std::env::temp_dir().join(format!("embrad-engine-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No directory, no marker: nothing to do, no error.
        assert!(!remove_empty_engine_marker(&dir.join("absent")).unwrap());
        assert!(!remove_empty_engine_marker(&dir).unwrap());
        // The trace of an unclean first boot: created, empty.
        let marker = dir.join(ENGINE_MARKER);
        std::fs::write(&marker, "").unwrap();
        assert!(remove_empty_engine_marker(&dir).unwrap());
        assert!(!marker.exists());
        // A marker the database finished writing stays.
        std::fs::write(&marker, "fjall").unwrap();
        assert!(!remove_empty_engine_marker(&dir).unwrap());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "fjall");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `embra.loginreset=1` removes the console login's record, and only
    /// it: a boot without the knob leaves the record, and a boot with it
    /// says on both consoles what it did. `main` does it after the
    /// maintenance dispatch and before the services, so no console reads
    /// the record that goes.
    #[test]
    fn embra_loginreset_removes_the_record_before_any_service_and_says_so() {
        use embra_boot::console_login::{self as login, Idle, Standing};
        let dir = std::env::temp_dir().join(format!("embrad-login-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let set = Standing::Set { hash: "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA".to_string(), idle: Idle::After(30), at: 1 };
        login::write(&dir, &set).unwrap();
        assert_eq!(forget_console_login(&Cmdline::parse("quiet embra.web=1"), &dir), LoginReset::NotAsked);
        assert_eq!(login::read(&dir), set, "without the knob the record stays");
        assert_eq!(login_reset_line(&LoginReset::NotAsked), None, "and nothing is said");
        assert_eq!(forget_console_login(&Cmdline::parse("embra.loginreset=1 embra.loginreset=0"), &dir), LoginReset::NotAsked);
        assert_eq!(forget_console_login(&Cmdline::parse("quiet embra.loginreset=1"), &dir), LoginReset::Removed);
        assert_eq!(login::read(&dir), Standing::Unset);
        assert!(login_reset_line(&LoginReset::Removed).unwrap().contains("asked to set a new one"));
        assert_eq!(forget_console_login(&Cmdline::parse("embra.loginreset=1"), &dir), LoginReset::NoneThere);
        assert!(login_reset_line(&LoginReset::NoneThere).unwrap().contains("nothing to forget"));
        assert!(login_reset_line(&LoginReset::Failed("read-only".to_string())).unwrap().contains("stays as it was"));
        std::fs::remove_dir_all(&dir).unwrap();

        let main = include_str!("main.rs");
        let reset = main.find("boot::forget_console_login(&cmdline").expect("main asks for the reset");
        let dispatch = main.find("modes::resolve(mode, scheduled)").expect("the maintenance dispatch");
        let services = main.find("async fn run(").expect("the services start in run");
        let called = main.find("run(&cmdline").expect("main calls run");
        assert!(dispatch < reset && reset < called && reset < services, "after the dispatch, before the services");
    }

    /// One disk with the layout: nothing is said. Two: which disk this
    /// boot's partitions are on, as information when the boot menu named
    /// that disk and as a warning when the partitions were taken by name.
    #[test]
    fn a_second_disk_with_the_layout_is_said_and_a_boot_that_could_not_tell_them_apart_is_a_warning() {
        let one = ["nvme0n1".to_string()];
        let two = ["nvme0n1".to_string(), "nvme1n1".to_string()];
        assert_eq!(disk_note(Some("nvme0n1"), Some("nvme0n1"), &one), None);
        assert_eq!(disk_note(None, Some("nvme0n1"), &one), None);
        assert_eq!(disk_note(None, Some("nvme0n1"), &[]), None, "a Phase 1 disk has no partition of the name");
        assert_eq!(disk_note(Some("nvme1n1"), None, &two), None, "a development run has no disk under its root");
        // The menu named the disk the root is on: the second disk's install, started and running.
        match disk_note(Some("nvme1n1"), Some("nvme1n1"), &two) {
            Some(DiskNote::Told(line)) => assert_eq!(
                line,
                "2 disks here carry the embraOS layout (nvme0n1, nvme1n1); this boot's partitions are nvme1n1's, the disk its boot menu was read from"
            ),
            other => panic!("{other:?}"),
        }
        // No word from the menu, or a word that names another disk than the one in use: a warning that says what to do.
        for menu_disk in [None, Some("nvme1n1")] {
            match disk_note(menu_disk, Some("nvme0n1"), &two) {
                Some(DiskNote::Untold(line)) => assert_eq!(
                    line,
                    "2 disks here carry the embraOS layout (nvme0n1, nvme1n1), and this boot could not tell which one it was started from: \
                     its partitions are nvme0n1's. The boot menu of a current release names its disk; an upgrade in place from the installation medium writes that menu"
                ),
                other => panic!("{menu_disk:?}: {other:?}"),
            }
        }
    }

    /// The updater is asked for the menu at a boot through GRUB that came
    /// up, and never after a confirmation that was not written.
    #[test]
    fn the_boot_menu_is_asked_for_at_a_boot_that_came_up_through_grub() {
        let plain = Cmdline::parse("console=ttyS0 embra.slot=a embra.web=1");
        let trial = Cmdline::parse("console=ttyS0 embra.slot=b embra.web=1 embra.trial=1");
        let direct = Cmdline::parse("console=ttyS0 root=/dev/vda2 ro quiet");
        assert!(menu_is_due(&plain, &Confirmed::NotNeeded));
        assert!(menu_is_due(&trial, &Confirmed::Yes));
        assert!(!menu_is_due(&trial, &Confirmed::Failed("grubenv".into())), "a trial that was not confirmed leaves the ESP");
        assert!(!menu_is_due(&trial, &Confirmed::Pending));
        assert!(!menu_is_due(&trial, &Confirmed::RolledBack), "the ESP's menu is the default slot's");
        assert!(!menu_is_due(&direct, &Confirmed::NotNeeded), "a boot without a slot has no menu to follow");
    }

    #[test]
    fn a_boot_without_a_slot_runs_no_slot_logic() {
        // No slot on the line: nothing is confirmed and no device is looked for,
        // on a host without an ESP as much as in the OS.
        let cmdline = Cmdline::parse("console=ttyS0 embra.web=1");
        assert_eq!(after_services_healthy(&cmdline, BootMode::Normal), Confirmed::NotNeeded);
    }
}
