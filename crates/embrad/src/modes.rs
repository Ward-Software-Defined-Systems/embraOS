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
//! The updater leaves the marker of a restore that has begun in the same
//! place until the restore has ended. A boot that finds it runs that
//! restore again before anything else, and halts when it fails: STATE and
//! DATA are partly replaced, and no service starts on them.
//!
//! Disk encryption's two entries (`embra.mode=encrypt|passphrase`) are
//! maintenance boots too. embra-init leaves a mark when the volumes are in
//! the middle of an encryption (`embra_boot::luks::RESUME_MARK`): such a
//! boot runs the encryption whatever the kernel line says, and one that
//! cannot take it further halts instead of restarting, since every entry of
//! the menu would come back to it.
//!
//! Everything here runs before the tokio runtime, where stdio is still the
//! kernel console and no service exists.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use embra_boot::BootMode;
use embra_boot::next_boot::{MARKER_PATH, Scheduled};
use embra_boot::status::{FAILED_JOB_PATH, FailedJob, Job};
use tracing::{error, info, warn};

pub const UPDATER: &str = "/usr/bin/embra-update";
/// How long the console shows a failure before the reboot to the menu.
const PAUSE: std::time::Duration = std::time::Duration::from_secs(15);

/// Who asked for an encryption boot: the first line of the mark embra-init
/// leaves (`volumes::mark_text` there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncryptionMark {
    /// A boot-menu entry (`embra.mode=encrypt`).
    Menu,
    /// The volumes are in the middle of an encryption, for the reason given.
    Volumes(String),
}

/// The mark's text. A first line that is not `menu` reads as the volumes'
/// (the reading that halts rather than loops).
pub fn parse_encryption_mark(text: &str) -> EncryptionMark {
    let mut lines = text.lines();
    match lines.next().map(str::trim) {
        Some("menu") => EncryptionMark::Menu,
        _ => EncryptionMark::Volumes(lines.next().unwrap_or("").trim().to_string()),
    }
}

/// The mark under /run, which embra-init mounted and left (embrad mounts
/// no /run of its own then).
pub fn read_encryption_mark(path: &Path) -> Option<EncryptionMark> {
    std::fs::read_to_string(path).ok().map(|text| parse_encryption_mark(&text))
}

/// The mode this boot runs: the kernel line's, or the encryption's when
/// embra-init left its mark (a backup chosen on a machine in the middle of
/// an encryption would otherwise snapshot the tmpfs in its volumes' place).
pub fn mode_for(line: BootMode, mark: Option<&EncryptionMark>) -> BootMode {
    if mark.is_some() { BootMode::Encrypt } else { line }
}

/// Why an encryption boot the volumes asked for stops when the updater
/// could not take it further.
pub fn encryption_halt_reason(why: &str) -> String {
    format!(
        "STATE and DATA are in the middle of an encryption ({why}), and the updater could not take it further (its lines above say why). Every boot of this machine comes back to it, so the machine stops here instead of restarting into it again"
    )
}

/// What this boot runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The services, nothing before them.
    Services,
    /// The scheduled snapshot, then the services.
    SnapshotThenServices { label: String },
    /// The scheduled restore, then a reboot; the services when nothing of it
    /// was begun.
    RestoreThenReboot { name: String },
    /// A restore that an earlier boot began and did not end: it is run
    /// again, then a reboot; a halt when it fails.
    FinishRestore { name: String },
    /// The marker is there and could not be read: a halt with the reason.
    /// It may be that of a restore that has begun.
    Unread { why: String },
    /// A menu entry's job, then a reboot.
    Maintenance(BootMode),
}

/// Read the marker and remove it, so it is acted on once whatever the
/// outcome. That of a restore that has begun stays: the updater takes it
/// away when the restore has ended. `None` without one (a development host
/// has none). One that is there and cannot be read is an error, and stays.
pub fn take_marker() -> std::io::Result<Option<Scheduled>> {
    take_marker_at(Path::new(MARKER_PATH))
}

pub fn take_marker_at(path: &Path) -> std::io::Result<Option<Scheduled>> {
    let job = Scheduled::read_from(path)?;
    if let Some(Scheduled::BegunRestore { .. }) = job {
        return Ok(job);
    }
    match std::fs::remove_file(path) {
        Ok(()) if job.is_none() => warn!("the next-boot marker {} named no job", path.display()),
        Ok(()) => {}
        Err(e) if job.is_none() && e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            error!("the next-boot marker {} could not be removed ({e}); it is not acted on", path.display());
            return Ok(None);
        }
    }
    Ok(job)
}

