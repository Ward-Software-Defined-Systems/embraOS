//! The operator's system commands: `/reboot` (a restart, or a power-off
//! with `halt`), `/backup` and `/update`. None of them is a tool: an OS
//! action is the operator's decision, typed as a command, and the tool
//! manifest the model sees does not move.

use embra_common::proto::brain::{
    ConversationRequest, ConversationResponse, SystemMessage, SystemMessageType, conversation_request, conversation_response,
};
use tokio::sync::mpsc;
use tonic::Status;

/// The process PID 1 is, as the kernel names it.
pub(super) const PID_ONE_COMM: &str = "/proc/1/comm";

/// What `/reboot` does with its argument and PID 1's name.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RebootDecision {
    /// Not embraOS: PID 1 is not embrad.
    Refused(String),
    /// `/reboot` alone: say what a reboot does and ask for `/reboot now`.
    Explain(String),
    /// `/reboot now`: SIGTERM to PID 1, which stops the services in order
    /// and reboots through the boot menu.
    Reboot,
    /// `/reboot halt`: SIGUSR2 to PID 1, which stops the services in order
    /// and powers the machine off. The text is what the operator is told
    /// first: a job scheduled for the next boot waits for the power button.
    PowerOff(String),
}

pub(super) fn pid_one_is_embrad(comm: Option<&str>) -> bool {
    comm.map(str::trim) == Some("embrad")
}

/// Pure: the argument, the text of `/proc/1/comm`, what a session scheduled
/// for the next boot (named, since the reboot runs it), and whether an
/// update is being staged.
pub(super) fn reboot_decision(args: &str, pid_one_comm: Option<&str>, scheduled: Option<&str>, staging: bool) -> RebootDecision {
    if !pid_one_is_embrad(pid_one_comm) {
        return RebootDecision::Refused(
            "Not running on embraOS: PID 1 is not embrad, so there is nothing to reboot from here.".to_string(),
        );
    }
    if staging {
        return RebootDecision::Refused("An update is being staged; /update status shows it. Reboot once it says staged.".to_string());
    }
    let job = scheduled.map(|j| format!(" The next boot first runs {j}.")).unwrap_or_default();
    match args.trim() {
        "now" => RebootDecision::Reboot,
        "halt" => RebootDecision::PowerOff(format!(
            "Stopping embraOS and powering the machine off. Every session is kept; switch the machine on again to come back through the boot menu.{job}"
        )),
        "" => RebootDecision::Explain(format!(
            "Reboot embraOS? Every session is kept; a turn in flight is cut and kept as far as it got, and the console disconnects for about a minute while the machine comes back through the boot menu.{job} Type /reboot now to proceed, or /reboot halt to stop embraOS and power the machine off instead."
        )),
        other => RebootDecision::Explain(format!(
            "Unknown argument '{other}'. /reboot explains, /reboot now reboots, /reboot halt powers the machine off."
        )),
    }
}

