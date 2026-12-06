//! Maintenance boots and the jobs a session schedules for the next boot.
//!
//! A GRUB menu entry puts `embra.mode=update|backup|restore` on the kernel
//! line: embrad runs one job of embra-update on the console instead of the
//! services, then reboots back to the menu. A session schedules a snapshot
//! or a restore for the next boot through the marker `/embra/state/next-boot`
//! (`/backup create`, `/backup restore`): read and removed before it is
//! acted on, so a job that fails never loops; a snapshot runs before the
//! services and the boot continues, a restore runs and reboots. A menu
//! entry wins over the marker and leaves it for the following boot.
//!
//! Everything here runs before the tokio runtime, where stdio is still the
//! kernel console and no service exists.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use embra_boot::BootMode;
use embra_boot::status::{FAILED_SNAPSHOT_PATH, FailedSnapshot};
use tracing::{error, info, warn};

pub const UPDATER: &str = "/usr/bin/embra-update";
pub const MARKER_PATH: &str = "/embra/state/next-boot";
/// How long the console shows a failure before the reboot to the menu.
const PAUSE: std::time::Duration = std::time::Duration::from_secs(15);

/// What a session scheduled for the next boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scheduled {
    Snapshot { label: String },
    Restore { name: String },
}

/// What this boot runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The services, nothing before them.
    Services,
    /// The scheduled snapshot, then the services.
    SnapshotThenServices { label: String },
    /// The scheduled restore, then a reboot.
    RestoreThenReboot { name: String },
    /// A menu entry's job, then a reboot.
    Maintenance(BootMode),
}

/// The marker's text: `mode=snapshot` with `label=`, or `mode=restore`
/// with `name=`; anything else is nothing.
pub fn parse_marker(text: &str) -> Option<Scheduled> {
    let mut mode = None;
    let mut label = None;
    let mut name = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "mode" => mode = Some(v.trim().to_string()),
                "label" => label = Some(v.trim().to_string()),
                "name" => name = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    match mode.as_deref() {
        Some("snapshot") => Some(Scheduled::Snapshot { label: label.filter(|l| !l.is_empty()).unwrap_or_else(|| "scheduled".into()) }),
        Some("restore") => name.filter(|n| !n.is_empty()).map(|name| Scheduled::Restore { name }),
        _ => None,
    }
}

/// Read the marker and remove it, so it is acted on once whatever the
/// outcome. `None` without one (a development host has none).
pub fn take_marker() -> Option<Scheduled> {
    take_marker_at(Path::new(MARKER_PATH))
}

pub fn take_marker_at(path: &Path) -> Option<Scheduled> {
    let text = std::fs::read_to_string(path).ok()?;
    if let Err(e) = std::fs::remove_file(path) {
        error!("the next-boot marker {} could not be removed ({e}); it is not acted on", path.display());
        return None;
    }
    let job = parse_marker(&text);
    if job.is_none() {
        warn!("the next-boot marker {} named no job: {text:?}", path.display());
    }
    job
}

/// Pure: the kernel line's mode against what a session scheduled. A menu
/// entry wins; the caller leaves the marker in place then.
pub fn resolve(mode: BootMode, scheduled: Option<Scheduled>) -> Decision {
    match (mode, scheduled) {
        (BootMode::Normal, None) => Decision::Services,
        (BootMode::Normal, Some(Scheduled::Snapshot { label })) => Decision::SnapshotThenServices { label },
        (BootMode::Normal, Some(Scheduled::Restore { name })) => Decision::RestoreThenReboot { name },
        (other, _) => Decision::Maintenance(other),
    }
}

/// What a job of the updater came to: its exit code and its last stderr line.
struct Ran {
    code: Option<i32>,
    reason: String,
}