/// Pure: the kernel line's mode against what a session scheduled. A menu
/// entry wins; the caller leaves the marker in place then.
pub fn resolve(mode: BootMode, scheduled: std::io::Result<Option<Scheduled>>) -> Decision {
    match (mode, scheduled) {
        (BootMode::Normal, Ok(None)) => Decision::Services,
        (BootMode::Normal, Ok(Some(Scheduled::Snapshot { label }))) => Decision::SnapshotThenServices { label },
        (BootMode::Normal, Ok(Some(Scheduled::Restore { name }))) => Decision::RestoreThenReboot { name },
        (BootMode::Normal, Ok(Some(Scheduled::BegunRestore { name }))) => Decision::FinishRestore { name },
        (BootMode::Normal, Err(e)) => Decision::Unread { why: e.to_string() },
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

/// The updater's arguments for a maintenance mode; `None` for a normal boot.
pub fn updater_args(mode: BootMode, knobs: InstallKnobs<'_>) -> Option<Vec<String>> {
    let words: &[&str] = match mode {
        BootMode::Update => &["apply", "--console"],
        BootMode::Backup => &["snapshot", "--label", "manual", "--taken-by", "manual", "--console"],
        BootMode::Restore => &["restore", "--console"],
        BootMode::Install => return Some(install_args(knobs)),
        BootMode::Encrypt => &["encrypt", "--console"],
        BootMode::Passphrase => &["passphrase", "--console"],
        BootMode::Normal => return None,
    };
    Some(words.iter().map(|w| w.to_string()).collect())
}

/// A menu entry's job: whether it finished (done, or nothing to do). The
/// caller reboots, the menu being where the operator returns, except after
/// an encryption the volumes asked for that did not finish.
pub fn run_maintenance(mode: BootMode, knobs: InstallKnobs<'_>) -> bool {
    say(&format!("maintenance boot: {}", mode.name()));
    let Some(args) = updater_args(mode, knobs) else { return true };
    let ran = run_updater(&args.iter().map(String::as_str).collect::<Vec<_>>());
    match ran.code {
        Some(0) => {
            say(&format!("{} done; rebooting", mode.name()));
            info!("maintenance {} done", mode.name());
            true
        }
        Some(3) => {
            say(&format!("{}: nothing to do; rebooting to the menu", mode.name()));
            true
        }
        Some(2) => {
            say(&format!("{} refused: {}", mode.name(), ran.reason));
            say(&format!("rebooting to the menu in {} s", PAUSE.as_secs()));
            std::thread::sleep(PAUSE);
            false
        }
        code => {
            say(&format!("{} failed ({}): {}", mode.name(), code.map(|c| c.to_string()).unwrap_or_else(|| "no exit code".into()), ran.reason));
            error!("maintenance {} failed: {}", mode.name(), ran.reason);
            say(&format!("rebooting to the menu in {} s", PAUSE.as_secs()));
            std::thread::sleep(PAUSE);
            false
        }
    }
}

/// The snapshot a trial boot takes before the services (`embra.trial=1`
/// from GRUB: a staged release's first boots), so a copy of STATE and DATA
/// exists before the new brain migrates the knowledge graph. Taken once for
/// the staging the trial belongs to (`--once`, and `--staging` with the
/// one GRUB's block names): a try GRUB repeats keeps the snapshot its first
/// try took, and a later staging of the same release takes its own. A
/// block without one (a stager from before stagings) takes the label
/// alone, as before. A snapshot that cannot be taken is the reason the
/// caller halts on: the try is counted and GRUB falls back.
pub fn run_trial_snapshot(version: &str, staging: Option<&str>) -> Result<(), String> {
    let label = format!("pre-v{version}");
    say(&format!("trial boot of v{version}: taking the snapshot \"{label}\" of STATE and DATA before the knowledge graph migrates"));
    let args = trial_snapshot_args(&label, staging);
    let ran = run_updater(&args.iter().map(String::as_str).collect::<Vec<_>>());
    match ran.code {
        Some(0) => {
            info!("trial snapshot {label} done");
            Ok(())
        }
        Some(3) => {
            match staging {
                Some(s) => info!("trial snapshot {label} exists from an earlier try of staging {s}"),
                None => info!("trial snapshot {label} exists already, and grubenv names no staging"),
            }
            Ok(())
        }
        _ => Err(ran.reason),
    }
}

/// The updater's arguments for a trial's snapshot.
fn trial_snapshot_args(label: &str, staging: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = ["snapshot", "--label", label, "--taken-by", "pending-slot", "--once"].iter().map(|s| s.to_string()).collect();
    if let Some(staging) = staging {
        args.extend(["--staging".to_string(), staging.to_string()]);
    }
    args.push("--console".to_string());
    args
}

/// A scheduled snapshot, before the services; the boot continues whatever
/// the outcome, which is said on the console and in the log. One that did
/// not complete is put on record as well ([`FailedJob`]): a web console
/// shows nothing of the boot consoles, and the session that scheduled the
/// snapshot would never learn that none was taken.
pub fn run_scheduled_snapshot(label: &str) {
    run_scheduled_snapshot_to(label, Path::new(FAILED_JOB_PATH));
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
            put_on_record(&failed, record);
        }
    }
}