pub(super) async fn handle_reboot_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                        content,
                        msg_type: kind as i32,
                    })),
                }))
                .await;
        }
    };
    let comm = std::fs::read_to_string(PID_ONE_COMM).ok();
    let scheduled = scheduled_words(&scheduled_job());
    match reboot_decision(args, comm.as_deref(), scheduled.as_deref(), update_running()) {
        RebootDecision::Refused(msg) => send(msg, SystemMessageType::Error).await,
        RebootDecision::Explain(msg) => send(msg, SystemMessageType::Info).await,
        RebootDecision::Reboot => {
            send(
                "Rebooting embraOS now. The console disconnects; reconnect in about a minute.".to_string(),
                SystemMessageType::Info,
            )
            .await;
            // The frame leaves before the stack is stopped.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // SAFETY: kill(2) with a pid and a signal; no pointer. SIGTERM to
            // embrad (PID 1) ends its reconcile loop, which stops the
            // services in reverse order and reboots.
            let rc = unsafe { libc::kill(1, libc::SIGTERM) };
            if rc != 0 {
                send(
                    format!("The reboot signal could not be sent: {}", std::io::Error::last_os_error()),
                    SystemMessageType::Error,
                )
                .await;
            }
        }
        RebootDecision::PowerOff(msg) => {
            send(msg, SystemMessageType::Info).await;
            // The frame leaves before the stack is stopped.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // SAFETY: as above. SIGUSR2 ends embrad's reconcile loop the
            // same way, and the machine is powered off where SIGTERM
            // restarts it (`embrad::reconcile::run`).
            let rc = unsafe { libc::kill(1, libc::SIGUSR2) };
            if rc != 0 {
                send(
                    format!("The power-off signal could not be sent: {}", std::io::Error::last_os_error()),
                    SystemMessageType::Error,
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reboot_is_refused_when_pid_one_is_not_embrad() {
        assert!(matches!(reboot_decision("now", Some("systemd\n"), None, false), RebootDecision::Refused(_)));
        assert!(matches!(reboot_decision("now", None, None, false), RebootDecision::Refused(_)));
        assert!(matches!(reboot_decision("", Some("init"), None, false), RebootDecision::Refused(_)));
    }

    #[test]
    fn reboot_explains_first_and_acts_on_now() {
        assert!(matches!(reboot_decision("", Some("embrad\n"), None, false), RebootDecision::Explain(m) if m.contains("/reboot now")));
        assert!(matches!(reboot_decision("", Some("embrad\n"), Some("a snapshot \"nightly\" of STATE and DATA"), false), RebootDecision::Explain(m) if m.contains("first runs a snapshot \"nightly\"")));
        assert_eq!(reboot_decision("now", Some("embrad\n"), None, false), RebootDecision::Reboot);
        assert_eq!(reboot_decision("  now ", Some("embrad"), None, false), RebootDecision::Reboot);
        assert!(matches!(reboot_decision("please", Some("embrad"), None, false), RebootDecision::Explain(m) if m.contains("please")));
        // A marker that does not read is a job as well: the boot stops at it, and the operator is told before.
        assert_eq!(scheduled_words(&Ok(None)), None);
        let words = scheduled_words(&Err(std::io::Error::other("Input/output error"))).expect("it is no missing one");
        assert!(matches!(reboot_decision("", Some("embrad"), Some(&words), false), RebootDecision::Explain(m) if m.contains("The next boot first runs a job that could not be read (/embra/state/next-boot: Input/output error), at which the boot stops; /backup create")));
    }

    /// Neither a reboot nor a power-off cuts an update that is being staged.
    #[test]
    fn a_reboot_waits_for_an_update_that_is_being_staged() {
        for args in ["now", "halt", ""] {
            assert!(matches!(reboot_decision(args, Some("embrad"), None, true), RebootDecision::Refused(m) if m.contains("/update status shows it")), "{args}");
        }
        // And the command asks whether one is.
        let asked = ["reboot_decision(args, comm.as_deref(), ", "scheduled.as_deref(), update_running())"].concat();
        assert_eq!(include_str!("update.rs").matches(&asked).count(), 1, "{asked}");
    }

    /// `/reboot halt` powers the machine off without a second question, as
    /// `/reboot now` restarts it; `/reboot` alone names both, and so does
    /// the answer to a word that is neither. A job scheduled for the next
    /// boot is named: it waits until the machine is switched on again.
    #[test]
    fn reboot_halt_powers_off_and_the_explanation_names_it() {
        assert!(matches!(reboot_decision("halt", Some("embrad\n"), None, false), RebootDecision::PowerOff(m) if m.contains("powering the machine off")));
        assert!(matches!(reboot_decision(" halt ", Some("embrad"), None, false), RebootDecision::PowerOff(_)));
        assert!(matches!(
            reboot_decision("halt", Some("embrad"), Some("a restore of \"nightly\""), false),
            RebootDecision::PowerOff(m) if m.contains("The next boot first runs a restore of \"nightly\"")
        ));
        assert!(matches!(reboot_decision("", Some("embrad"), None, false), RebootDecision::Explain(m) if m.contains("/reboot now") && m.contains("/reboot halt")));
        assert!(matches!(reboot_decision("off", Some("embrad"), None, false), RebootDecision::Explain(m) if m.contains("'off'") && m.contains("/reboot halt")));
        // Not embraOS: nothing here is powered off either.
        assert!(matches!(reboot_decision("halt", Some("systemd"), None, false), RebootDecision::Refused(_)));
    }
}

// ── Backups: /backup ────────────────────────────────────────────────────

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// The OS's updater; the brain runs it as a child for the operator's commands.
pub(crate) const UPDATER: &str = "/usr/bin/embra-update";
/// What a session schedules for the next boot (embrad reads and removes the
/// marker before the services start): a snapshot or a restore.
use embra_boot::next_boot::{MARKER_PATH, Scheduled};
/// The web console's route for a backup (`embra-web/src/backups.rs`): a GET
/// downloads one, a PUT uploads one.
pub(super) const BACKUP_ROUTE: &str = "/api/backups/";
/// How long a run of the updater that answers at once may take. A check is
/// the longest: it asks for the manifest and for its signature, and the
/// updater gives a server that sends nothing 60 s each time
/// (`embra-update/src/fetch.rs::SILENCE`) and then says so. It is given
/// longer than that here, so that its reason is the one the operator reads.
const UPDATER_TIMEOUT: Duration = Duration::from_secs(150);

/// A restore a session asked for, waiting for its exact confirmation; any
/// other message, or any slash command, cancels it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBackupRestore {
    pub name: String,
}

/// The confirmation a pending restore waits for.
pub(super) fn restore_confirmation(name: &str) -> String {
    format!("restore {name}")
}

/// Whether the operator's message is the confirmation, exactly.
pub(super) fn confirms_restore(pending: &PendingBackupRestore, message: &str) -> bool {
    message.trim() == restore_confirmation(&pending.name)
}

/// A label or a backup name: letters, digits, `_`, `.` and `-`, starting
/// with a letter or digit; the updater's own grammar (`cli.rs`), so a word
/// the brain accepts is one the updater accepts.
pub(super) fn valid_word(s: &str, max: usize) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    s.len() <= max && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The job scheduled for the next boot, read from the marker.
pub(super) fn scheduled_job() -> std::io::Result<Option<Scheduled>> {
    Scheduled::read_from(std::path::Path::new(MARKER_PATH))
}

/// What the next boot runs first, in words; none without a job. A marker that
/// does not read is one that the boot stops at.
pub(super) fn scheduled_words(job: &std::io::Result<Option<Scheduled>>) -> Option<String> {
    match job {
        Ok(job) => job.as_ref().map(Scheduled::describe),
        Err(e) => Some(format!("a job that could not be read ({MARKER_PATH}: {e}), at which the boot stops; /backup create or /backup restore schedules one in its place")),
    }
}

/// Write the marker, whole and onto the disk.
pub(super) async fn write_marker(job: &Scheduled) -> Result<(), String> {
    let job = job.clone();
    tokio::task::spawn_blocking(move || job.write_to(std::path::Path::new(MARKER_PATH)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not write {MARKER_PATH}: {e}"))
}

/// What a run of the updater came to.
pub(crate) struct UpdaterRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl UpdaterRun {
    /// The last non-empty stderr line: the updater's reason.
    pub fn reason(&self) -> String {
        self.stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no reason given").trim().to_string()
    }
}

/// What follows the updater's own lines once an apply has ended. After an
/// exit 3, nothing to do, that is nothing: why stands in the last of those
/// lines, and its stderr is empty.
fn apply_ended(code: Option<i32>, stderr: &str) -> Option<(String, SystemMessageType)> {
    match code {
        Some(0) => Some(("Staged. /reboot now boots the staged release; if it does not come up, GRUB falls back to this one.".to_string(), SystemMessageType::Info)),
        Some(3) => None,
        code => {
            let reason = UpdaterRun { code, stdout: String::new(), stderr: stderr.to_string() }.reason();
            Some((format!("The update was not staged: {reason}"), SystemMessageType::Error))
        }
    }
}

pub(crate) async fn run_updater(args: &[&str]) -> Result<UpdaterRun, String> {
    let mut cmd = crate::tools::subprocess(UPDATER);
    cmd.args(args).stdin(std::process::Stdio::null());
    let out = tokio::time::timeout(UPDATER_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("{UPDATER} did not answer within {} s", UPDATER_TIMEOUT.as_secs()))?
        .map_err(|e| format!("{UPDATER} could not be run: {e}"))?;
    Ok(UpdaterRun {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    })
}

/// What the updater said of the room a snapshot has (`snapshot --check`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Room {
    /// It fits: the snapshot is scheduled.
    Fits,
    /// It does not: the updater's sentence, with the ways to room.
    Short(String),
    /// The updater did not answer the question (it could not be run, or
    /// ended another way): the snapshot is scheduled as before, and the
    /// boot that takes it applies the rule itself.
    Unknown,
}

/// Pure: the room from the run of `snapshot --check`. Only a refusal in the
/// updater's own words is one; a run that ended on its usage is no answer.
pub(super) fn room_of(run: &Result<UpdaterRun, String>) -> Room {
    match run {
        Ok(run) if run.code == Some(0) => Room::Fits,
        Ok(run) if run.code == Some(2) => match run.reason().strip_prefix(REFUSED) {
            Some(why) => Room::Short(why.to_string()),
            None => Room::Unknown,
        },
        _ => Room::Unknown,
    }
}

/// How the updater starts a refusal's line.
const REFUSED: &str = "refused: ";

/// What the operator is told of a snapshot that was scheduled for this boot
/// and not taken, or of a restore that did not run
/// (`embra_boot::status::FailedJob`, embrad's record): by `/backup status`,
/// and once by the first console of the session.
pub(super) fn failed_job_words(failed: &embra_boot::FailedJob) -> String {
    let (what, said, end) = match failed.job {
        embra_boot::Job::Snapshot => ("snapshot", "scheduled for this boot was not taken", ""),
        embra_boot::Job::Restore => ("restore of", "scheduled for this boot did not run, and nothing was changed", "; nothing was changed"),
    };
    let why = [REFUSED, "restore: "].iter().find_map(|start| failed.reason.strip_prefix(start)).unwrap_or(&failed.reason);
    let why = why.strip_suffix(end).unwrap_or(why);
    let stop = if why.ends_with('.') { "" } else { "." };
    format!("The {what} \"{}\" {said}: {why}{stop}", failed.name)
}

/// Whether a console of this boot was told of the job that did not run.
static FAILED_JOB_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the first console that attaches a session in this boot is told of a
/// snapshot or a restore that was scheduled for the boot and did not run
/// (embrad's record): the sentence, once. The attach says it after the
/// session's history, so it stays on the screen; a notice handed over when
/// the brain starts would reach a console before its attach, which clears
/// what the console shows.
pub(super) fn failed_job_for_the_first_attach() -> Option<String> {
    said_once(&FAILED_JOB_SAID, embra_boot::FailedJob::read())
}

fn said_once(said: &std::sync::atomic::AtomicBool, record: Option<embra_boot::FailedJob>) -> Option<String> {
    let record = record?;
    (!said.swap(true, std::sync::atomic::Ordering::SeqCst)).then(|| failed_job_words(&record))
}

/// The names of the complete backups in the updater's `list --names`
/// answer: its lines that are a name. A line that is not one is no backup:
/// an updater that says in a line that there are none is not counted as
/// one.
pub(super) fn backup_names(stdout: &str) -> Vec<String> {
    stdout.lines().map(str::trim).filter(|line| valid_word(line, 80)).map(str::to_string).collect()
}

/// A `list` line's name and whether the entry is complete (`ok`).
pub(super) fn listed_entry(line: &str) -> Option<(&str, bool)> {
    let mut parts = line.split("  ");
    let name = parts.next()?.trim();
    if name.is_empty() || name.starts_with("no backups") {
        return None;
    }
    let state = parts.next().map(str::trim);
    Some((name, state == Some("ok")))
}

const BACKUP_USAGE: &str = "Usage: /backup create [label] | list | restore <name> | delete <name> | upload | status\n  A snapshot or a restore runs at the next boot, before the database starts (a copy of the live database would be inconsistent): /backup create schedules the snapshot and the boot continues into the session; /backup restore asks for its confirmation, then schedules it and the machine reboots after it. The boot menu's Backup and restore entries do the same from the console. /backup upload says how a backup downloaded earlier, from this machine or another, comes back through the web console.";

/// What `/backup upload` answers. The upload itself is the web console's
/// (`PUT /api/backups/<name>`): the brain holds neither the file nor the
/// console's token, and never prints the console's URL.
pub(super) fn upload_instructions() -> String {
    format!(
        "A backup comes back through the web console, from a browser on another machine: in the sidebar, /backup with the action upload, then the .tar.gz that was downloaded. The machine checks the archive while it arrives; a file that is not a backup of embraOS, a damaged one or one cut short is refused, and nothing of it is kept. Taken in, it is listed by /backup list as uploaded and restored like any other: /backup restore <name> and /reboot now, which are answered during setup too, or the boot menu's Restore entry. Its name is the file's without .tar.gz, or the one typed in the form. Without a browser, the same route takes the file from the command line of another machine: curl -T <file>.tar.gz 'https://<this machine>:3345{BACKUP_ROUTE}<name>?token=<the console's token>', with --cacert <this machine's CA certificate>, or -k to accept the console's certificate unseen: it is from this machine's own CA. Where a console passphrase is set, curl logs in first and keeps the session: curl -c cookies -H 'Content-Type: application/json' --data @- 'https://<this machine>:3345/api/login?token=<the console's token>', with {{\"passphrase\": \"…\"}} typed on its input, then -b cookies on the upload."
    )
}

pub(super) async fn handle_backup_command(
    args: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    pending_restore: &Arc<Mutex<Option<PendingBackupRestore>>>,
) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                        content,
                        msg_type: kind as i32,
                    })),
                }))
                .await;
        }
    };
    let (sub, rest) = match args.trim().split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (args.trim(), ""),
    };
    match sub {
        "" | "status" => {
            let job = scheduled_job();
            let ready = if job.is_ok() { " /reboot now when ready." } else { "" };
            let scheduled = scheduled_words(&job).map(|words| format!("Scheduled for the next boot: {words}.{ready}"));
            let count = match run_updater(&["list", "--names"]).await {
                Ok(run) if run.code == Some(0) => format!("{} complete backup(s) under /embra/data/backups.", backup_names(&run.stdout).len()),
                Ok(run) => format!("The backups could not be listed: {}", run.reason()),
                Err(e) => format!("The backups could not be listed: {e}"),
            };
            let mut text = count;
            if let Some(failed) = embra_boot::FailedJob::read() {
                text.push('\n');
                text.push_str(&failed_job_words(&failed));
            }
            if let Some(s) = scheduled {
                text.push('\n');
                text.push_str(&s);
            }
            if sub.is_empty() {
                text.push('\n');
                text.push_str(BACKUP_USAGE);
            }
            send(text, SystemMessageType::Info).await;
        }
        "help" => send(BACKUP_USAGE.to_string(), SystemMessageType::Info).await,
        "upload" => send(upload_instructions(), SystemMessageType::Info).await,
        "create" => {
            let label = if rest.is_empty() { "manual" } else { rest };
            if !valid_word(label, 32) {
                send(format!("Not a label: {label:?} (letters, digits, _ . -; 32 at most)."), SystemMessageType::Error).await;
                return;
            }
            // The room first. A snapshot DATA has no room for is refused by
            // the boot it is scheduled for, on consoles this session does
            // not see: it is said here, and nothing is scheduled.
            if let Room::Short(why) = room_of(&run_updater(&["snapshot", "--check"]).await) {
                let stop = if why.ends_with('.') { "" } else { "." };
                send(format!("Not scheduled: {why}{stop}"), SystemMessageType::Error).await;
                return;
            }
            let replaced = scheduled_job().ok().flatten();
            match write_marker(&Scheduled::Snapshot { label: label.to_string() }).await {
                Ok(()) => {
                    let mut msg = format!(
                        "Scheduled: the next boot takes a snapshot \"{label}\" of STATE and DATA before the database starts, then continues into the session. /reboot now when ready."
                    );
                    if let Some(prev) = replaced {
                        msg.push_str(&format!(" (This replaces {} that was scheduled.)", prev.describe()));
                    }
                    send(msg, SystemMessageType::Info).await;
                }
                Err(e) => send(format!("The snapshot could not be scheduled: {e}"), SystemMessageType::Error).await,
            }
        }
        "list" => match run_updater(&["list"]).await {
            Ok(run) if run.code == Some(0) => {
                let mut lines = Vec::new();
                for line in run.stdout.lines().filter(|l| !l.trim().is_empty()) {
                    lines.push(line.to_string());
                    if let Some((name, true)) = listed_entry(line) {
                        lines.push(format!("web: {BACKUP_ROUTE}{name}"));
                    }
                }
                send(lines.join("\n"), SystemMessageType::Info).await;
            }
            Ok(run) => send(format!("The backups could not be listed: {}", run.reason()), SystemMessageType::Error).await,
            Err(e) => send(format!("The backups could not be listed: {e}"), SystemMessageType::Error).await,
        },
        "delete" => {
            if !valid_word(rest, 80) {
                send("Usage: /backup delete <name> (a name from /backup list).".to_string(), SystemMessageType::Error).await;
                return;
            }
            match run_updater(&["delete", rest]).await {
                Ok(run) if run.code == Some(0) => send(run.stdout.trim().to_string(), SystemMessageType::Info).await,
                Ok(run) => send(run.reason(), SystemMessageType::Error).await,
                Err(e) => send(format!("The backup could not be deleted: {e}"), SystemMessageType::Error).await,
            }
        }
        "restore" => {
            if !valid_word(rest, 80) {
                send("Usage: /backup restore <name> (a name from /backup list).".to_string(), SystemMessageType::Error).await;
                return;
            }
            let names: Vec<String> = match run_updater(&["list", "--names"]).await {
                Ok(run) if run.code == Some(0) => backup_names(&run.stdout),
                Ok(run) => {
                    send(format!("The backups could not be listed: {}", run.reason()), SystemMessageType::Error).await;
                    return;
                }
                Err(e) => {
                    send(format!("The backups could not be listed: {e}"), SystemMessageType::Error).await;
                    return;
                }
            };
            if !names.iter().any(|n| n == rest) {
                send(format!("No complete backup named \"{rest}\" (/backup list shows them)."), SystemMessageType::Error).await;
                return;
            }
            *pending_restore.lock().await = Some(PendingBackupRestore { name: rest.to_string() });
            send(
                format!(
                    "Restore \"{rest}\" at the next boot? It replaces STATE and DATA with the snapshot (the knowledge graph, the sessions, the workspace); what is there now is not kept unless you /backup create first. Type: {}",
                    restore_confirmation(rest)
                ),
                SystemMessageType::Info,
            )
            .await;
        }
        _ => send(BACKUP_USAGE.to_string(), SystemMessageType::Error).await,
    }
}

/// The operator's next message against a pending restore: the exact
/// confirmation schedules it, anything else cancels it.
pub(super) async fn handle_restore_answer(
    pending: &PendingBackupRestore,
    message: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                        content,
                        msg_type: kind as i32,
                    })),
                }))
                .await;
        }
    };
    if !confirms_restore(pending, message) {
        send(format!("Restore of \"{}\" not scheduled.", pending.name), SystemMessageType::Info).await;
        return;
    }
    match write_marker(&Scheduled::Restore { name: pending.name.clone() }).await {
        Ok(()) => {
            send(
                format!(
                    "Scheduled: the next boot restores \"{}\" before the database starts, then reboots. /reboot now when ready.",
                    pending.name
                ),
                SystemMessageType::Info,
            )
            .await
        }
        Err(e) => send(format!("The restore could not be scheduled: {e}"), SystemMessageType::Error).await,
    }
}

/// A restore that waited for its confirmation and got a command instead: it
/// is said, and no longer waits. The confirmation is a plain message, and a
/// command is not it.
pub(super) async fn cancel_pending_restore(
    pending_restore: &Arc<Mutex<Option<PendingBackupRestore>>>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) {
    drop_pending_restore(pending_restore, "a command arrived instead of the confirmation", tx).await;
}