/// Run the updater with `--console`: it speaks and listens on both boot
/// consoles itself (the progress lines, the prompts; `embra-update`'s
/// `console::Operator`), stdio inherited beside that, stderr read for the
/// reason.
fn run_updater(args: &[&str]) -> Ran {
    let child = Command::new(UPDATER).args(args).stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Ran { code: None, reason: format!("{UPDATER} could not be started: {e}") },
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    let status = child.wait();
    let reason = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
    match status {
        Ok(s) => Ran { code: s.code(), reason },
        Err(e) => Ran { code: None, reason: format!("{UPDATER} could not be waited for: {e}") },
    }
}

/// One line on both consoles (the updater's own lines and prompts go to
/// both as well, under `--console`).
fn say(line: &str) {
    crate::console::emit(&format!("[embrad] {line}"));
}

/// The medium embra-init left mounted for the installer (its install mode
/// moves it there before the switch root).
pub const INSTALL_MEDIA: &str = "/run/embra/media";

/// What the kernel line asks of the installer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstallKnobs<'a> {
    /// `embra.install=<disk>`: a clean install of that disk, unattended.
    pub install: Option<&'a str>,
    /// `embra.upgrade=<disk>`: an upgrade in place of the installation that
    /// disk holds, unattended.
    pub upgrade: Option<&'a str>,
    /// `embra.downgrade=1`: an upgrade in place may write an older release.
    pub allow_downgrade: bool,
    /// `embra.license=accept`: the licence the medium carries is accepted
    /// on the kernel line. An unattended install or upgrade is refused by
    /// the installer without it.
    pub accept_license: bool,
}

/// The installer's arguments: the medium, the consoles, and the target disk
/// with `--yes` when the kernel line names one; otherwise the installer
/// asks. `embra.upgrade=<disk>` is an upgrade in place (`--upgrade`), which
/// the installer never turns into a clean install; `embra.install=<disk>`
/// is the clean install. A line that names both gets the upgrade, the one
/// that erases nothing. `embra.license=accept` goes on as `--accept-license`
/// whatever else the line names: an unattended run needs it, and at the
/// installer's own questions it answers the first.
pub fn install_args(knobs: InstallKnobs<'_>) -> Vec<String> {
    let mut args: Vec<String> = ["install", "--console", "--media", INSTALL_MEDIA].iter().map(|s| s.to_string()).collect();
    if let Some(disk) = knobs.upgrade {
        args.extend(["--upgrade".to_string(), "--disk".to_string(), disk.to_string(), "--yes".to_string()]);
    } else if let Some(disk) = knobs.install {
        args.extend(["--disk".to_string(), disk.to_string(), "--yes".to_string()]);
    }
    if knobs.allow_downgrade {
        args.push("--allow-downgrade".to_string());
    }
    if knobs.accept_license {
        args.push("--accept-license".to_string());
    }
    args
}

/// DATA takes the rest of its disk when a gibibyte or more follows it (an
/// installed disk, a VM disk enlarged since): `embra-update grow-data` on
/// both consoles, before the services, the database stopped. It says one
/// line when it grew the partition and nothing otherwise; a failure is its
/// line and a normal boot. Never a halt.
pub fn run_grow_data() {
    let ran = run_updater(&["grow-data", "--console"]);
    match ran.code {
        Some(0) => {}
        Some(code) => tracing::warn!("grow-data exited with {code}: {}", ran.reason),
        None => tracing::warn!("grow-data did not run: {}", ran.reason),
    }
}

/// The boot menu on the ESP follows the default slot: `embra-update
/// boot-menu` once every service is healthy, a trial confirmed first. A
/// release is a slot, and an OS update writes no ESP, so the menu travels in
/// the slot and is put on the ESP by the boot that confirms it. The updater
/// says one line on both consoles when it replaced the menu and nothing on
/// every other boot; a refusal and a failure are a line of the log, and a
/// normal boot. Never a halt.
pub fn run_boot_menu() {
    let ran = run_updater(&["boot-menu", "--console"]);
    match ran.code {
        Some(0) => tracing::info!("the boot menu on the ESP is this slot's now: it was another release's"),
        Some(3) => {}
        Some(2) => tracing::warn!("the boot menu on the ESP was left as it is: {}", ran.reason),
        Some(code) => tracing::warn!("boot-menu exited with {code}: {}", ran.reason),
        None => tracing::warn!("boot-menu did not run: {}", ran.reason),
    }
}

