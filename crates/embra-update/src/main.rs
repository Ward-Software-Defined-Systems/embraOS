//! embra-update — the OS's own backups and updates: snapshots of STATE and
//! DATA and their restore; the signed release checked, written into the
//! inactive slot and staged for GRUB; the status and the rollback; the
//! default slot's boot menu put on the ESP; the files
//! of the native models (experimental) on DATA, each checked against the
//! catalogue. Run by
//! embrad in a maintenance boot from the GRUB menu and by the brain for the
//! operator's slash commands; never a tool of the model, with one exception
//! that changes nothing: the brain runs `check --json` by itself, once a day
//! and for the `update_check` tool, always with that command line and no
//! word of the model's on it.
//!
//! Exit codes, read by both callers: 0 done; 1 failed, the last stderr line
//! is the reason; 2 refused by a precondition, nothing was changed; 3 nothing
//! to do. Progress goes to the operator, one line per phase: the boot
//! consoles under `--console` (both of them, the prompts answered on either),
//! stdout otherwise (`console::Operator`); no print macro touches a console
//! that may refuse the write.

mod boot_menu;
mod cli;
mod console;
mod db;
mod encrypt;
mod fetch;
mod grow;
mod import;
mod install;
mod manifest;
mod models;
mod paths;
mod pubkey;
mod slot;
mod snapshot;
mod source;
mod update;

use std::io::Write;
use std::process::ExitCode;

use cli::Command;
use snapshot::Roots;

pub const EXIT_DONE: u8 = 0;
pub const EXIT_FAILED: u8 = 1;
pub const EXIT_REFUSED: u8 = 2;
pub const EXIT_NOTHING: u8 = 3;