async fn drop_pending_restore(
    pending_restore: &Arc<Mutex<Option<PendingBackupRestore>>>,
    why: &str,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) {
    let cancelled = pending_restore.lock().await.take();
    if let Some(pending) = cancelled {
        let _ = tx
            .send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                    content: format!("Restore of '{}' not scheduled ({why}).", pending.name),
                    msg_type: SystemMessageType::Info as i32,
                })),
            }))
            .await;
    }
}

// ── Commands before a session: the wizard, Learning Mode ────────────────

/// What a command is to the stages that run before any session.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SetupCommand {
    Backup,
    /// The provider gateway's certificate authority goes in before the
    /// provider is set up.
    Ca,
    /// The font and the size of the console the setup is answered in are
    /// chosen without waiting for the setup to end.
    Font,
    /// The licence's text: the first boot's first question is about it.
    License,
    /// The console login (`/login`, `/lock`): the first boot's second
    /// question is about it.
    Login,
    /// A native model's file (experimental) is installed, watched and
    /// removed while the setup runs: the setup's own question may be
    /// waiting for a download.
    Native,
    /// A machine on a network without DHCP is given its address before
    /// anything that needs the network.
    Network,
    Reboot,
    /// The look of the console the setup is answered in is chosen without
    /// waiting for the setup to end.
    Theme,
    /// A console URL someone else has seen is replaced without waiting for
    /// the setup to end.
    WebToken,
    /// Any other: answered once the setup is complete.
    Later,
}

pub(super) fn setup_command(command: &str) -> SetupCommand {
    match command.trim() {
        "/backup" => SetupCommand::Backup,
        "/ca" => SetupCommand::Ca,
        "/font" => SetupCommand::Font,
        "/license" => SetupCommand::License,
        "/lock" | "/login" => SetupCommand::Login,
        "/native" => SetupCommand::Native,
        "/network" => SetupCommand::Network,
        "/reboot" => SetupCommand::Reboot,
        "/theme" => SetupCommand::Theme,
        "/web-token" => SetupCommand::WebToken,
        _ => SetupCommand::Later,
    }
}

/// The one line any other command gets before a session. It says nothing of
/// the command but that it was not run: the word may be one no command has.
pub(super) fn later_notice(command: &str) -> String {
    let shown = super::said_back(command);
    format!("Not run: {shown}. Commands are answered once setup is complete (the configuration, then Learning Mode); until then /backup, /ca, /font, /license, /lock, /login, /native, /network, /reboot, /theme and /web-token are.")
}

/// The command that sets Learning Mode aside at the console it is typed at
/// ([`SetupCommands::sets_aside`]).
const SETS_ASIDE: &str = "/provider";

/// What a command is told in Learning Mode besides `later_notice`.
fn set_aside_hint() -> String {
    format!(" {SETS_ASIDE} sets Learning Mode aside, and every command is answered then.")
}

/// What the stages before a session do with a client's frame: the
/// configuration wizard, Learning Mode and the identity import's dialogue.
/// Each reads the stream itself and wants the operator's messages alone, and
/// a command sent then used to be dropped without a word. A machine that is
/// installed again is restored from exactly there (a backup uploaded through
/// the web console, `/backup restore`, `/reboot now`), and the provider
/// gateway's certificate authority is imported there, ahead of the
/// provider's setup (`/ca import`), and a machine on a network without
/// DHCP is given its address there (`/network static`), and a console URL
/// that someone else has seen is replaced there (`/web-token rotate`), and
/// the look of the console all of that is done in is chosen there
/// (`/theme`, and its font and the size of its text, `/font`), and a native
/// model's file is installed and watched there (`/native`: the setup's own
/// question may wait for a download), and the licence's text is read there,
/// which the first question is about (`/license`), and the console login is
/// set there, which the second is about (`/login`, `/lock`). So `/backup`,
/// `/ca`, `/font`, `/license`, `/lock`, `/login`, `/native`, `/network`,
/// `/reboot`, `/theme` and `/web-token` are answered as in a session (of
/// `/native`, the forms that change no stored configuration), the answers
/// of the console login's open question and the confirmation of a restore
/// are taken, and any other command gets one line.
#[derive(Clone)]
pub(crate) struct SetupCommands {
    tx: mpsc::Sender<Result<ConversationResponse, Status>>,
    pending_restore: Arc<Mutex<Option<PendingBackupRestore>>>,
    /// The stream's console login (`login::Flow`), whose question takes the
    /// messages that answer it.
    login: Arc<super::login::Flow>,
    /// The stream's side of the mirror. A console attaches when it starts,
    /// and at a first boot that is during the setup: the attach the stages
    /// pass by still says whether the console is shown every turn once its
    /// session runs.
    mirror: Arc<super::mirror::Outlet>,
    /// That attach itself, the last one the stages passed by: no session
    /// was there to show it, and it is answered once the stream reaches
    /// its session (`attach_passed_by`).
    attached: Arc<std::sync::Mutex<Option<embra_common::proto::brain::SessionAttach>>>,
    /// What the stage asks its console, held against what a command asks.
    question: super::questions::StageQuestion,
    /// The `/provider` that set Learning Mode aside at this console. It is
    /// answered once the stage has let go (`set_aside`).
    aside: Arc<std::sync::Mutex<Option<ConversationRequest>>>,
}

impl SetupCommands {
    /// The door of a console whose stream is `tx`, with no login and no
    /// other console beside it.
    #[cfg(test)]
    pub(crate) fn for_a_test(tx: &mpsc::Sender<Result<ConversationResponse, Status>>) -> Self {
        Self::new(tx, &Arc::default(), &Arc::new(super::login::Flow::nowhere()), &super::mirror::Outlet::for_a_test())
    }

    pub(super) fn new(
        tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
        pending_restore: &Arc<Mutex<Option<PendingBackupRestore>>>,
        login: &Arc<super::login::Flow>,
        mirror: &Arc<super::mirror::Outlet>,
    ) -> Self {
        SetupCommands {
            tx: tx.clone(),
            pending_restore: Arc::clone(pending_restore),
            login: Arc::clone(login),
            mirror: Arc::clone(mirror),
            attached: Arc::new(std::sync::Mutex::new(None)),
            question: super::questions::StageQuestion::new(tx),
            aside: Arc::default(),
        }
    }

    /// Whether the operator set Learning Mode aside at this console. A
    /// provider that refuses every call would hold it there for good: a key
    /// that was revoked, a model that is gone, a server at another address.
    pub(crate) fn sets_aside(&self) -> bool {
        self.aside.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
    }

    /// The command that did it, once: the first request of what follows.
    pub(super) fn set_aside(&self) -> Option<ConversationRequest> {
        self.aside.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// What a stage asks its console goes through here, and nothing else
    /// does: a question sent past it would stand over one a command asked,
    /// which takes the answer.
    pub(crate) fn question(&self) -> &super::questions::StageQuestion {
        &self.question
    }

    /// The stage has ended, here or at another console. The console leaves
    /// its question with the mode, so none waits for an answer here either:
    /// the next line typed would be taken for a passphrase.
    pub(super) async fn stage_is_over(&self) {
        self.question.answered().await;
        self.login.leave(&self.tx).await;
        drop_pending_restore(&self.pending_restore, "the setup went on without its confirmation", &self.tx).await;
    }

    /// The stage has ended and the console's mode is what it was: a question
    /// of the stage's that it shows, the import's, goes by itself.
    pub(super) async fn stage_is_left(&self) {
        self.question.left().await;
        self.stage_is_over().await;
    }

    /// Whether a question that a command asked waits for its answer here.
    async fn asks_over_the_stage(&self) -> bool {
        self.login.is_open().await || self.pending_restore.lock().await.is_some()
    }

    /// The attach the console sent while the setup or Learning Mode ran,
    /// once. It was answered with nothing then, and is answered as every
    /// attach is when the stream reaches its session: the console that did
    /// not finish the first boot's setup is shown the session it ended in,
    /// and its status line, in place of the setup's question it still shows.
    pub(super) fn attach_passed_by(&self) -> Option<embra_common::proto::brain::SessionAttach> {
        self.attached.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// The client's stream, which the door answers on: a stage that is
    /// handed the door speaks to the client through the same one.
    pub(crate) fn stream(&self) -> &mpsc::Sender<Result<ConversationResponse, Status>> {
        &self.tx
    }

    /// One frame. `Some(text)` is the operator's message for the stage: an
    /// answer to the wizard, a line of the learning conversation. `None`:
    /// the frame was taken here, or it is one the stages never read (an
    /// attach, whose ask to be shown every turn is kept).
    ///
    /// A question that a command asked here (`/login set`, a restore's
    /// confirmation) takes the place of the stage's on the console. Once it
    /// is over the stage's is asked again (`StageQuestion`): it still waits,
    /// and a key would be typed into it without its mask.
    pub(crate) async fn take(&self, req: ConversationRequest) -> Option<String> {
        self.sort(req, false).await
    }

    /// `take` for Learning Mode while it waits for the operator's line, and
    /// for nothing else: it runs on a configuration that is stored, which
    /// `/provider` can change, and that command sets it aside (`sets_aside`).
    pub(crate) async fn take_or_be_set_aside(&self, req: ConversationRequest) -> Option<String> {
        self.sort(req, true).await
    }

    async fn sort(&self, req: ConversationRequest, can_be_set_aside: bool) -> Option<String> {
        let over = self.asks_over_the_stage().await;
        if over || matches!(req.request_type, Some(conversation_request::RequestType::SlashCommand(_))) {
            self.question.cover().await;
        }
        let message = self.sorted(req, can_be_set_aside).await;
        if message.is_some() {
            self.question.answered().await;
            return message;
        }
        if self.sets_aside() {
            return None;
        }
        let asks = self.asks_over_the_stage().await;
        if over || asks {
            self.question.displaced().await;
        }
        if !asks {
            self.question.uncover().await;
        }
        None
    }

    async fn sorted(&self, req: ConversationRequest, can_be_set_aside: bool) -> Option<String> {
        // The console login's open question takes its answers first: a
        // passphrase is never the stage's (the wizard would store it as a
        // name, Learning Mode would send it to the model). A command ends
        // the question and is answered below.
        if self.login.take(&req, &self.tx).await {
            return None;
        }
        match req.request_type {
            Some(conversation_request::RequestType::UserMessage(um)) => {
                // A pending `/backup restore`: this message is its answer,
                // the exact confirmation or anything else, and never the
                // stage's (the wizard would store it as a name, Learning
                // Mode would send it to the model).
                if let Some(pending) = self.pending_restore.lock().await.take() {
                    handle_restore_answer(&pending, &um.content, &self.tx).await;
                    return None;
                }
                Some(um.content)
            }
            Some(conversation_request::RequestType::SlashCommand(cmd)) => {
                cancel_pending_restore(&self.pending_restore, &self.tx).await;
                if can_be_set_aside && cmd.command.trim() == SETS_ASIDE {
                    let request = ConversationRequest { request_type: Some(conversation_request::RequestType::SlashCommand(cmd)) };
                    *self.aside.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(request);
                    return None;
                }
                match setup_command(&cmd.command) {
                    SetupCommand::Backup => handle_backup_command(&cmd.args, &self.tx, &self.pending_restore).await,
                    SetupCommand::Ca => super::ca::handle_ca_command(&cmd.args, &self.tx).await,
                    SetupCommand::Font => super::font::handle_font_command(&cmd.args, &self.tx).await,
                    SetupCommand::License => {
                        super::license::handle_license_command(&cmd.args, &self.tx, &crate::license::License::machine()).await;
                    }
                    SetupCommand::Login => self.login.command(&cmd.command, &cmd.args, &self.tx).await,
                    SetupCommand::Native => {
                        use crate::native_model::{Env, jobs::Jobs};
                        super::native::handle_native_before_a_session(&cmd.args, &self.tx, &Env::in_force(), Jobs::shared()).await
                    }
                    SetupCommand::Network => super::network::handle_network_command(&cmd.args, &self.tx).await,
                    SetupCommand::Reboot => handle_reboot_command(&cmd.args, &self.tx).await,
                    SetupCommand::Theme => super::theme::handle_theme_command(&cmd.args, &self.tx).await,
                    SetupCommand::WebToken => super::web_token::handle_web_token_command(&cmd.args, &self.tx).await,
                    SetupCommand::Later => {
                        let _ = self
                            .tx
                            .send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                                    content: later_notice(&cmd.command) + &if can_be_set_aside { set_aside_hint() } else { String::new() },
                                    msg_type: SystemMessageType::Info as i32,
                                })),
                            }))
                            .await;
                    }
                }
                None
            }
            Some(conversation_request::RequestType::SessionAttach(attach)) => {
                self.mirror.set_all(attach.mirror);
                *self.attached.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(attach);
                None
            }
            None => None,
        }
    }
}