/// A menu entry's job. Every exit path reboots (the caller reboots): the
/// menu is where the operator returns.
pub fn run_maintenance(mode: BootMode, knobs: InstallKnobs<'_>) {
    say(&format!("maintenance boot: {}", mode.name()));
    let install = install_args(knobs);
    let ran = match mode {
        BootMode::Update => run_updater(&["apply", "--console"]),
        BootMode::Backup => run_updater(&["snapshot", "--label", "manual", "--taken-by", "manual", "--console"]),
        BootMode::Restore => run_updater(&["restore", "--console"]),
        BootMode::Install => run_updater(&install.iter().map(String::as_str).collect::<Vec<_>>()),
        BootMode::Encrypt => run_updater(&["encrypt", "--console"]),
        BootMode::Passphrase => run_updater(&["passphrase", "--console"]),
        BootMode::Normal => return,
    };
    match ran.code {
        Some(0) => {
            say(&format!("{} done; rebooting", mode.name()));
            info!("maintenance {} done", mode.name());
        }
        Some(3) => say(&format!("{}: nothing to do; rebooting to the menu", mode.name())),
        Some(2) => {
            say(&format!("{} refused: {}", mode.name(), ran.reason));
            say(&format!("rebooting to the menu in {} s", PAUSE.as_secs()));
            std::thread::sleep(PAUSE);
        }
        code => {
            say(&format!("{} failed ({}): {}", mode.name(), code.map(|c| c.to_string()).unwrap_or_else(|| "no exit code".into()), ran.reason));
            error!("maintenance {} failed: {}", mode.name(), ran.reason);
            say(&format!("rebooting to the menu in {} s", PAUSE.as_secs()));
            std::thread::sleep(PAUSE);
        }
    }
}

/// The snapshot a trial boot takes before the services (`embra.trial=1`
/// from GRUB: a staged release's first boots), so a copy of STATE and DATA
/// exists before the new brain migrates the knowledge graph. Idempotent
/// across the tries (`--once` on the label). A snapshot that cannot be
/// taken is the reason the caller halts on: the try is counted and GRUB
/// falls back.
pub fn run_trial_snapshot(version: &str) -> Result<(), String> {
    let label = format!("pre-v{version}");
    say(&format!("trial boot of v{version}: taking the snapshot \"{label}\" of STATE and DATA before the knowledge graph migrates"));
    let ran = run_updater(&["snapshot", "--label", &label, "--taken-by", "pending-slot", "--once", "--console"]);
    match ran.code {
        Some(0) => {
            info!("trial snapshot {label} done");
            Ok(())
        }
        Some(3) => {
            info!("trial snapshot {label} exists from an earlier try");
            Ok(())
        }
        _ => Err(ran.reason),
    }
}

/// A scheduled snapshot, before the services; the boot continues whatever
/// the outcome, which is said on the console and in the log. One that did
/// not complete is put on record as well ([`FailedSnapshot`]): a web console
/// shows nothing of the boot consoles, and the session that scheduled the
/// snapshot would never learn that none was taken.
pub fn run_scheduled_snapshot(label: &str) {
    run_scheduled_snapshot_to(label, Path::new(FAILED_SNAPSHOT_PATH));
}

/// [`run_scheduled_snapshot`], with the record's place given.
fn run_scheduled_snapshot_to(label: &str, record: &Path) {
    say(&format!("scheduled snapshot \"{label}\" before the services start"));
    let ran = run_updater(&["snapshot", "--label", label, "--taken-by", "scheduled", "--console"]);
    match failed_snapshot(label, ran.code, &ran.reason) {
        None if ran.code == Some(3) => info!("scheduled snapshot {label}: nothing to do"),
        None => info!("scheduled snapshot {label} done"),
        Some(failed) => {
            say(&format!("scheduled snapshot \"{label}\" did not complete: {}", failed.reason));
            error!("scheduled snapshot {label} failed: {}", failed.reason);
            if let Err(e) = failed.write_to(record) {
                warn!("the scheduled snapshot's outcome could not be put on record at {}: {e}", record.display());
            }
        }
    }
}