/// What a command came to.
#[derive(Debug)]
pub enum Outcome {
    Done,
    /// The precondition that stopped it; nothing was changed.
    Refused(String),
    /// Nothing to do, and why.
    Nothing(String),
    /// It failed on the way; the reason is the last line.
    Failed(String),
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match cli::parse(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            eprintln!("{}", cli::USAGE);
            return ExitCode::from(EXIT_REFUSED);
        }
    };
    let mut op = console::Operator::for_console(cmd.console());
    match run(cmd, &mut op) {
        Ok(Outcome::Done) => ExitCode::from(EXIT_DONE),
        Ok(Outcome::Refused(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(EXIT_REFUSED)
        }
        Ok(Outcome::Nothing(msg)) => {
            // `check --json` has said all of it in its object.
            if !msg.is_empty() {
                op.line(&msg);
            }
            ExitCode::from(EXIT_NOTHING)
        }
        Ok(Outcome::Failed(msg)) => {
            eprintln!("{msg}");
            ExitCode::from(EXIT_FAILED)
        }
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

fn run(cmd: Command, op: &mut console::Operator) -> anyhow::Result<Outcome> {
    let roots = Roots::os();
    match cmd {
        Command::Snapshot { label, taken_by, once, staging, force, check, console: _ } => {
            if check {
                // The room alone, for a session about to schedule a snapshot
                // for the next boot: nothing is written, so a database that
                // runs is no reason to refuse the question.
                const MB: u64 = 1024 * 1024;
                return Ok(match snapshot::room(&roots)? {
                    snapshot::Room::Fits { needed, free } => {
                        op.line(&format!(
                            "fits: the snapshot needs {} MB plus a reserve of {} MB; DATA has {} MB free",
                            needed / MB,
                            paths::RESERVE_BYTES / MB,
                            free / MB
                        ));
                        Outcome::Done
                    }
                    snapshot::Room::Short(refusal) => Outcome::Refused(refusal),
                });
            }
            if !force && db::database_is_running() {
                return Ok(Outcome::Refused(
                    "refused: the database is running, so a copy of its files would be inconsistent; a snapshot runs before the services start (the boot menu's entry, or /backup create for the next boot)".into(),
                ));
            }
            if once && snapshot::taken_here(&snapshot::list(&roots), &label, staging.as_deref()) {
                return Ok(Outcome::Nothing(format!("snapshot \"{label}\" exists already; nothing to do")));
            }
            let release = embra_boot::Release::read().ok();
            let record = match snapshot::create(&roots, &label, &taken_by, release.as_ref(), staging.as_deref(), op)? {
                snapshot::CreateOutcome::Created(r) => *r,
                snapshot::CreateOutcome::Refused(msg) => return Ok(Outcome::Refused(msg)),
            };
            // The snapshot is taken: what the rotation could not remove is
            // said and does not fail the job, which a trial boot halts on.
            let rotated = snapshot::rotate(&roots);
            if !rotated.removed.is_empty() {
                op.line(&format!("rotation: removed {}", rotated.removed.join(", ")));
            }
            if !rotated.left.is_empty() {
                op.line(&format!("rotation: could not remove {}", rotated.left.join(", ")));
            }
            op.line(&format!(
                "snapshot: {} files, {} MB → {}",
                record.files,
                record.bytes_archive / (1024 * 1024),
                roots.backups.join(&record.name).display()
            ));
            Ok(Outcome::Done)
        }
        Command::Restore { name, yes, console } => {
            if db::database_is_running() {
                return Ok(Outcome::Refused(
                    "refused: the database is running; a restore runs before the services start (the boot menu's entry, or /backup restore for the next boot)".into(),
                ));
            }
            let entries = snapshot::list(&roots);
            let name = match name {
                Some(n) => n,
                None if console => {
                    let unfinished = snapshot::unfinished_restore(&roots);
                    match console::choose(&entries, unfinished.as_deref(), op) {
                        console::Choice::Restore(i) => entries[i].name.clone(),
                        console::Choice::Start => {
                            snapshot::end_restore(&roots)?;
                            return Ok(Outcome::Nothing("restore: the restore that did not finish is dropped; the next normal boot starts with what is there".into()));
                        }
                        console::Choice::Nothing => return Ok(Outcome::Refused("restore: nothing chosen; nothing was changed".into())),
                    }
                }
                None => return Ok(Outcome::Refused("restore: name the backup (embra-update list), or --console to choose".into())),
            };
            if !yes && !console {
                return Ok(Outcome::Refused(format!(
                    "restore: this replaces STATE and DATA with \"{name}\"; add --yes to proceed"
                )));
            }
            let release = embra_boot::Release::read().ok();
            match snapshot::restore(&roots, &name, release.as_ref(), op)? {
                snapshot::RestoreOutcome::Restored => Ok(Outcome::Done),
                snapshot::RestoreOutcome::Refused(msg) => Ok(Outcome::Refused(msg)),
            }
        }
        Command::List { names_only } => {
            for line in snapshot::listing(&snapshot::list(&roots), names_only, &roots.backups) {
                writeln!(op, "{line}")?;
            }
            Ok(Outcome::Done)
        }
        Command::Delete { name } => match snapshot::delete(&roots, &name)? {
            true => {
                op.line(&format!("deleted {name}"));
                Ok(Outcome::Done)
            }
            false => Ok(Outcome::Refused(format!("delete: no backup named \"{name}\""))),
        },
        // The archive comes on standard input (the web console's upload
        // pipes it in) and the services run meanwhile: nothing of STATE or
        // DATA is read, so the database is not asked about.
        Command::Import { name } => match import::import(&roots, &name, std::io::stdin().lock(), op)? {
            import::ImportOutcome::Imported(_) => Ok(Outcome::Done),
            import::ImportOutcome::Refused(msg) => Ok(Outcome::Refused(msg)),
        },
        Command::Check { source, tag, json } => Ok(update::check_command(source.as_deref(), tag.as_deref(), json, op)),
        Command::Apply { source, tag, yes, console, allow_downgrade } => {
            Ok(update::apply_command(&roots, source.as_deref(), tag.as_deref(), yes, console, allow_downgrade, op))
        }
        Command::Status => Ok(update::status_command(op)),
        Command::Rollback => Ok(update::rollback_command(op)),
        Command::Install { media, disk, yes, console: _, force, upgrade, allow_downgrade, accept_license, passphrase_file } => {
            let wanted = install::Wanted { disk: disk.as_deref(), yes, upgrade, allow_downgrade, accept_license, passphrase_file: passphrase_file.as_deref() };
            Ok(install::install_command(std::path::Path::new(&media), wanted, force, op))
        }
        Command::GrowData { console: _ } => Ok(grow::grow_data_command(op)),
        Command::Encrypt { console: _ } => Ok(encrypt::encrypt_command(op)),
        Command::Passphrase { console: _ } => Ok(encrypt::passphrase_command(op)),
        Command::BootMenu { console: _ } => Ok(boot_menu::boot_menu_command(op)),
        Command::ModelList => Ok(models::list_command(&roots, op)),
        Command::ModelInstall { model } => Ok(models::install_command(&roots, model, op)),
        // The file comes on standard input, as a backup's archive does.
        Command::ModelImport { model, part } => Ok(models::import_command(&roots, model, part, std::io::stdin().lock(), op)),
        Command::ModelVerify { model } => Ok(models::verify_command(&roots, model, op)),
        Command::ModelRemove { model } => Ok(models::remove_command(&roots, model, op)),
        Command::ModelRemoveOther { name } => Ok(models::remove_other_command(&roots, &name, op)),
    }
}