#[cfg(test)]
mod backup_tests {
    use super::*;
    use embra_common::proto::brain::{SessionAttach, SetupFieldType, SetupPrompt, SlashCommand, UserMessage};

    fn message(text: &str) -> ConversationRequest {
        ConversationRequest {
            request_type: Some(conversation_request::RequestType::UserMessage(UserMessage {
                content: text.to_string(),
                ..Default::default()
            })),
        }
    }

    fn command(command: &str, args: &str) -> ConversationRequest {
        ConversationRequest {
            request_type: Some(conversation_request::RequestType::SlashCommand(SlashCommand { command: command.to_string(), args: args.to_string() })),
        }
    }

    fn ran(code: Option<i32>, stderr: &str) -> Result<UpdaterRun, String> {
        Ok(UpdaterRun { code, stdout: String::new(), stderr: stderr.to_string() })
    }

    /// A console attaches when it starts, which at a first boot is while
    /// the setup runs: the stage passes the attach by, and the console's ask
    /// to be shown every turn is kept for the session that follows.
    #[tokio::test]
    async fn an_attach_a_stage_passes_by_keeps_its_ask_to_be_shown_every_turn() {
        let (tx, _rx) = mpsc::channel(16);
        let pending = Arc::new(Mutex::new(None));
        let mirror = super::super::mirror::Outlet::for_a_test();
        let door = SetupCommands::new(&tx, &pending, &Arc::new(crate::grpc_service::login::Flow::nowhere()), &mirror);
        let attach = |asks: bool| ConversationRequest {
            request_type: Some(conversation_request::RequestType::SessionAttach(SessionAttach { session_name: String::new(), mirror: asks })),
        };

        assert_eq!(door.take(attach(true)).await, None, "an attach is no stage's");
        assert!(mirror.wants_all());
        assert_eq!(door.take(attach(false)).await, None);
        assert!(!mirror.wants_all(), "the last attach says");
        // And the last attach is kept, for the stream's session to answer, once.
        assert_eq!(door.attach_passed_by().map(|attach| attach.mirror), Some(false));
        assert_eq!(door.attach_passed_by(), None);
    }

    /// `/backup create` schedules nothing when the updater says that the
    /// snapshot has no room, and says the updater's sentence; any other
    /// answer, and no answer, leaves the scheduling as it was.
    #[test]
    fn a_snapshot_without_room_is_not_scheduled_and_any_other_answer_schedules_as_before() {
        let refusal = "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Deleting a backup (/backup delete <name>) makes room, and so does a larger disk: DATA takes the rest of its disk at the next boot";
        assert_eq!(room_of(&ran(Some(0), "")), Room::Fits);
        assert_eq!(
            room_of(&ran(Some(2), &format!("plan\n{refusal}\n"))),
            Room::Short(refusal.strip_prefix("refused: ").unwrap().to_string()),
            "the updater's last line, without its own word for a refusal"
        );
        // An updater that does not know the question ends on its usage with
        // the same code: that is no answer about room.
        assert_eq!(room_of(&ran(Some(2), "unknown flag --check\nusage: embra-update <command> [flags]\n  model-remove <model>   remove a model's files from DATA\n")), Room::Unknown);
        assert_eq!(room_of(&ran(Some(1), "free space of /embra/data: No such file or directory")), Room::Unknown);
        assert_eq!(room_of(&ran(None, "")), Room::Unknown);
        assert_eq!(room_of(&Err("/usr/bin/embra-update could not be run: No such file or directory".into())), Room::Unknown);
    }