/// The outcome of a scheduled job for the consoles of the session.
fn put_on_record(failed: &FailedJob, record: &Path) {
    if let Err(e) = failed.write_to(record) {
        warn!("the scheduled job's outcome could not be put on record at {}: {e}", record.display());
    }
}

/// The record of a scheduled snapshot whose job ended with `code` and the
/// updater's last line `reason`: none for one that was taken (0) and for
/// one that had nothing to do (3), since the record says that a snapshot
/// the operator asked for is not there.
fn failed_snapshot(label: &str, code: Option<i32>, reason: &str) -> Option<FailedJob> {
    match code {
        Some(0) | Some(3) => None,
        _ => Some(FailedJob::new(Job::Snapshot, label, reason)),
    }
}

/// What a scheduled restore came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restored {
    Whole,
    /// Refused, or failed before it changed anything.
    NotBegun,
    /// Ended on the way: its marker stands.
    CutShort,
}

/// Whether a marker is there after a restore ran. The boot had taken its own
/// away before ([`take_marker_at`]), so one that is there is the updater's,
/// of a restore that has begun and has not ended; and one that cannot be
/// looked at is taken for there.
fn marker_stands(path: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Pure: the updater's exit code, and whether a restore that has begun is
/// marked on STATE after its run.
fn restored(code: Option<i32>, marked: bool) -> Restored {
    match (code, marked) {
        (Some(0), _) => Restored::Whole,
        (_, true) => Restored::CutShort,
        (_, false) => Restored::NotBegun,
    }
}

/// A scheduled restore; whether the machine restarts after it. One that
/// changed nothing is said on the boot consoles and put on record, as a
/// snapshot that was not taken is, and the boot goes on.
pub fn run_scheduled_restore(name: &str) -> bool {
    say(&format!("scheduled restore of \"{name}\" before the services start"));
    let ran = run_updater(&["restore", name, "--yes", "--console"]);
    match restored(ran.code, marker_stands(Path::new(MARKER_PATH))) {
        Restored::Whole => {
            say(&format!("restore of \"{name}\" done; rebooting"));
            true
        }
        Restored::NotBegun => {
            say(&format!("restore of \"{name}\" did not run: {}", ran.reason));
            error!("scheduled restore {name} did not run: {}", ran.reason);
            put_on_record(&FailedJob::new(Job::Restore, name, &ran.reason), Path::new(FAILED_JOB_PATH));
            false
        }
        Restored::CutShort => {
            say(&ran.reason);
            error!("scheduled restore {name} failed: {}", ran.reason);
            say(&format!("rebooting in {} s", PAUSE.as_secs()));
            std::thread::sleep(PAUSE);
            true
        }
    }
}

/// The restore that an earlier boot began and did not end, run again from
/// its beginning, or why it could not be.
pub fn finish_restore(name: &str) -> Result<(), String> {
    say(&format!("the restore of \"{name}\" did not finish: it is run again before anything else"));
    let ran = run_updater(&["restore", name, "--yes", "--console"]);
    if ran.code == Some(0) {
        say(&format!("restore of \"{name}\" done; rebooting"));
        return Ok(());
    }
    Err(ran.reason)
}

/// Why a boot stops at a marker that is there and does not read.
pub fn unread_marker_reason(why: &str) -> String {
    format!(
        "what is scheduled for this boot could not be read ({MARKER_PATH}: {why}). It may be a restore that has begun and has not finished, with STATE and DATA partly replaced, so nothing starts on them. The boot menu's Backup and restore entry restores a backup, or starts the machine with what is there"
    )
}

/// Why a boot stops at a restore that could not be finished.
pub fn unfinished_restore_reason(name: &str, why: &str) -> String {
    // A refusal says that nothing was changed by it: true, and no word for
    // a STATE and a DATA that an earlier run left half replaced.
    let why = why.strip_suffix("; nothing was changed").unwrap_or(why);
    format!(
        "a restore of \"{name}\" did not finish, and could not be finished now ({why}). STATE and DATA are partly replaced, so nothing starts on them. The boot menu's Backup and restore entry restores another backup, or starts the machine with what is there"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trial's snapshot is asked for once for its staging, which embrad
    /// reads from GRUB's block before it asks; without one, the label alone.
    #[test]
    fn a_trial_snapshot_is_asked_once_for_the_staging_grubenv_names() {
        let with = trial_snapshot_args("pre-v0.31.0-phase2", Some("0123456789abcdef"));
        assert_eq!(with, ["snapshot", "--label", "pre-v0.31.0-phase2", "--taken-by", "pending-slot", "--once", "--staging", "0123456789abcdef", "--console"]);
        let without = trial_snapshot_args("pre-v0.31.0-phase2", None);
        assert_eq!(without, ["snapshot", "--label", "pre-v0.31.0-phase2", "--taken-by", "pending-slot", "--once", "--console"]);
        let main = include_str!("main.rs");
        let step = &main[main.find("if cmdline.trial() && pid == 1 {").expect("the trial's step")..];
        let step = &step[..step.find("\n    }\n").expect("its end")];
        let read = step.find("boot::staging_of_this_trial()").expect("the staging is read from grubenv");
        assert!(read < step.find("modes::run_trial_snapshot(&version, staging.as_deref())").expect("and passed"), "read before the snapshot");
    }

    /// A scheduled snapshot is put on record when it did not complete, with
    /// the updater's reason, and in no other case: the record says that a
    /// snapshot the operator asked for is not there.
    #[test]
    fn a_scheduled_snapshot_that_did_not_complete_is_put_on_record_and_one_that_did_is_not() {
        let refused = "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk: DATA takes the rest of its disk at the next boot";
        assert_eq!(failed_snapshot("manual", Some(0), ""), None, "taken");
        assert_eq!(failed_snapshot("manual", Some(3), "snapshot \"manual\" exists already; nothing to do"), None, "nothing to do");
        assert_eq!(failed_snapshot("manual", Some(2), refused), Some(FailedJob { job: Job::Snapshot, name: "manual".into(), reason: refused.into() }), "refused");
        assert_eq!(failed_snapshot("nightly", Some(1), "archive /embra/data/x: No space left on device").map(|f| f.name), Some("nightly".into()), "failed on the way");
        let not_started = failed_snapshot("manual", None, "/usr/bin/embra-update could not be started: No such file or directory").unwrap();
        assert!(not_started.reason.contains("could not be started"), "a job that never ran took no snapshot either");
        // What is put on record is what the brain reads back.
        assert_eq!(FailedJob::parse(&not_started.text()), Some(not_started));
    }

    /// A restore that changed nothing lets the boot go on; one that ended on
    /// the way does not, whatever its exit code says.
    #[test]
    fn a_restore_is_told_by_its_exit_code_and_by_the_marker_it_left() {
        assert_eq!(restored(Some(0), false), Restored::Whole);
        for code in [Some(1), Some(2), None] {
            assert_eq!(restored(code, false), Restored::NotBegun, "{code:?}");
            assert_eq!(restored(code, true), Restored::CutShort, "{code:?}");
        }
        // The dispatch: the services start after a restore only where none
        // was begun, and never on one that could not be finished.
        let main = include_str!("main.rs");
        let arm = |name: &str| {
            let at = main.find(&format!("modes::Decision::{name} {{ name }} => {{")).unwrap_or_else(|| panic!("the arm of {name}"));
            let arm = &main[at..];
            &arm[..arm.find("\n        }\n").expect("its end")]
        };
        assert!(arm("RestoreThenReboot").contains("if modes::run_scheduled_restore(&name) {"));
        let finish = arm("FinishRestore");
        let halt = finish.find("halt_system(&modes::unfinished_restore_reason(&name, &why));").expect("the halt");
        assert!(finish[..halt].contains("if let Err(why) = finished {") && halt < finish.find("reboot_system();").expect("the reboot"));
        assert!(finish.trim_end().ends_with("return Ok(());"), "never on to the services: {finish}");
        let said = unfinished_restore_reason("nightly", "restore: \"nightly\" has no archive.tar.gz; nothing was changed");
        assert!(said.contains("(restore: \"nightly\" has no archive.tar.gz)") && said.contains("Backup and restore entry"), "{said}");
    }

    #[test]
    fn a_boot_the_initramfs_marked_runs_the_encryption_whatever_the_line_says() {
        let volumes = EncryptionMark::Volumes("STATE's encryption is unfinished".into());
        for line in [BootMode::Normal, BootMode::Backup, BootMode::Restore, BootMode::Update, BootMode::Passphrase, BootMode::Encrypt] {
            assert_eq!(mode_for(line, Some(&volumes)), BootMode::Encrypt, "{line:?}");
            assert_eq!(mode_for(line, None), line, "no mark: the line's");
        }
        assert_eq!(mode_for(BootMode::Normal, Some(&EncryptionMark::Menu)), BootMode::Encrypt);
        // The mark as embra-init writes it (`volumes::mark_text`).
        assert_eq!(parse_encryption_mark("menu\nembra.mode=encrypt on the kernel line\n"), EncryptionMark::Menu);
        assert_eq!(parse_encryption_mark("volumes\nDATA's encryption is unfinished\n"), EncryptionMark::Volumes("DATA's encryption is unfinished".into()));
        assert!(matches!(parse_encryption_mark(""), EncryptionMark::Volumes(_)), "an unreadable mark halts rather than loops");
        let path = std::env::temp_dir().join(format!("embrad-encrypt-mark-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(read_encryption_mark(&path), None);
        std::fs::write(&path, "volumes\nSTATE carries the label of an encryption under way\n").unwrap();
        assert_eq!(read_encryption_mark(&path), Some(EncryptionMark::Volumes("STATE carries the label of an encryption under way".into())));
        std::fs::remove_file(&path).unwrap();
        assert!(encryption_halt_reason("x").contains("comes back to it"));
    }

    #[test]
    fn an_encryption_boot_runs_the_updaters_encrypt_and_a_passphrase_boot_its_passphrase() {
        let none = InstallKnobs::default();
        assert_eq!(updater_args(BootMode::Encrypt, none), Some(vec!["encrypt".to_string(), "--console".to_string()]));
        assert_eq!(updater_args(BootMode::Passphrase, none), Some(vec!["passphrase".to_string(), "--console".to_string()]));
        assert_eq!(updater_args(BootMode::Update, none).unwrap()[0], "apply");
        assert_eq!(updater_args(BootMode::Backup, none).unwrap()[0], "snapshot");
        assert_eq!(updater_args(BootMode::Restore, none).unwrap()[0], "restore");
        assert_eq!(updater_args(BootMode::Install, none), Some(install_args(none)));
        assert_eq!(updater_args(BootMode::Normal, none), None);
        assert_eq!(resolve(BootMode::Encrypt, Ok(Some(Scheduled::Snapshot { label: "nightly".into() }))), Decision::Maintenance(BootMode::Encrypt), "the marker waits");
        // The dispatch halts after an unfinished encryption the volumes
        // asked for, and reboots after every other job.
        let main = include_str!("main.rs");
        let at = main.find("let finished = modes::run_maintenance(m, knobs);").expect("the dispatch keeps the outcome");
        let tail = &main[at..at + main[at..].find("return Ok(());").expect("its end")];
        let halt = tail.find("halt_system(&modes::encryption_halt_reason(why))").expect("the halt");
        assert!(tail[..halt].contains("if !finished && let Some(modes::EncryptionMark::Volumes(why)) = &mark"), "only for the volumes' mark");
        assert!(halt < tail.find("reboot_system();").expect("the reboot"), "before the reboot");
    }

    #[test]
    fn a_menu_entry_on_the_cmdline_wins_over_the_marker() {
        let snap = Some(Scheduled::Snapshot { label: "nightly".into() });
        assert_eq!(resolve(BootMode::Update, Ok(snap.clone())), Decision::Maintenance(BootMode::Update));
        assert_eq!(resolve(BootMode::Install, Ok(snap.clone())), Decision::Maintenance(BootMode::Install), "an install boot is a maintenance boot: the marker waits");
        assert_eq!(resolve(BootMode::Restore, Ok(None)), Decision::Maintenance(BootMode::Restore));
        assert_eq!(resolve(BootMode::Normal, Ok(snap)), Decision::SnapshotThenServices { label: "nightly".into() });
        assert_eq!(resolve(BootMode::Normal, Ok(Some(Scheduled::Restore { name: "x".into() }))), Decision::RestoreThenReboot { name: "x".into() });
        let begun = Some(Scheduled::BegunRestore { name: "x".into() });
        assert_eq!(resolve(BootMode::Normal, Ok(begun.clone())), Decision::FinishRestore { name: "x".into() });
        assert_eq!(resolve(BootMode::Restore, Ok(begun)), Decision::Maintenance(BootMode::Restore), "the operator's way out of a restore that cannot be finished");
        assert_eq!(resolve(BootMode::Normal, Ok(None)), Decision::Services);
    }

    /// A marker that is there and does not read may be that of a restore that
    /// has begun: no service starts on what it left. The marker stays where
    /// it is, and the menu's entries are the way on.
    #[test]
    fn a_marker_that_does_not_read_starts_no_services() {
        let dir = std::env::temp_dir().join(format!("embrad-unread-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("next-boot");
        assert_eq!(resolve(BootMode::Normal, take_marker_at(&path)), Decision::Services, "none is there");
        // A directory in its place: it is there, and no read of it succeeds, root's either.
        std::fs::create_dir(&path).unwrap();
        for _ in 0..2 {
            let Decision::Unread { why } = resolve(BootMode::Normal, take_marker_at(&path)) else { panic!("it is not none") };
            let reason = unread_marker_reason(&why);
            assert!(reason.contains(&why) && reason.contains("nothing starts on them") && reason.contains("Backup and restore"), "{reason}");
        }
        assert_eq!(resolve(BootMode::Restore, take_marker_at(&path)), Decision::Maintenance(BootMode::Restore));
        std::fs::remove_dir_all(&dir).unwrap();
        let main = include_str!("main.rs");
        let arm = &main[main.find("modes::Decision::Unread { why } => {").expect("the dispatch has the arm")..];
        assert!(arm.find("halt_system(&modes::unread_marker_reason(&why));").unwrap() < arm.find("return Ok(());").unwrap());
    }

    #[test]
    fn a_marker_is_consumed_before_it_is_acted_on() {
        let path = std::env::temp_dir().join(format!("embrad-next-boot-{}", std::process::id()));
        std::fs::write(&path, "mode=snapshot\nlabel=nightly\n").unwrap();
        assert_eq!(take_marker_at(&path).unwrap(), Some(Scheduled::Snapshot { label: "nightly".into() }));
        assert!(!path.exists(), "the marker is gone before the job runs");
        assert_eq!(take_marker_at(&path).unwrap(), None);
        std::fs::write(&path, "mode=restore\nname=2026-11-05_101200_manual\n").unwrap();
        assert_eq!(take_marker_at(&path).unwrap(), Some(Scheduled::Restore { name: "2026-11-05_101200_manual".into() }));
        assert!(!path.exists());
        // The marker of a restore that has begun is the updater's to take
        // away: a power cut during its second run finds it again.
        let begun = Scheduled::BegunRestore { name: "2026-11-05_101200_manual".into() };
        std::fs::write(&path, begun.text()).unwrap();
        for _ in 0..2 {
            assert_eq!(take_marker_at(&path).unwrap(), Some(begun.clone()));
        }
        std::fs::write(&path, "mode=dance\n").unwrap();
        assert_eq!(take_marker_at(&path).unwrap(), None);
        assert!(!path.exists(), "a marker that names no job is taken away as well");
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