/// The record of a scheduled snapshot whose job ended with `code` and the
/// updater's last line `reason`: none for one that was taken (0) and for
/// one that had nothing to do (3), since the record says that a snapshot
/// the operator asked for is not there.
fn failed_snapshot(label: &str, code: Option<i32>, reason: &str) -> Option<FailedSnapshot> {
    match code {
        Some(0) | Some(3) => None,
        _ => Some(FailedSnapshot::new(label, reason)),
    }
}

/// A scheduled restore; the caller reboots after it.
pub fn run_scheduled_restore(name: &str) {
    say(&format!("scheduled restore of \"{name}\" before the services start"));
    let ran = run_updater(&["restore", name, "--yes", "--console"]);
    match ran.code {
        Some(0) => say(&format!("restore of \"{name}\" done; rebooting")),
        _ => {
            say(&format!("restore of \"{name}\" did not complete: {}", ran.reason));
            error!("scheduled restore {name} failed: {}", ran.reason);
            say(&format!("rebooting in {} s", PAUSE.as_secs()));
            std::thread::sleep(PAUSE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scheduled snapshot is put on record when it did not complete, with
    /// the updater's reason, and in no other case: the record says that a
    /// snapshot the operator asked for is not there.
    #[test]
    fn a_scheduled_snapshot_that_did_not_complete_is_put_on_record_and_one_that_did_is_not() {
        let refused = "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk: DATA takes the rest of its disk at the next boot";
        assert_eq!(failed_snapshot("manual", Some(0), ""), None, "taken");
        assert_eq!(failed_snapshot("manual", Some(3), "snapshot \"manual\" exists already; nothing to do"), None, "nothing to do");
        assert_eq!(failed_snapshot("manual", Some(2), refused), Some(FailedSnapshot { label: "manual".into(), reason: refused.into() }), "refused");
        assert_eq!(failed_snapshot("nightly", Some(1), "archive /embra/data/x: No space left on device").map(|f| f.label), Some("nightly".into()), "failed on the way");
        let not_started = failed_snapshot("manual", None, "/usr/bin/embra-update could not be started: No such file or directory").unwrap();
        assert!(not_started.reason.contains("could not be started"), "a job that never ran took no snapshot either");
        // What is put on record is what the brain reads back.
        assert_eq!(FailedSnapshot::parse(&not_started.text()), Some(not_started));
    }

    #[test]
    fn a_menu_entry_on_the_cmdline_wins_over_the_marker() {
        let snap = Some(Scheduled::Snapshot { label: "nightly".into() });
        assert_eq!(resolve(BootMode::Update, snap.clone()), Decision::Maintenance(BootMode::Update));
        assert_eq!(resolve(BootMode::Install, snap.clone()), Decision::Maintenance(BootMode::Install), "an install boot is a maintenance boot: the marker waits");
        assert_eq!(resolve(BootMode::Restore, None), Decision::Maintenance(BootMode::Restore));
        assert_eq!(resolve(BootMode::Normal, snap), Decision::SnapshotThenServices { label: "nightly".into() });
        assert_eq!(resolve(BootMode::Normal, Some(Scheduled::Restore { name: "x".into() })), Decision::RestoreThenReboot { name: "x".into() });
        assert_eq!(resolve(BootMode::Normal, None), Decision::Services);
    }

    #[test]
    fn a_marker_is_consumed_before_it_is_acted_on() {
        let path = std::env::temp_dir().join(format!("embrad-next-boot-{}", std::process::id()));
        std::fs::write(&path, "mode=snapshot\nlabel=nightly\n").unwrap();
        assert_eq!(take_marker_at(&path), Some(Scheduled::Snapshot { label: "nightly".into() }));
        assert!(!path.exists(), "the marker is gone before the job runs");
        assert_eq!(take_marker_at(&path), None);
        std::fs::write(&path, "mode=restore\nname=2026-11-05_101200_manual\n").unwrap();
        assert_eq!(take_marker_at(&path), Some(Scheduled::Restore { name: "2026-11-05_101200_manual".into() }));
        assert!(!path.exists());
    }

    #[test]
    fn a_marker_names_its_job_or_nothing() {
        assert_eq!(parse_marker("mode=snapshot\n"), Some(Scheduled::Snapshot { label: "scheduled".into() }));
        assert_eq!(parse_marker("mode=snapshot\nlabel=pre-v1\n"), Some(Scheduled::Snapshot { label: "pre-v1".into() }));
        assert_eq!(parse_marker("mode=restore\n"), None, "a restore needs a name");
        assert_eq!(parse_marker("mode=dance\n"), None);
        assert_eq!(parse_marker(""), None);
    }
}

#[cfg(test)]
mod install_args_tests {
    use super::*;

    #[test]
    fn an_install_boot_runs_the_installer_on_the_media_and_a_disk_knob_makes_it_unattended() {
        assert_eq!(install_args(InstallKnobs::default()), ["install", "--console", "--media", "/run/embra/media"]);
        let clean = InstallKnobs { install: Some("vda"), ..Default::default() };
        assert_eq!(install_args(clean), ["install", "--console", "--media", "/run/embra/media", "--disk", "vda", "--yes"]);
    }

    #[test]
    fn an_upgrade_knob_asks_for_an_upgrade_in_place_and_wins_over_the_install_knob() {
        let upgrade = InstallKnobs { upgrade: Some("vda"), ..Default::default() };
        assert_eq!(install_args(upgrade), ["install", "--console", "--media", "/run/embra/media", "--upgrade", "--disk", "vda", "--yes"]);
        let both = InstallKnobs { install: Some("sda"), upgrade: Some("vda"), allow_downgrade: true, accept_license: false };
        assert_eq!(
            install_args(both),
            ["install", "--console", "--media", "/run/embra/media", "--upgrade", "--disk", "vda", "--yes", "--allow-downgrade"],
            "the one that erases nothing"
        );
        // The switch alone leaves the installer asking; it reads it at its own question.
        let asked = InstallKnobs { allow_downgrade: true, ..Default::default() };
        assert_eq!(install_args(asked), ["install", "--console", "--media", "/run/embra/media", "--allow-downgrade"]);
    }

    /// The licence's acceptance on the kernel line goes to the installer as
    /// its own flag, beside a disk knob and without one. Without it an
    /// unattended run gets no such flag, and the installer refuses it.
    #[test]
    fn the_licences_acceptance_on_the_kernel_line_reaches_the_installer() {
        let clean = InstallKnobs { install: Some("vda"), accept_license: true, ..Default::default() };
        assert_eq!(install_args(clean), ["install", "--console", "--media", "/run/embra/media", "--disk", "vda", "--yes", "--accept-license"]);
        let upgrade = InstallKnobs { upgrade: Some("vda"), allow_downgrade: true, accept_license: true, ..Default::default() };
        assert_eq!(
            install_args(upgrade),
            ["install", "--console", "--media", "/run/embra/media", "--upgrade", "--disk", "vda", "--yes", "--allow-downgrade", "--accept-license"]
        );
        let asked = InstallKnobs { accept_license: true, ..Default::default() };
        assert_eq!(install_args(asked), ["install", "--console", "--media", "/run/embra/media", "--accept-license"]);
        let without = InstallKnobs { install: Some("vda"), ..Default::default() };
        assert!(!install_args(without).iter().any(|arg| arg == "--accept-license"));
    }
}