    /// The first console that attaches in a boot whose scheduled snapshot
    /// was not taken is told, and no console after it; a boot without the
    /// record tells nobody and uses nothing up.
    #[test]
    fn a_snapshot_that_was_not_taken_is_said_at_the_first_attach_and_at_no_other() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let said = AtomicBool::new(false);
        assert_eq!(said_once(&said, None), None, "nothing was scheduled, or the snapshot was taken");
        assert!(!said.load(Ordering::SeqCst), "a boot without the record uses nothing up");
        let record = || Some(embra_boot::FailedJob::new(embra_boot::Job::Snapshot, "manual", "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk"));
        assert_eq!(
            said_once(&said, record()).as_deref(),
            Some("The snapshot \"manual\" scheduled for this boot was not taken: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk.")
        );
        assert_eq!(said_once(&said, record()), None, "the second console to attach is not told again");
    }

    /// It is said in the first boot's setup as well, which holds an attach
    /// back until it is over: that is where a machine that was installed
    /// again is restored from.
    #[test]
    fn a_job_that_did_not_run_is_said_before_the_setups_first_question() {
        let code = include_str!("mod.rs");
        let said = code.find("if is_first_run && let Some(notice) = update::failed_job_for_the_first_attach() {").expect("the notice");
        let asked = code.find("config::run_config_wizard_grpc(").expect("the wizard");
        assert!(said < asked);
        assert_eq!(code.matches("failed_job_for_the_first_attach()").count(), 1);
    }

    /// The backups `/backup status` counts and `/backup restore` takes are
    /// the names in the updater's answer: a line that is no name is no
    /// backup, so a machine with none counts none.
    #[test]
    fn the_backups_counted_are_the_names_and_never_a_line_that_is_no_name() {
        assert_eq!(backup_names(""), Vec::<String>::new());
        assert_eq!(backup_names("no backups under /embra/data/backups\n"), Vec::<String>::new(), "the line an updater says for none is not one");
        assert_eq!(
            backup_names("2026-12-03_030222_manual\n\n  2026-12-02_224500_before-update \n"),
            ["2026-12-03_030222_manual", "2026-12-02_224500_before-update"]
        );
    }

    /// A snapshot that was scheduled for this boot and not taken is said
    /// with its label and the updater's reason, as one sentence.
    #[test]
    fn a_snapshot_that_was_not_taken_is_said_with_its_label_and_its_reason() {
        let refused = embra_boot::FailedJob::new(embra_boot::Job::Snapshot, "manual", "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk: DATA takes the rest of its disk at the next boot");
        assert_eq!(
            failed_job_words(&refused),
            "The snapshot \"manual\" scheduled for this boot was not taken: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk: DATA takes the rest of its disk at the next boot."
        );
        let failed = embra_boot::FailedJob::new(embra_boot::Job::Snapshot, "nightly", "archive /embra/data/wardsondb/x: Input/output error.");
        assert_eq!(failed_job_words(&failed), "The snapshot \"nightly\" scheduled for this boot was not taken: archive /embra/data/wardsondb/x: Input/output error.");
    }

    /// A restore that did not run says so, and that what is there stands,
    /// once and not twice.
    #[test]
    fn a_restore_that_did_not_run_is_said_with_its_backup_and_its_reason() {
        let words = |reason: &str| failed_job_words(&embra_boot::FailedJob::new(embra_boot::Job::Restore, "2026-11-05_101200_manual", reason));
        let start = "The restore of \"2026-11-05_101200_manual\" scheduled for this boot did not run, and nothing was changed: ";
        assert_eq!(
            words("restore: the archive of \"2026-11-05_101200_manual\" does not match its record (sha256 00 vs 11); nothing was changed"),
            format!("{start}the archive of \"2026-11-05_101200_manual\" does not match its record (sha256 00 vs 11).")
        );
        assert_eq!(words("/usr/bin/embra-update could not be started: No such file or directory"), format!("{start}/usr/bin/embra-update could not be started: No such file or directory."));
    }

    /// The system lines a stream was sent, in order.
    fn said(rx: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Ok(frame)) = rx.try_recv() {
            if let Some(conversation_response::ResponseType::System(m)) = frame.response_type {
                out.push(m.content);
            }
        }
        out
    }

    /// Before a session the operator's messages go to the stage, `/backup`,
    /// `/ca`, `/font`, `/license`, `/lock`, `/login`, `/native`, `/network`,
    /// `/reboot`, `/theme` and `/web-token` are answered, and any other
    /// command gets its one line: none is dropped without a word. A message
    /// that answers the console login's open question is the question's, and
    /// never the stage's.
    #[tokio::test]
    async fn before_a_session_backup_ca_native_network_reboot_theme_and_web_token_are_answered_and_any_other_command_is_told_to_wait() {
        let (tx, mut rx) = mpsc::channel(16);
        let pending = Arc::new(Mutex::new(None));
        let door = SetupCommands::new(&tx, &pending, &Arc::new(crate::grpc_service::login::Flow::nowhere()), &crate::grpc_service::mirror::Outlet::for_a_test());

        assert_eq!(door.take(message("Embra")).await.as_deref(), Some("Embra"), "an answer is the stage's");
        assert!(said(&mut rx).is_empty(), "and nothing is said about it");

        assert_eq!(door.take(command("/backup", "help")).await, None);
        assert_eq!(said(&mut rx), vec![BACKUP_USAGE.to_string()], "/backup is answered as in a session");
        assert_eq!(door.take(command("/backup", "upload")).await, None);
        assert_eq!(said(&mut rx), vec![upload_instructions()]);

        // On a development host PID 1 is not embrad: the answer is the
        // command's own refusal, which proves the command ran.
        assert_eq!(door.take(command("/reboot", "")).await, None);
        let reboot = said(&mut rx);
        assert_eq!(reboot.len(), 1);
        assert!(reboot[0].contains("PID 1 is not embrad") || reboot[0].contains("Reboot embraOS?"), "{reboot:?}");

        // `/ca` is the command itself: its usage, and a refusal that only
        // the command gives (an import reads its source before anything).
        assert_eq!(door.take(command("/ca", "help")).await, None);
        assert_eq!(said(&mut rx), vec![crate::ca::USAGE.to_string()], "/ca is answered as in a session");
        assert_eq!(door.take(command("/ca", "import https://user:pw@gateway.example/ca.pem")).await, None);
        let import = said(&mut rx);
        assert_eq!(import.len(), 1);
        assert!(import[0].starts_with("Credentials in the URL are refused") && import[0].ends_with("Nothing was written."), "{import:?}");

        // `/native` is the command itself: its usage; a refusal only the
        // command gives; and the forms that change the stored
        // configuration, which the setup is still writing, are told so.
        assert_eq!(door.take(command("/native", "help")).await, None);
        assert_eq!(said(&mut rx), vec![super::super::native::native_usage()], "/native is answered as in a session");
        assert_eq!(door.take(command("/native", "install qwen3.8-9b")).await, None);
        assert_eq!(said(&mut rx), vec!["'qwen3.8-9b' is not a native model; the catalogue: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16. /native help shows the forms.".to_string()]);
        for stored in ["use qwen3.8-27b", "off", "context 32768"] {
            assert_eq!(door.take(command("/native", stored)).await, None);
            assert_eq!(said(&mut rx), vec![super::super::native::NATIVE_NOT_BEFORE_A_SESSION.to_string()], "{stored}");
        }

        // `/network` is the command itself too: its usage, and a refusal
        // only the command gives (no such card on this host).
        assert_eq!(door.take(command("/network", "help")).await, None);
        assert_eq!(said(&mut rx), vec![crate::network::USAGE.to_string()], "/network is answered as in a session");
        assert_eq!(door.take(command("/network", "dhcp no-such-card")).await, None);
        let network = said(&mut rx);
        assert_eq!(network.len(), 1);
        assert!(network[0].starts_with("No card named no-such-card"), "{network:?}");

        // `/web-token` the same way: on a development host its refusal,
        // which only the command gives; on embraOS its explanation, or the
        // refusal of a boot without the web console.
        assert_eq!(door.take(command("/web-token", "")).await, None);
        let web_token = said(&mut rx);
        assert_eq!(web_token.len(), 1);
        assert!(
            web_token[0].contains("PID 1 is not embrad") || web_token[0].contains("/web-token rotate") || web_token[0].contains("no web console"),
            "{web_token:?}"
        );

        // `/theme` too: a word that is no theme gets the refusal only the
        // command gives, on any host, and nothing is written.
        assert_eq!(door.take(command("/theme", "no-such-theme")).await, None);
        let theme = said(&mut rx);
        assert_eq!(theme.len(), 1);
        assert!(theme[0].starts_with("No theme is called 'no-such-theme'. The themes: ember, "), "{theme:?}");

        // `/font` the same way.
        assert_eq!(door.take(command("/font", "no-such-font")).await, None);
        let font = said(&mut rx);
        assert_eq!(font.len(), 1);
        assert!(font[0].starts_with("No font is called 'no-such-font'. The fonts: system, "), "{font:?}");

        for other in ["/status", "/sessions", "/provider", "/frobnicate"] {
            assert_eq!(door.take(command(other, "now")).await, None);
            let line = said(&mut rx);
            assert_eq!(line, vec![later_notice(other)], "{other}");
            assert!(line[0].starts_with(&format!("Not run: {other}.")) && line[0].contains("/backup, /ca, /font, /license, /lock, /login, /native, /network, /reboot, /theme and /web-token are"), "{line:?}");
        }

        // Where Learning Mode waits for a line, `/provider` sets it aside
        // instead: nothing is answered here, and the command is there for
        // what follows, once. Any other is told of it.
        assert_eq!(door.take_or_be_set_aside(command("/model", "")).await, None);
        assert_eq!(said(&mut rx), vec![format!("{} /provider sets Learning Mode aside, and every command is answered then.", later_notice("/model"))]);
        assert!(!door.sets_aside());
        let setup = command("/provider", "--setup ollama");
        assert_eq!(door.take_or_be_set_aside(setup.clone()).await, None);
        assert_eq!((said(&mut rx), door.sets_aside()), (vec![], true));
        assert_eq!((door.set_aside(), door.set_aside()), (Some(setup), None));

        // `/login` and `/lock` are the commands themselves: here a machine
        // without STATE, so how the login stands and nothing to lock with.
        assert_eq!(door.take(command("/login", "")).await, None);
        let login = said(&mut rx);
        assert_eq!(login.len(), 1);
        assert!(login[0].starts_with("Console login: no console passphrase is set"), "{login:?}");
        assert_eq!(door.take(command("/lock", "")).await, None);
        let lock = said(&mut rx);
        assert!(lock.len() == 1 && lock[0].starts_with("Nothing to lock with"), "{lock:?}");
        // Where STATE is, `/login set` asks for the passphrase, and the
        // answers are the question's and never the stage's.
        let (scratch_login, _root) = crate::login::test_support::scratch("door");
        let door = SetupCommands::new(&tx, &pending, &Arc::new(crate::grpc_service::login::Flow::of(scratch_login.clone())), &crate::grpc_service::mirror::Outlet::for_a_test());
        assert_eq!(door.take(command("/login", "set")).await, None);
        for answer in ["open sesame now", "open sesame now"] {
            assert_eq!(door.take(message(answer)).await, None, "a passphrase is never the stage's");
        }
        assert!(matches!(scratch_login.standing(), embra_boot::console_login::Standing::Set { .. }));
        assert_eq!(door.take(message("Embra")).await.as_deref(), Some("Embra"), "the next message is the stage's again");
        let _ = said(&mut rx);

        // A frame the stages never read is still not theirs, and says nothing.
        let attach = ConversationRequest { request_type: Some(conversation_request::RequestType::SessionAttach(SessionAttach::default())) };
        assert_eq!(door.take(attach).await, None);
        assert_eq!(door.take(ConversationRequest { request_type: None }).await, None);
        assert!(said(&mut rx).is_empty());
    }

    /// A door on a console login of the test's own, and what the console is
    /// asked: each question by its second word, a secret one in brackets.
    struct Doorway {
        door: SetupCommands,
        pending: Arc<Mutex<Option<PendingBackupRestore>>>,
        login: crate::login::Login,
        _root: std::path::PathBuf,
        rx: mpsc::Receiver<Result<ConversationResponse, Status>>,
    }

    impl Doorway {
        fn new(name: &str) -> Doorway {
            let (tx, rx) = mpsc::channel(64);
            let pending = Arc::new(Mutex::new(None));
            let (login, root) = crate::login::test_support::scratch(name);
            let flow = Arc::new(crate::grpc_service::login::Flow::of(login.clone()));
            let door = SetupCommands::new(&tx, &pending, &flow, &crate::grpc_service::mirror::Outlet::for_a_test());
            Doorway { door, pending, login, _root: root, rx }
        }

        /// The frames the console was sent since it was last looked at.
        fn shown(&mut self) -> Vec<ConversationResponse> {
            std::iter::from_fn(|| self.rx.try_recv().ok()).map(Result::unwrap).collect()
        }

        fn asked(&mut self) -> Vec<String> {
            let mut questions = Vec::new();
            for frame in self.shown() {
                if let Some(conversation_response::ResponseType::Setup(p)) = frame.response_type {
                    let word = p.prompt.split_whitespace().nth(1).unwrap_or_default().to_string();
                    questions.push(if p.field_type == SetupFieldType::Secret as i32 { format!("[{word}]") } else { word });
                }
            }
            questions
        }
    }

    fn question(kind: SetupFieldType, prompt: &str) -> SetupPrompt {
        SetupPrompt { field_type: kind as i32, prompt: prompt.to_string(), options: vec![], default_value: String::new() }
    }

    /// A stage that is left with its question open, as Learning Mode is for
    /// `/provider` at the import's, takes the question off the console: its
    /// options stood there for a line that was no answer any more.
    #[tokio::test]
    async fn a_stage_that_is_left_takes_its_question_with_it() {
        let mut way = Doorway::new("left");
        way.door.stage_is_left().await;
        assert!(way.shown().is_empty(), "nothing was asked");
        way.door.question().ask(question(SetupFieldType::Selector, "A pre-built intelligence can be imported:")).await;
        way.door.stage_is_left().await;
        let ended = |frame: &ConversationResponse| matches!(frame.response_type, Some(conversation_response::ResponseType::SetupEnded(_)));
        let frames = way.shown();
        assert!(frames.len() == 2 && ended(&frames[1]), "{frames:?}");
        way.door.stage_is_left().await;
        assert!(way.shown().is_empty());
    }

    /// A question that a command asks during the setup takes the place of
    /// the setup's on the console, its mask with it. Once it is over, by its
    /// answers or by another command, the setup's is asked again, masked if
    /// it was: the setup still waits for it, and the key typed into it would
    /// stand in clear. A command that asks nothing leaves it as it stands.
    #[tokio::test]
    async fn the_setups_question_is_asked_again_once_a_commands_question_over_it_is_over() {
        let mut way = Doorway::new("over");
        way.door.question().ask(question(SetupFieldType::Secret, "Enter your API key:")).await;
        assert_eq!(way.asked(), ["[your]"]);

        assert_eq!(way.door.take(command("/status", "")).await, None);
        assert!(way.asked().is_empty(), "nothing took its place");
        // Another command ends the question that `/login set` asked.
        way.door.take(command("/login", "set")).await;
        assert_eq!(way.asked(), ["[console]"]);
        way.door.take(command("/status", "")).await;
        assert_eq!(way.asked(), ["[your]"], "the key is still asked for, under its mask");
        // Its answers do: only then is the setup's asked again.
        way.door.take(command("/login", "set")).await;
        way.door.take(message("open sesame now")).await;
        assert_eq!(way.asked(), ["[console]", "[same]"]);
        way.door.take(message("open sesame now")).await;
        assert_eq!(way.asked(), ["[your]"]);
        assert!(matches!(way.login.standing(), embra_boot::console_login::Standing::Set { .. }));
        // So does a restore's confirmation, typed under the mask it found.
        *way.pending.lock().await = Some(PendingBackupRestore { name: "2026-11-12_101200_manual".into() });
        assert_eq!(way.door.take(message("no")).await, None);
        assert_eq!(way.asked(), ["[your]"]);

        // The setup has its answer: nothing is asked again behind it.
        assert_eq!(way.door.take(message("a-made-up-key")).await.as_deref(), Some("a-made-up-key"));
        way.door.take(command("/login", "off")).await;
        assert_eq!(way.asked(), ["[current]"]);
        way.door.take(command("/status", "")).await;
        assert!(way.asked().is_empty());
    }

    /// The setup goes on by itself while a command's question is open (a
    /// download ends, a key was checked and refused). What it asks then
    /// waits, or its answer would be taken for a passphrase, and once the
    /// other is over the console is asked what the setup asks by then.
    #[tokio::test]
    async fn what_the_setup_asks_meanwhile_waits_for_the_commands_question() {
        let mut way = Doorway::new("meanwhile");
        way.door.question().ask(question(SetupFieldType::Text, "The model is being installed:")).await;
        way.door.take(command("/login", "set")).await;
        assert_eq!(way.asked(), ["model", "[console]"]);
        way.door.question().ask(question(SetupFieldType::Text, "What timezone are you in?")).await;
        assert!(way.asked().is_empty(), "held back");
        for _ in 0..2 {
            way.door.take(message("open sesame now")).await;
        }
        assert_eq!(way.asked(), ["[same]", "timezone"]);
        assert_eq!(way.door.take(message("UTC")).await.as_deref(), Some("UTC"));

        // A key that is being checked: nothing stands while a command asks.
        way.door.take(command("/login", "off")).await;
        way.door.question().ask(question(SetupFieldType::Secret, "Enter your API key:")).await;
        way.door.take(command("/status", "")).await;
        assert_eq!(way.asked(), ["[current]", "[your]"]);

        // The stage ends at another console: neither its question nor the
        // command's is left, and the next line typed is the next stage's.
        way.door.take(command("/login", "off")).await;
        way.door.stage_is_over().await;
        let _ = way.asked();
        *way.pending.lock().await = Some(PendingBackupRestore { name: "2026-11-12_101200_manual".into() });
        way.door.stage_is_over().await;
        assert!(way.pending.lock().await.is_none(), "nor a restore's confirmation");
        assert_eq!(way.door.take(message("hello")).await.as_deref(), Some("hello"), "no passphrase is waited for");
        way.door.take(command("/login", "off")).await;
        way.door.take(command("/status", "")).await;
        assert_eq!(way.asked(), ["[current]"], "and the last stage's question does not come back");
    }

    /// A restore asked for before a session waits for its confirmation
    /// there: the next message is its answer and never the stage's, and a
    /// command in its place cancels it, as in a session.
    #[tokio::test]
    async fn before_a_session_the_next_message_answers_a_pending_restore_and_a_command_cancels_it() {
        let (tx, mut rx) = mpsc::channel(16);
        let pending = Arc::new(Mutex::new(None));
        let door = SetupCommands::new(&tx, &pending, &Arc::new(crate::grpc_service::login::Flow::nowhere()), &crate::grpc_service::mirror::Outlet::for_a_test());

        *pending.lock().await = Some(PendingBackupRestore { name: "2026-11-12_101200_manual".into() });
        assert_eq!(door.take(message("Embra")).await, None, "the wizard never gets it as an answer");
        assert_eq!(said(&mut rx), vec!["Restore of \"2026-11-12_101200_manual\" not scheduled.".to_string()]);
        assert!(pending.lock().await.is_none());
        assert_eq!(door.take(message("Embra")).await.as_deref(), Some("Embra"), "the next message is the stage's again");

        *pending.lock().await = Some(PendingBackupRestore { name: "2026-11-12_101200_manual".into() });
        assert_eq!(door.take(command("/status", "")).await, None);
        assert_eq!(
            said(&mut rx),
            vec![
                "Restore of '2026-11-12_101200_manual' not scheduled (a command arrived instead of the confirmation).".to_string(),
                later_notice("/status"),
            ]
        );
        assert!(pending.lock().await.is_none());

        assert_eq!(setup_command("/backup"), SetupCommand::Backup);
        assert_eq!(setup_command(" /reboot "), SetupCommand::Reboot);
        assert_eq!(setup_command("/web-token"), SetupCommand::WebToken);
        assert_eq!(setup_command("/theme"), SetupCommand::Theme);
        assert_eq!(setup_command("/themes"), SetupCommand::Later);
        assert_eq!(setup_command("/font"), SetupCommand::Font);
        assert_eq!(setup_command("/fonts"), SetupCommand::Later);
        assert_eq!(setup_command("/web-tokens"), SetupCommand::Later);
        assert_eq!(setup_command("/ca"), SetupCommand::Ca);
        assert_eq!(setup_command("/license"), SetupCommand::License);
        assert_eq!(setup_command("/login"), SetupCommand::Login);
        assert_eq!(setup_command("/lock"), SetupCommand::Login);
        assert_eq!(setup_command("/logins"), SetupCommand::Later);
        assert_eq!(setup_command("/licenses"), SetupCommand::Later);
        assert_eq!(setup_command("/cas"), SetupCommand::Later);
        assert_eq!(setup_command("/backups"), SetupCommand::Later);
        assert_eq!(setup_command(""), SetupCommand::Later);
        assert!(later_notice("/provider").starts_with("Not run: /provider. "));
        // What has no command's form is not said back: a token can begin
        // with a slash, and an older page sends a command and its token on
        // two lines as one word.
        for (sent, shown) in [("/Made0Up1Token", "that command"), ("/github-token\nmade-up-value", "/github-token"), ("", "that command")] {
            assert!(later_notice(sent).starts_with(&format!("Not run: {shown}. ")), "{sent:?}: {}", later_notice(sent));
        }
    }

    /// The stages before a session read the stream in three places: the
    /// configuration wizard, and the two waits Learning Mode and the import
    /// dialogue share, for the operator's line (`wait_for_user_line`) and
    /// between two tries of a seal (`wait_for_the_next_try`). Each hands
    /// every frame to `SetupCommands`, so a stage added later that reads the
    /// stream its own way, and drops commands again, fails here. The first
    /// of the two waits alone can be set aside: a seal is finished first.
    #[test]
    fn every_stage_before_a_session_takes_its_frames_through_the_one_door() {
        let learning = include_str!("learning_loop.rs");
        let import = include_str!("../identity_graph/import_flow.rs");
        let stages = [
            ("grpc_service/mod.rs (the configuration wizard)", include_str!("mod.rs")),
            ("identity_graph/import_flow.rs (the waits of Learning Mode and of the import dialogue)", import),
        ];
        for (stage, source) in stages {
            assert!(source.contains(".take(req).await"), "{stage} no longer takes its frames through SetupCommands");
            assert!(!source.contains("Ignore non-UserMessage"), "{stage} drops a frame without a word");
        }
        // Learning Mode waits through that one function: for its
        // conversation, and after a phase it could not complete.
        let waits = learning.split("#[cfg(test)]").next().unwrap_or(learning).matches("wait_for_user_line(incoming").count();
        assert_eq!(waits, 2, "Learning Mode waits for the operator through the import dialogue's wait");
        assert_eq!(import.matches("incoming.next()").count(), 2, "two reads of the stream in the import flow, one in each wait");
        for door in ["commands.take(req).await", "commands.take_or_be_set_aside(req).await"] {
            assert_eq!(import.matches(door).count(), 1, "and each hands what it read to the one door: {door}");
        }
        // In the service the stream is read by the wizard and by the session's loop, and nowhere else.
        let readers: Vec<&str> = [
            ("mod.rs", include_str!("mod.rs")),
            ("learning_loop.rs", learning),
            ("turn.rs", include_str!("turn.rs")),
            ("attach.rs", include_str!("attach.rs")),
            ("slash.rs", include_str!("slash.rs")),
            ("provider_setup.rs", include_str!("provider_setup.rs")),
        ]
        .iter()
        .filter(|(_, source)| source.contains("incoming.next()"))
        .map(|(name, _)| *name)
        .collect();
        assert_eq!(readers, ["mod.rs"], "a new reader of the client's stream: it takes its frames through SetupCommands before a session");
    }

    #[test]
    fn a_restore_is_scheduled_only_by_its_exact_confirmation() {
        let pending = PendingBackupRestore { name: "2026-11-05_101200_manual".into() };
        assert!(confirms_restore(&pending, "restore 2026-11-05_101200_manual"));
        assert!(confirms_restore(&pending, "  restore 2026-11-05_101200_manual \n"));
        assert!(!confirms_restore(&pending, "restore"));
        assert!(!confirms_restore(&pending, "yes"));
        assert!(!confirms_restore(&pending, "restore 2026-11-05_101200_other"));
        assert!(!confirms_restore(&pending, "Restore 2026-11-05_101200_manual"));
    }

    #[test]
    fn a_list_line_yields_its_name_and_whether_it_is_complete() {
        assert_eq!(listed_entry("2026-11-05_101200_manual  ok  298 MB  manual  0.24.0-phase2  manual"), Some(("2026-11-05_101200_manual", true)));
        assert_eq!(listed_entry("2026-10-30_080000_weekly.partial  incomplete  0 MB"), Some(("2026-10-30_080000_weekly.partial", false)));
        assert_eq!(listed_entry("no backups under /embra/data/backups"), None);
        assert_eq!(listed_entry(""), None);
        assert!(valid_word("nightly", 32));
        assert!(!valid_word("../x", 80));
        assert!(!valid_word("", 80));
    }

    /// The upload is the web console's; the command says how, names the
    /// route the console serves and nothing that only the console knows.
    #[test]
    fn the_upload_command_says_how_and_prints_no_address_or_token_of_its_own() {
        let said = upload_instructions();
        for expected in ["the action upload", "/api/backups/<name>", "/backup restore <name>", "is refused", "token=<the console's token>", "https://<this machine>:3345", "/api/login", "-b cookies"] {
            assert!(said.contains(expected), "missing {expected:?}: {said}");
        }
        assert!(BACKUP_USAGE.contains("| upload |") && BACKUP_USAGE.contains("/backup upload says how"));
        // The route the console serves, as embra-web names it.
        let web = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web/src/server.rs")).expect("embra-web's routes");
        assert!(web.contains("\"/api/backups/{name}\"") && web.contains("put(crate::backups::api_backup_put)"), "embra-web takes a PUT on the backups route");
        assert!(web.contains("\"/api/login\"") && web.contains(".post(crate::login::api_login_post)"), "embra-web takes the passphrase at the route the hint names");
    }
}

// ── Updates: /update ────────────────────────────────────────────────────

use std::sync::atomic::{AtomicBool, Ordering};

/// One `apply` at a time, process-wide (the `REBUILD_BATCH` pattern of the
/// Guardian). `/reboot` refuses while it is set.
static UPDATE_RUNNING: AtomicBool = AtomicBool::new(false);

pub(crate) fn update_running() -> bool {
    UPDATE_RUNNING.load(Ordering::SeqCst)
}

struct ApplyGuard;

impl Drop for ApplyGuard {
    fn drop(&mut self) {
        UPDATE_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// The operator's update source override on STATE (`/update source`).
pub(super) const UPDATE_SOURCE_FILE: &str = embra_boot::update_source::PATH;

/// Stores the operator's source at `path`: root's alone from the file's first
/// byte, since the URL may carry the mirror's password.
pub(super) fn store_source(path: &str, url: &str) -> std::io::Result<()> {
    crate::config::write_credential_state(path, &format!("{url}\n"))
}

/// What `/update source <value>` does; pure.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SourceAction {
    Show,
    Reset,
    Set(String),
    Refused(String),
}

/// The operator's source as it is said back: without its user and its
/// password, and that it has them.
fn source_words(url: &str) -> String {
    let shown = embra_boot::update_source::without_credentials(url);
    if shown == url { shown } else { format!("{shown}, with a user or a password") }
}

/// What `/update source` says of the file that holds the operator's: the
/// default is what the updater asks where there is none, and a file that
/// does not read is no missing one (`source::resolve` in embra-update).
fn source_shown(stored: std::io::Result<String>) -> (String, SystemMessageType) {
    match stored {
        Ok(t) if !t.trim().is_empty() => (format!("Update source: {} (the operator's own; /update source reset returns to the default).", source_words(t.trim())), SystemMessageType::Info),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => (
            format!("The update source that is set on this machine could not be read ({e}), and /update asks nothing else in its place. /update source <url> stores it again; /update source reset returns to the default."),
            SystemMessageType::Error,
        ),
        _ => (
            "Update source: the default, the GitHub releases of the public mirror (https://github.com/Ward-Software-Defined-Systems/embraOS/releases/latest/download). /update source <url> sets your own.".to_string(),
            SystemMessageType::Info,
        ),
    }
}

pub(super) fn source_action(arg: &str) -> SourceAction {
    let v = arg.trim().trim_end_matches('/');
    if v.is_empty() {
        return SourceAction::Show;
    }
    if v == "reset" {
        return SourceAction::Reset;
    }
    // The updater's rule (`embra_update::source::allowed`), asked of the URL
    // as the HTTP client of both reads it.
    let judged = embra_boot::update_source::written_plainly(v)
        .and_then(|()| reqwest::Url::parse(v).map_err(|e| embra_boot::update_source::no_url(&e.to_string())))
        .and_then(|url| embra_boot::update_source::allowed(url.scheme(), url.host_str().unwrap_or_default(), !url.username().is_empty() || url.password().is_some()));
    match judged {
        Ok(()) => SourceAction::Set(v.to_string()),
        Err(why) => SourceAction::Refused(format!("Not stored: {why}. (/update source reset returns to the default.)")),
    }
}

const UPDATE_USAGE: &str = "Usage: /update [--tag <v…>] | apply [--tag <v…>] [--allow-downgrade] | status | rollback | source [<url>|reset] | auto [on|off]\n  /update checks the release published at the source against this one (the manifest's signature is verified first); apply writes the release into the inactive slot, verifies it and stages it for the next boot — /reboot now boots it, and GRUB falls back to this slot if it does not come up; --tag names one release of a GitHub releases source in place of the latest; --allow-downgrade applies a release older than this one, or another build of this version, which apply refuses without it; status shows both slots; rollback makes the other slot the default again; source shows, sets or resets the operator's own source (the default is the GitHub releases of the public mirror); auto shows, or turns on or off, the check the brain runs by itself a few minutes after boot and once a day (on unless turned off).";

/// What `/update auto <value>` does; pure.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AutoAction {
    Show,
    On,
    Off,
    Refused(String),
}

pub(super) fn auto_action(arg: &str) -> AutoAction {
    match arg.trim() {
        "" => AutoAction::Show,
        "on" => AutoAction::On,
        "off" => AutoAction::Off,
        other => AutoAction::Refused(format!("/update auto takes on or off, not {other:?}.")),
    }
}

/// What the automatic check is, in the operator's words, for the state it is in.
pub(super) fn auto_shown(on: bool) -> String {
    if on {
        "The automatic update check is on: a few minutes after boot and once a day the brain asks the update source whether a newer release is published (the release manifest and its signature, the request /update makes). It tells you once when one is, and the intelligence's status shows the answer. Nothing is downloaded or staged; /update apply does that. /update auto off turns it off.".to_string()
    } else {
        "The automatic update check is off: nothing asks the update source unless you run /update or the intelligence its update_check tool. /update auto on turns it on.".to_string()
    }
}

/// What `/update` and `/update apply` hand on to the updater beyond the
/// command itself.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct UpdateOptions {
    /// One release of a GitHub releases source, by its tag, in place of the
    /// latest.
    pub(super) tag: Option<String>,
    /// Apply what the updater refuses otherwise: a release older than the
    /// running one, or another build of the running version.
    pub(super) allow_downgrade: bool,
}

/// A release tag as `--tag` takes it: `v`, then letters, digits, `.`, `_`
/// and `-`, 64 characters at most. The updater checks a tag itself
/// (`source::resolve`); this keeps anything else off its command line.
fn valid_release_tag(tag: &str) -> bool {
    tag.len() <= 64
        && !tag.contains("..")
        && tag
            .strip_prefix('v')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
}

/// The options after `/update` (a check) or `/update apply`; pure. Only
/// the two the updater takes are accepted, each in its own form, and
/// `--allow-downgrade` belongs to an apply alone.
pub(super) fn update_options(rest: &str, apply: bool) -> Result<UpdateOptions, String> {
    let mut opts = UpdateOptions::default();
    let mut words = rest.split_whitespace();
    while let Some(word) = words.next() {
        match word {
            "--tag" => {
                let tag = words.next().ok_or("--tag needs a release tag, as in --tag v0.24.0-phase2")?;
                if !valid_release_tag(tag) {
                    return Err(format!("not a release tag: {tag} (v, then letters, digits, . _ -)"));
                }
                if opts.tag.replace(tag.to_string()).is_some() {
                    return Err("--tag is given twice".to_string());
                }
            }
            "--allow-downgrade" if apply => opts.allow_downgrade = true,
            "--allow-downgrade" => return Err("--allow-downgrade belongs to /update apply; a check needs none".to_string()),
            other => return Err(format!("/update does not take {other:?} here\n{UPDATE_USAGE}")),
        }
    }
    Ok(opts)
}

/// The updater's arguments for a check or an apply with these options.
pub(super) fn updater_args(apply: bool, opts: &UpdateOptions) -> Vec<String> {
    let mut args: Vec<String> = if apply { vec!["apply".into(), "--yes".into()] } else { vec!["check".into()] };
    if let Some(tag) = &opts.tag {
        args.push("--tag".into());
        args.push(tag.clone());
    }
    if opts.allow_downgrade {
        args.push("--allow-downgrade".into());
    }
    args
}

/// The suffix that makes a source a GitHub releases one, the base the
/// updater rewrites for a tag (`source::resolve` in embra-update).
const GITHUB_LATEST_SUFFIX: &str = "/releases/latest/download";

/// Whether `--tag` selects anything at the source in use. The updater
/// rewrites a GitHub `releases/latest/download` base to the tag's own
/// release and reads every other base as it is, so on the operator's own
/// mirror a tag would be dropped without a word and the mirror's release
/// checked or applied in its place. `source_file` is the text of
/// `UPDATE_SOURCE_FILE`, `None` when there is none (the default source,
/// which is GitHub's).
pub(super) fn tag_selects_a_release(source_file: Option<&str>) -> bool {
    match source_file.map(|t| t.trim().trim_end_matches('/')).filter(|t| !t.is_empty()) {
        Some(base) => base.ends_with(GITHUB_LATEST_SUFFIX),
        None => true,
    }
}

/// `update_options`, and the tag refused where it would select nothing.
fn options_for_this_source(rest: &str, apply: bool) -> Result<UpdateOptions, String> {
    let opts = update_options(rest, apply)?;
    if opts.tag.is_some() && !tag_selects_a_release(std::fs::read_to_string(UPDATE_SOURCE_FILE).ok().as_deref()) {
        return Err("--tag names one release of a GitHub releases source, and the source set here is your own, which serves the one release it holds (/update source shows it; /update source reset returns to the default).".to_string());
    }
    Ok(opts)
}

/// An update or a rollback boots another release at the machine's next
/// start, and an epoch's machines all run one build
/// (`embra_swarm::builds`): a member that starts on another build takes no
/// part in its epoch. Neither is staged while this instance forms an epoch,
/// has an invitation before it, or is in an epoch whose work goes on; one
/// that is over, or none, holds nothing. `form` is the command's word.
pub(super) fn held_by_the_swarm(standing: Option<&crate::swarm::Standing>, form: &str) -> Option<String> {
    use crate::swarm::Standing;
    let (what, first) = match standing? {
        Standing::Running(place) | Standing::Paused(place, _) => {
            // The epoch is not over, paused or not. Its leader does not
            // leave it (`/swarm leave` is not run there): its way out is
            // the epoch's end.
            let how = if matches!(standing, Some(Standing::Paused(..))) { "which is paused and not over" } else { "whose work goes on" };
            match place.role {
                crate::swarm::Role::Leader => (
                    format!("leads epoch {}, {how}", place.epoch),
                    "/swarm void confirm ends the epoch for every member first (its leader does not leave it), or the update waits for its end",
                ),
                crate::swarm::Role::Member => (format!("is a member of epoch {}, {how}", place.epoch), "/swarm leave leaves the epoch first, or the update waits for its end"),
            }
        }
        Standing::Forming => ("forms an epoch".to_string(), "/swarm void ends what is being formed first"),
        Standing::Invited => ("has an invitation to an epoch before it".to_string(), "/swarm decline declines it first"),
        Standing::Off(_) | Standing::Idle | Standing::Ended(_) => return None,
    };
    Some(format!(
        "Not run: /update {form}. This instance {what}, and an epoch's machines all run one build: at its next start on another release this machine would take no part in it. {first}."
    ))
}

pub(super) async fn handle_update_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) {
    let send = |content: String, kind: SystemMessageType| {
        let tx = tx.clone();
        async move {
            let _ = tx
                .send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                        content,
                        msg_type: kind as i32,
                    })),
                }))
                .await;
        }
    };
    let (sub, rest) = match args.trim().split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (args.trim(), ""),
    };
    // `/update --tag v…`: a check's options with no word before them.
    let (sub, rest) = if sub.starts_with("--") { ("check", args.trim()) } else { (sub, rest) };
    if matches!(sub, "apply" | "rollback")
        && let Some(why) = held_by_the_swarm(crate::swarm::hub::hub().map(|hub| hub.standing()).as_ref(), sub)
    {
        send(why, SystemMessageType::Error).await;
        return;
    }
    match sub {
        "" | "check" => {
            let opts = match options_for_this_source(rest, false) {
                Ok(o) => o,
                Err(why) => {
                    send(why, SystemMessageType::Error).await;
                    return;
                }
            };
            let argv = updater_args(false, &opts);
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            match run_updater(&argv).await {
                Ok(run) => {
                    // The brain's own answer (`system_status`) follows what the
                    // operator is shown: its next check runs now. Not while
                    // the automatic check is off, where nothing asks unasked.
                    if crate::update_check::automatic() {
                        crate::update_check::check_soon();
                    }
                    let mut text = run.stdout.trim().to_string();
                    match run.code {
                        Some(0) => {
                            let apply = match &opts.tag {
                                Some(tag) => format!("/update apply --tag {tag}"),
                                None => "/update apply".to_string(),
                            };
                            text.push_str(&format!("\nRun {apply} to stage it into the inactive slot."));
                            send(text, SystemMessageType::Info).await;
                        }
                        Some(3) => send(text, SystemMessageType::Info).await,
                        _ => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&run.reason());
                            send(text, SystemMessageType::Error).await;
                        }
                    }
                }
                Err(e) => send(format!("The update check could not run: {e}"), SystemMessageType::Error).await,
            }
        }
        "apply" => {
            let opts = match options_for_this_source(rest, true) {
                Ok(o) => o,
                Err(why) => {
                    send(why, SystemMessageType::Error).await;
                    return;
                }
            };
            if UPDATE_RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                send("An update is being staged already — /update status shows it.".to_string(), SystemMessageType::Info).await;
                return;
            }
            send("Staging the update: the manifest is checked, then the image is written into the inactive slot and verified; the lines below follow the updater. The session stays usable meanwhile.".to_string(), SystemMessageType::Info).await;
            let tx = tx.clone();
            tokio::spawn(async move {
                let _guard = ApplyGuard;
                let forward = |content: String, kind: SystemMessageType| {
                    let tx = tx.clone();
                    async move {
                        let _ = tx
                            .send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                                    content,
                                    msg_type: kind as i32,
                                })),
                            }))
                            .await;
                    }
                };
                let mut cmd = crate::tools::subprocess(UPDATER);
                cmd.args(updater_args(true, &opts))
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        forward(format!("The updater could not be started: {e}"), SystemMessageType::Error).await;
                        return;
                    }
                };
                let stdout = child.stdout.take();
                let stderr = child.stderr.take();
                let reader = async {
                    if let Some(out) = stdout {
                        use tokio::io::AsyncBufReadExt as _;
                        let mut lines = tokio::io::BufReader::new(out).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if !line.trim().is_empty() {
                                forward(line, SystemMessageType::Info).await;
                            }
                        }
                    }
                };
                let errs = async {
                    let mut text = String::new();
                    if let Some(mut err) = stderr {
                        use tokio::io::AsyncReadExt as _;
                        let _ = err.read_to_string(&mut text).await;
                    }
                    text
                };
                let ((), stderr_text) = tokio::join!(reader, errs);
                match child.wait().await {
                    Ok(status) => {
                        if let Some((said, kind)) = apply_ended(status.code(), &stderr_text) {
                            forward(said, kind).await;
                        }
                    }
                    Err(e) => forward(format!("The updater could not be waited for: {e}"), SystemMessageType::Error).await,
                }
            });
        }
        "status" => match run_updater(&["status"]).await {
            Ok(run) if run.code == Some(0) => send(run.stdout.trim().to_string(), SystemMessageType::Info).await,
            Ok(run) => send(run.reason(), SystemMessageType::Error).await,
            Err(e) => send(format!("The status could not be read: {e}"), SystemMessageType::Error).await,
        },
        "rollback" if update_running() => {
            send("Not run: /update rollback. An apply is running, and it writes over the slot a rollback would return to. /update status shows both slots once it has ended.".to_string(), SystemMessageType::Error).await
        }
        "rollback" => match run_updater(&["rollback"]).await {
            Ok(run) if run.code == Some(0) => send(format!("{}\n/reboot now when ready.", run.stdout.trim()), SystemMessageType::Info).await,
            Ok(run) => send(run.reason(), SystemMessageType::Error).await,
            Err(e) => send(format!("The rollback could not run: {e}"), SystemMessageType::Error).await,
        },
        "source" => match source_action(rest) {
            SourceAction::Show => {
                let (text, kind) = source_shown(std::fs::read_to_string(UPDATE_SOURCE_FILE));
                send(text, kind).await;
            }
            SourceAction::Reset => match tokio::fs::remove_file(UPDATE_SOURCE_FILE).await {
                Ok(()) => send("Update source reset to the default.".to_string(), SystemMessageType::Info).await,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => send("The default source was in use already.".to_string(), SystemMessageType::Info).await,
                Err(e) => send(format!("The source could not be reset: {e}"), SystemMessageType::Error).await,
            },
            SourceAction::Set(url) => {
                match store_source(UPDATE_SOURCE_FILE, &url) {
                    Ok(()) => send(format!("Update source set: {}. /update checks it.", source_words(&url)), SystemMessageType::Info).await,
                    Err(e) => send(format!("The source could not be stored: {e}"), SystemMessageType::Error).await,
                }
            }
            SourceAction::Refused(why) => send(why, SystemMessageType::Error).await,
        },
        "auto" => match auto_action(rest) {
            AutoAction::Show => send(auto_shown(crate::update_check::automatic()), SystemMessageType::Info).await,
            AutoAction::On => match crate::update_check::set_automatic(true).await {
                Ok(()) => {
                    crate::update_check::check_soon();
                    send("The automatic update check is on; a check runs now, and /status shows its answer.".to_string(), SystemMessageType::Info).await
                }
                Err(e) => send(format!("The automatic update check could not be turned on: {e}"), SystemMessageType::Error).await,
            },
            AutoAction::Off => match crate::update_check::set_automatic(false).await {
                Ok(()) => send("The automatic update check is off. /update still checks when you ask, and so does the intelligence's update_check tool.".to_string(), SystemMessageType::Info).await,
                Err(e) => send(format!("The automatic update check could not be turned off: {e}"), SystemMessageType::Error).await,
            },
            AutoAction::Refused(why) => send(why, SystemMessageType::Error).await,
        },
        _ => send(UPDATE_USAGE.to_string(), SystemMessageType::Error).await,
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    /// An update or a rollback boots another release at the next start,
    /// and an epoch's machines all run one build: neither is staged while
    /// this instance forms an epoch, has an invitation before it, or is in
    /// an epoch whose work goes on, and the sentence names the way out. An
    /// epoch that is over holds nothing, and neither does no swarm.
    #[test]
    fn an_update_waits_while_this_instance_forms_is_invited_to_or_is_in_an_epoch_that_goes_on() {
        use crate::swarm::{Off, Pause, Place, Role, Standing};
        let place = || Place { epoch: "3f9a1c2e77b0".to_string(), role: Role::Member };
        for (standing, first) in [
            (Standing::Running(place()), "/swarm leave leaves the epoch first, or the update waits for its end."),
            (Standing::Paused(place(), Pause::Epoch), "/swarm leave leaves the epoch first, or the update waits for its end."),
            (Standing::Paused(place(), Pause::Here), "/swarm leave leaves the epoch first, or the update waits for its end."),
            (Standing::Forming, "/swarm void ends what is being formed first."),
            (Standing::Invited, "/swarm decline declines it first."),
        ] {
            for form in ["apply", "rollback"] {
                let said = held_by_the_swarm(Some(&standing), form).unwrap_or_else(|| panic!("{standing:?}: held"));
                assert!(said.starts_with(&format!("Not run: /update {form}. This instance ")) && said.contains("an epoch's machines all run one build") && said.ends_with(first), "{said}");
            }
        }
        assert!(held_by_the_swarm(Some(&Standing::Running(place())), "apply").unwrap().contains("is a member of epoch 3f9a1c2e77b0, whose work goes on"));
        assert!(held_by_the_swarm(Some(&Standing::Paused(place(), Pause::Here)), "apply").unwrap().contains("is a member of epoch 3f9a1c2e77b0, which is paused and not over"));
        // Its leader does not leave an epoch: the sentence names the way out that a leader has.
        let leads = || Place { epoch: "3f9a1c2e77b0".to_string(), role: Role::Leader };
        for (standing, how) in [(Standing::Running(leads()), "whose work goes on"), (Standing::Paused(leads(), Pause::Epoch), "which is paused and not over")] {
            let said = held_by_the_swarm(Some(&standing), "rollback").unwrap();
            assert!(
                said.contains(&format!("This instance leads epoch 3f9a1c2e77b0, {how}"))
                    && said.ends_with("/swarm void confirm ends the epoch for every member first (its leader does not leave it), or the update waits for its end.")
                    && !said.contains("/swarm leave"),
                "{said}"
            );
        }
        for standing in [Standing::Idle, Standing::Ended(place()), Standing::Off(Off::Switched), Standing::Off(Off::Away("the swarm service does not answer".into()))] {
            assert_eq!(held_by_the_swarm(Some(&standing), "apply"), None, "{standing:?}");
        }
        assert_eq!(held_by_the_swarm(None, "apply"), None, "no swarm on this brain");
    }

    #[test]
    fn a_source_is_shown_set_or_reset_and_only_https_or_a_private_http_is_stored() {
        assert_eq!(source_action(""), SourceAction::Show);
        assert_eq!(source_action("reset"), SourceAction::Reset);
        assert_eq!(source_action("https://mirror.example/embraos/"), SourceAction::Set("https://mirror.example/embraos".into()));
        assert_eq!(source_action("http://10.0.0.5:8080/u"), SourceAction::Set("http://10.0.0.5:8080/u".into()));
        assert!(matches!(source_action("http://example.com/u"), SourceAction::Refused(m) if m.contains("private")));
        assert!(matches!(source_action("ftp://x"), SourceAction::Refused(_)));
        assert!(matches!(source_action("https://"), SourceAction::Refused(_)));
        // The address is the host, and not a user's name before an at sign.
        for elsewhere in ["http://10.0.2.100:x@mirror.example/u", "http://localhost@mirror.example/u", "http://deploy:s3cret@127.0.0.1/u"] {
            assert!(matches!(source_action(elsewhere), SourceAction::Refused(m) if m.contains("no user and no password")), "{elsewhere}");
        }
        assert_eq!(source_action("https://deploy:s3cret@mirror.example/u"), SourceAction::Set("https://deploy:s3cret@mirror.example/u".into()));
        assert!(matches!(source_action("https://deploy:open/sesame@mirror.example/u"), SourceAction::Refused(m) if m.contains("%2F") && !m.contains("sesame")));
        // Nor a text the HTTP client would make a URL of.
        for odd in ["https://deploy:open sesame@mirror.example/u", "https:/deploy:sesame@mirror.example/u"] {
            assert!(matches!(source_action(odd), SourceAction::Refused(m) if m.contains("%20") && !m.contains("sesame")), "{odd}");
        }
        assert_eq!(source_words("https://mirror.example/u"), "https://mirror.example/u");
        assert_eq!(source_words("https://deploy:s3cret@mirror.example/u"), "https://mirror.example/u, with a user or a password");
        // Said as it stands: the operator's, none, or one that did not read, which is not the default.
        let missing = || Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(source_shown(Ok("https://mirror.example/u\n".into())).0.starts_with("Update source: https://mirror.example/u (the operator's own;"));
        assert!(source_shown(Ok(" \n".into())).0.starts_with("Update source: the default,") && source_shown(missing()).0.starts_with("Update source: the default,"));
        let (said, kind) = source_shown(Err(std::io::Error::other("Input/output error")));
        assert!(said.contains("could not be read (Input/output error)") && said.contains("asks nothing else in its place") && kind == SystemMessageType::Error, "{said}");
    }

    /// The source may carry the mirror's password: its file is its owner's
    /// alone, a new one and one that replaces a file that stood open.
    #[test]
    fn a_source_is_stored_for_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("embra-brain-update-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["new", "open"] {
            let path = dir.join(name);
            if name == "open" {
                std::fs::write(&path, "https://before.example/x\n").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            store_source(path.to_str().unwrap(), "https://deploy:s3cret@mirror.example/u").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "https://deploy:s3cret@mirror.example/u\n", "{name}");
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An apply of the build that runs says "this build is running; nothing
    /// to do", and nothing after it: "no reason given" stood behind it.
    #[test]
    fn an_apply_that_had_nothing_to_do_is_told_in_the_updaters_line_alone() {
        assert_eq!(apply_ended(Some(3), ""), None);
        assert_eq!(apply_ended(Some(0), "").unwrap().1, SystemMessageType::Info);
        assert_eq!(apply_ended(Some(2), "fetching\nrefused: no source\n"), Some(("The update was not staged: refused: no source".to_string(), SystemMessageType::Error)));
        assert_eq!(apply_ended(None, "").unwrap().0, "The update was not staged: no reason given");
    }

    /// `--tag` and `--allow-downgrade` were on the updater's command line
    /// and no command passed them. Nothing but the two reaches it, each in
    /// its own form.
    #[test]
    fn a_check_takes_a_tag_and_an_apply_a_tag_and_the_downgrade_switch() {
        assert_eq!(update_options("", false), Ok(UpdateOptions::default()));
        assert_eq!(updater_args(false, &UpdateOptions::default()), ["check"]);
        assert_eq!(updater_args(true, &UpdateOptions::default()), ["apply", "--yes"]);

        let tagged = update_options("--tag v0.24.0-phase2", false).unwrap();
        assert_eq!(tagged.tag.as_deref(), Some("v0.24.0-phase2"));
        assert_eq!(updater_args(false, &tagged), ["check", "--tag", "v0.24.0-phase2"]);

        let both = update_options("--allow-downgrade  --tag v0.23.0-phase1", true).unwrap();
        assert_eq!(both, UpdateOptions { tag: Some("v0.23.0-phase1".into()), allow_downgrade: true });
        assert_eq!(updater_args(true, &both), ["apply", "--yes", "--tag", "v0.23.0-phase1", "--allow-downgrade"]);
        assert_eq!(updater_args(true, &update_options("--allow-downgrade", true).unwrap()), ["apply", "--yes", "--allow-downgrade"]);

        // A check stages nothing, so the switch is refused there by name.
        assert!(update_options("--allow-downgrade", false).unwrap_err().contains("belongs to /update apply"));
        // A tag is one word of the tag grammar, given once.
        assert!(update_options("--tag", false).unwrap_err().contains("needs a release tag"));
        assert!(update_options("--tag v1 --tag v2", true).unwrap_err().contains("twice"));
        for bad in ["0.24.0", "v", "v../x", "v1/2", "v1;reboot", "--source", "v1..2"] {
            assert!(update_options(&format!("--tag {bad}"), true).is_err(), "{bad}");
        }
        assert!(!valid_release_tag(&format!("v{}", "1".repeat(64))), "64 characters at most");
        // No other flag of the updater is reachable: not its source, not its
        // console, not a second command.
        for other in ["--source https://x.example", "--console", "--yes", "now", "rollback", "--tag=v1"] {
            assert!(update_options(other, true).unwrap_err().contains("does not take"), "{other}");
        }
    }

    /// A tag selects a release at a GitHub releases source and nowhere
    /// else: the updater reads any other base as it is, so the command
    /// refuses a tag there instead of checking another release than the
    /// one named.
    #[test]
    fn a_tag_selects_a_release_at_a_github_source_alone() {
        assert!(tag_selects_a_release(None), "the default source");
        assert!(tag_selects_a_release(Some("\n")), "an empty file is the default");
        assert!(tag_selects_a_release(Some("https://github.com/someone/embraOS/releases/latest/download\n")));
        assert!(tag_selects_a_release(Some("https://github.com/someone/embraOS/releases/latest/download/")));
        assert!(!tag_selects_a_release(Some("https://gitlab.ops.example/api/v4/projects/2/packages/generic/embraos/latest\n")));
        assert!(!tag_selects_a_release(Some("http://10.0.0.5:8080/updates")));
        // The suffix is the updater's own: `source::resolve` strips it for a tag.
        let updater = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-update/src/source.rs")).expect("the updater's source rule");
        assert!(updater.contains(&format!("strip_suffix(\"{GITHUB_LATEST_SUFFIX}\")")), "the updater rewrites another base for a tag now");
    }

    #[test]
    fn the_automatic_check_is_shown_turned_on_or_off_and_any_other_word_is_refused() {
        assert_eq!(auto_action(""), AutoAction::Show);
        assert_eq!(auto_action(" on "), AutoAction::On);
        assert_eq!(auto_action("off"), AutoAction::Off);
        assert!(matches!(auto_action("daily"), AutoAction::Refused(m) if m.contains("on or off") && m.contains("daily")));
        assert!(matches!(auto_action("on now"), AutoAction::Refused(_)));
        // Each state says what it is and how to leave it; neither says a release is applied by itself.
        let (on, off) = (auto_shown(true), auto_shown(false));
        assert!(on.starts_with("The automatic update check is on") && on.contains("/update auto off") && on.contains("Nothing is downloaded or staged"), "{on}");
        assert!(off.starts_with("The automatic update check is off") && off.contains("/update auto on") && off.contains("update_check"), "{off}");
        assert!(UPDATE_USAGE.contains("| auto [on|off]") && UPDATE_USAGE.contains("on unless turned off"));
    }

    /// The updater gives a silent server up by itself and says so. The brain
    /// waits longer than that for a check, which asks for two files, or its
    /// own sentence, that the updater did not answer, would stand in the
    /// reason's place.
    #[test]
    fn a_check_is_given_longer_than_the_updater_gives_a_silent_server() {
        let source = include_str!("../../../embra-update/src/fetch.rs");
        let silence: u64 = source
            .split("const SILENCE: Duration = Duration::from_secs(")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .and_then(|secs| secs.parse().ok())
            .expect("the updater's own limit is in its client");
        assert!(UPDATER_TIMEOUT.as_secs() >= 2 * silence + 20, "{} s against {silence} s for each of two files", UPDATER_TIMEOUT.as_secs());
    }

    /// One update at a time, and no rollback beside it: the slot a rollback
    /// returns to is the one the update writes over.
    #[tokio::test]
    async fn a_second_apply_and_a_rollback_are_refused_while_one_is_staging() {
        assert!(!update_running());
        assert!(UPDATE_RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok());
        let guard = ApplyGuard;
        assert!(update_running());
        for (typed, kind, begins) in [
            ("apply", SystemMessageType::Info, "An update is being staged already"),
            ("rollback", SystemMessageType::Error, "Not run: /update rollback. An apply is running, and it writes over the slot a rollback would return to."),
        ] {
            let (tx, mut rx) = mpsc::channel(4);
            handle_update_command(typed, &tx).await;
            match rx.recv().await.unwrap().unwrap().response_type.unwrap() {
                conversation_response::ResponseType::System(m) => {
                    assert_eq!(m.msg_type, kind as i32, "{typed}: {}", m.content);
                    assert!(m.content.starts_with(begins), "{typed}: {}", m.content);
                }
                other => panic!("{typed}: {other:?}"),
            }
        }
        drop(guard);
        assert!(!update_running(), "the guard releases the flag");
    }
}
