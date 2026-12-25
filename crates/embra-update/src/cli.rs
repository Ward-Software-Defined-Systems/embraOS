//! The command line: a subcommand and `--flag [value]` pairs. A flag that
//! needs a value and has none is an error naming it, like
//! `embra_common::args::Flags` for the services (this binary is not one).

use embra_boot::native_model::{self, NativeModel, Part};

pub const USAGE: &str = "usage: embra-update <command> [flags]
  snapshot [--label <l>] [--taken-by <who>] [--once] [--staging <s>] [--force] [--console]   a tar.gz of STATE and DATA under /embra/data/backups
  snapshot --check                                               whether a snapshot of what is there has room on DATA; nothing is written
  restore [<name>] [--yes] [--console]                           replace STATE and DATA with a backup
  list [--names]                                                 the backups, newest first
  delete <name>                                                  remove one backup
  import <name>                                                  check a backup's archive read from standard input and keep it as <name> (the web console's upload)
  check [--source <url>] [--tag <v…>] [--json]                   the release at the source against this one (--json: one object, the brain's form)
  apply [--yes] [--console] [--allow-downgrade] [--source <url>] [--tag <v…>]   write the release into the inactive slot and stage it
  status                                                         the booted, active and pending slots and what each holds
  rollback                                                       make the other slot the default again
  install --media <dir> [--disk <name>] [--yes] [--upgrade] [--allow-downgrade] [--accept-license] [--passphrase-file <f>] [--console] [--force]
                                                                 write embraOS from the installation medium to a local disk, or (--upgrade,
                                                                 and the installer's own question) into the other slot of the installation
                                                                 the disk holds, STATE and DATA kept. The licence is shown and asked about
                                                                 first; --accept-license accepts it on the command line, and --yes needs it.
                                                                 A clean install asks whether to encrypt STATE and DATA; with --yes, the
                                                                 first line of --passphrase-file encrypts them, and without it they are not
  encrypt [--console]                                            in an encryption boot: STATE and DATA become LUKS2 volumes where they are, under one
                                                                 disk passphrase, or an encryption under way is taken up where it stopped
  passphrase [--console]                                         in a passphrase boot: the disk passphrase changed on STATE and DATA (the current one,
                                                                 then the new one twice)
  grow-data [--console]                                          give DATA the rest of its disk when a gibibyte or more follows it
  boot-menu [--console]                                          put this release's boot menu on the ESP when this boot is of the default slot and both
                                                                 slots hold the files the menu reads; GRUB's loader and grubenv are left (embrad runs it
                                                                 once every service is healthy)
  model-list                                                     the native models (experimental), the licence of each with the policy on its use it comes with, and how each
                                                                 one's files stand on DATA
  model-install <model>                                          download a model's two files from the catalogue's source, the model file and the file it reads images through, check
                                                                 each and install it; a stopped download is resumed, and a file that is installed is left alone. Refused for a
                                                                 model that comes with a policy on its use until the operator accepted it on this machine (/native accept)
  model-import <model> [images]                                  check one of a model's files read from standard input against the catalogue and install it: the model file, or
                                                                 with the word images the file it reads images through (the web console's upload). Refused before a byte is
                                                                 read for a model whose policy is not accepted on this machine
  model-verify <model>                                           hash an installed model's files again: the catalogue's file gets its record, any other is removed
  model-remove <model>                                           remove a model's files from DATA
  model-remove-other <name>                                      remove a directory under the models' that is no model of the catalogue: what another release's model left";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `check`: the room alone is asked for, and nothing is written.
    Snapshot { label: String, taken_by: String, once: bool, staging: Option<String>, force: bool, check: bool, console: bool },
    Restore { name: Option<String>, yes: bool, console: bool },
    List { names_only: bool },
    Delete { name: String },
    Import { name: String },
    Check { source: Option<String>, tag: Option<String>, json: bool },
    Apply { source: Option<String>, tag: Option<String>, yes: bool, console: bool, allow_downgrade: bool },
    Status,
    Rollback,
    Install { media: String, disk: Option<String>, yes: bool, console: bool, force: bool, upgrade: bool, allow_downgrade: bool, accept_license: bool, passphrase_file: Option<String> },
    GrowData { console: bool },
    BootMenu { console: bool },
    Encrypt { console: bool },
    Passphrase { console: bool },
    ModelList,
    ModelInstall { model: &'static NativeModel },
    ModelImport { model: &'static NativeModel, part: Part },
    ModelVerify { model: &'static NativeModel },
    ModelRemove { model: &'static NativeModel },
    /// The directory of a model this release's catalogue does not have.
    ModelRemoveOther { name: String },
}

impl Command {
    /// `--console`: the job speaks and listens on the boot consoles (a
    /// maintenance boot or a job before the services), not on stdio.
    pub fn console(&self) -> bool {
        matches!(
            self,
            Command::Snapshot { console: true, .. }
                | Command::Restore { console: true, .. }
                | Command::Apply { console: true, .. }
                | Command::Install { console: true, .. }
                | Command::GrowData { console: true }
                | Command::BootMenu { console: true }
                | Command::Encrypt { console: true }
                | Command::Passphrase { console: true }
        )
    }
}

/// A label: a word of letters, digits, `_`, `.` and `-`, up to 32 characters.
pub fn valid_label(s: &str) -> bool {
    valid_word(s, 32)
}

/// A backup's name: the same grammar up to 80 characters, so it is one path
/// component with no `/` and never `..`.
pub fn valid_name(s: &str) -> bool {
    valid_word(s, 80)
}

fn valid_word(s: &str, max: usize) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    s.len() <= max && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The catalogue model a `model-*` command names: one word, a model's id.
fn named_model(sub: &str, positionals: &mut Vec<String>) -> Result<&'static NativeModel, String> {
    let ids = native_model::CATALOGUE.iter().map(|m| m.id).collect::<Vec<_>>().join(", ");
    let id = positionals.pop().ok_or_else(|| format!("{sub} needs a native model: {ids}"))?;
    if !positionals.is_empty() {
        return Err(format!("{sub} takes one native model: {ids}"));
    }
    native_model::by_id(&id).ok_or_else(|| format!("not a native model: {id:?} ({ids})"))
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let (sub, rest) = args.split_first().ok_or_else(|| "a command is needed".to_string())?;
    let mut positionals: Vec<String> = Vec::new();
    let mut label: Option<String> = None;
    let mut taken_by: Option<String> = None;
    let mut once = false;
    let mut staging: Option<String> = None;
    let mut force = false;
    let mut check = false;
    let mut yes = false;
    let mut console = false;
    let mut names = false;
    let mut source: Option<String> = None;
    let mut tag: Option<String> = None;
    let mut allow_downgrade = false;
    let mut json = false;
    let mut media: Option<String> = None;
    let mut disk: Option<String> = None;
    let mut upgrade = false;
    let mut accept_license = false;
    let mut passphrase_file: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        let mut value = |flag: &str| -> Result<String, String> {
            i += 1;
            rest.get(i).cloned().ok_or_else(|| format!("{flag} needs a value"))
        };
        match a {
            "--label" => label = Some(value("--label")?),
            "--taken-by" => taken_by = Some(value("--taken-by")?),
            "--once" => once = true,
            "--staging" => staging = Some(value("--staging")?),
            "--force" => force = true,
            "--check" => check = true,
            "--yes" => yes = true,
            "--console" => console = true,
            "--names" => names = true,
            "--source" => source = Some(value("--source")?),
            "--tag" => tag = Some(value("--tag")?),
            "--allow-downgrade" => allow_downgrade = true,
            "--json" => json = true,
            "--media" => media = Some(value("--media")?),
            "--disk" => disk = Some(value("--disk")?),
            "--upgrade" => upgrade = true,
            "--accept-license" => accept_license = true,
            "--passphrase-file" => passphrase_file = Some(value("--passphrase-file")?),
            s if s.starts_with("--") => return Err(format!("unknown flag {s}")),
            s => positionals.push(s.to_string()),
        }
        i += 1;
    }
    match sub.as_str() {
        "snapshot" => {
            let label = label.unwrap_or_else(|| "manual".to_string());
            if !valid_label(&label) {
                return Err(format!("not a label: {label:?} (letters, digits, _ . -; 32 at most)"));
            }
            let taken_by = taken_by.unwrap_or_else(|| "manual".to_string());
            if !valid_word(&taken_by, 32) {
                return Err(format!("not a taken-by value: {taken_by:?}"));
            }
            if !positionals.is_empty() {
                return Err(format!("snapshot takes no positional: {}", positionals.join(" ")));
            }
            if let Some(s) = &staging
                && !embra_boot::state::is_staging(s)
            {
                return Err(format!("not a staging: {s:?} (16 lowercase hex characters)"));
            }
            Ok(Command::Snapshot { label, taken_by, once, staging, force, check, console })
        }
        "restore" => {
            if positionals.len() > 1 {
                return Err("restore takes one name".into());
            }
            let name = positionals.pop();
            if let Some(n) = &name
                && !valid_name(n)
            {
                return Err(format!("not a backup name: {n:?}"));
            }
            Ok(Command::Restore { name, yes, console })
        }
        "list" => Ok(Command::List { names_only: names }),
        "delete" => {
            let name = positionals.pop().ok_or_else(|| "delete needs a name".to_string())?;
            if !positionals.is_empty() || !valid_name(&name) {
                return Err(format!("not a backup name: {name:?}"));
            }
            Ok(Command::Delete { name })
        }
        "import" => {
            let name = positionals.pop().ok_or_else(|| "import needs a name for the backup".to_string())?;
            if !positionals.is_empty() || !crate::import::importable_name(&name) {
                return Err(format!("not a name for a backup: {name:?}"));
            }
            Ok(Command::Import { name })
        }
        "check" => Ok(Command::Check { source, tag, json }),
        "apply" => Ok(Command::Apply { source, tag, yes, console, allow_downgrade }),
        "status" => Ok(Command::Status),
        "rollback" => Ok(Command::Rollback),
        "grow-data" => {
            if !positionals.is_empty() {
                return Err(format!("grow-data takes no positional: {}", positionals.join(" ")));
            }
            Ok(Command::GrowData { console })
        }
        "encrypt" | "passphrase" => {
            if !positionals.is_empty() {
                return Err(format!("{sub} takes no positional: {}", positionals.join(" ")));
            }
            Ok(if sub == "encrypt" { Command::Encrypt { console } } else { Command::Passphrase { console } })
        }
        "boot-menu" => {
            if !positionals.is_empty() {
                return Err(format!("boot-menu takes no positional: {}", positionals.join(" ")));
            }
            Ok(Command::BootMenu { console })
        }
        "install" => {
            let media = media.ok_or_else(|| "install needs --media <dir>, the mounted installation medium".to_string())?;
            if let Some(d) = &disk
                && (d.is_empty() || !d.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
            {
                return Err(format!("not a disk name: {d:?} (a bare device name such as sda or nvme0n1)"));
            }
            if !positionals.is_empty() {
                return Err(format!("install takes no positional: {}", positionals.join(" ")));
            }
            Ok(Command::Install { media, disk, yes, console, force, upgrade, allow_downgrade, accept_license, passphrase_file })
        }
        "model-list" => {
            if !positionals.is_empty() {
                return Err(format!("model-list takes no positional: {}", positionals.join(" ")));
            }
            Ok(Command::ModelList)
        }
        "model-install" => Ok(Command::ModelInstall { model: named_model("model-install", &mut positionals)? }),
        "model-import" => {
            // The word after the model says that the file is its image file.
            let part = if positionals.len() == 2 && positionals.last().is_some_and(|word| word == "images") {
                positionals.pop();
                Part::Images
            } else {
                Part::Model
            };
            Ok(Command::ModelImport { model: named_model("model-import", &mut positionals)?, part })
        }
        "model-verify" => Ok(Command::ModelVerify { model: named_model("model-verify", &mut positionals)? }),
        "model-remove" => Ok(Command::ModelRemove { model: named_model("model-remove", &mut positionals)? }),
        // What a release whose catalogue had other models left: one word, the
        // directory's name, which is no model of this catalogue's.
        "model-remove-other" => {
            let name = positionals.pop().ok_or_else(|| "model-remove-other needs a directory's name under the models' directory".to_string())?;
            if !positionals.is_empty() {
                return Err("model-remove-other takes one name".to_string());
            }
            if native_model::by_id(&name).is_some() {
                return Err(format!("{name} is a model of the catalogue: model-remove removes its files"));
            }
            if !native_model::id_shaped(&name) {
                return Err(format!("not a name a model's directory has: {name:?}"));
            }
            Ok(Command::ModelRemoveOther { name })
        }
        other => Err(format!("unknown command {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Command, String> {
        parse(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn boot_menu_takes_the_console_flag_and_nothing_else() {
        assert_eq!(p("boot-menu"), Ok(Command::BootMenu { console: false }));
        let on_consoles = p("boot-menu --console").unwrap();
        assert_eq!(on_consoles, Command::BootMenu { console: true });
        assert!(on_consoles.console(), "embrad's job speaks on the boot consoles");
        assert!(p("boot-menu vda").unwrap_err().contains("takes no positional"));
        assert!(USAGE.contains("\n  boot-menu [--console] "));
    }

    #[test]
    fn every_subcommand_and_flag_parses_and_a_flag_without_its_value_is_an_error() {
        assert_eq!(
            p("snapshot --label pre-v0.24.0 --taken-by pending-slot --once"),
            Ok(Command::Snapshot { label: "pre-v0.24.0".into(), taken_by: "pending-slot".into(), once: true, staging: None, force: false, check: false, console: false })
        );
        assert_eq!(
            p("snapshot --label pre-v0.24.0 --taken-by pending-slot --once --staging 0123456789abcdef"),
            Ok(Command::Snapshot { label: "pre-v0.24.0".into(), taken_by: "pending-slot".into(), once: true, staging: Some("0123456789abcdef".into()), force: false, check: false, console: false })
        );
        assert!(p("snapshot --once --staging 0123").is_err(), "a staging has its shape");
        assert!(p("snapshot --once --staging").is_err());
        assert_eq!(
            p("snapshot"),
            Ok(Command::Snapshot { label: "manual".into(), taken_by: "manual".into(), once: false, staging: None, force: false, check: false, console: false })
        );
        assert_eq!(
            p("snapshot --check"),
            Ok(Command::Snapshot { label: "manual".into(), taken_by: "manual".into(), once: false, staging: None, force: false, check: true, console: false })
        );
        assert!(USAGE.contains("\n  snapshot --check "), "the question of room has its line in the usage");
        assert_eq!(p("restore 2026-11-05_101200_manual --yes"), Ok(Command::Restore { name: Some("2026-11-05_101200_manual".into()), yes: true, console: false }));
        assert_eq!(p("restore --console"), Ok(Command::Restore { name: None, yes: false, console: true }));
        assert_eq!(p("list --names"), Ok(Command::List { names_only: true }));
        assert_eq!(p("delete 2026-11-05_101200_manual"), Ok(Command::Delete { name: "2026-11-05_101200_manual".into() }));
        assert_eq!(p("import 2026-11-05_101200_manual"), Ok(Command::Import { name: "2026-11-05_101200_manual".into() }));
        assert!(p("import").unwrap_err().contains("needs a name"));
        assert!(p("import 2026-11-05_101200_manual.partial").unwrap_err().contains("not a name for a backup"));
        assert!(p("import a b").unwrap_err().contains("not a name for a backup"));
        assert!(p("import ../etc").unwrap_err().contains("not a name for a backup"));
        assert!(!p("import mine").unwrap().console());
        assert_eq!(p("check --source https://m/x --tag v1.2.3"), Ok(Command::Check { source: Some("https://m/x".into()), tag: Some("v1.2.3".into()), json: false }));
        assert_eq!(p("check --json"), Ok(Command::Check { source: None, tag: None, json: true }));
        assert_eq!(p("apply --yes --allow-downgrade"), Ok(Command::Apply { source: None, tag: None, yes: true, console: false, allow_downgrade: true }));
        assert_eq!(p("status"), Ok(Command::Status));
        assert!(p("snapshot --console").unwrap().console() && p("apply --console").unwrap().console() && !p("status").unwrap().console());
        assert_eq!(
            p("install --media /run/embra/media --disk vda --yes --console"),
            Ok(Command::Install { media: "/run/embra/media".into(), disk: Some("vda".into()), yes: true, console: true, force: false, upgrade: false, allow_downgrade: false, accept_license: false , passphrase_file: None })
        );
        assert_eq!(
            p("install --media /run/embra/media --upgrade --disk vda --yes --allow-downgrade"),
            Ok(Command::Install { media: "/run/embra/media".into(), disk: Some("vda".into()), yes: true, console: false, force: false, upgrade: true, allow_downgrade: true, accept_license: false , passphrase_file: None })
        );
        assert!(!p("install --media /run/embra/media").unwrap().console());
        assert_eq!(
            p("install --media /run/embra/media --disk vda --yes --accept-license"),
            Ok(Command::Install { media: "/run/embra/media".into(), disk: Some("vda".into()), yes: true, console: false, force: false, upgrade: false, allow_downgrade: false, accept_license: true , passphrase_file: None })
        );
        assert!(p("install").unwrap_err().contains("--media"));
        assert!(p("install --media /m --disk /dev/sda").unwrap_err().contains("not a disk name"));
        assert!(p("install --media /m sda").unwrap_err().contains("no positional"));
        assert_eq!(p("grow-data --console"), Ok(Command::GrowData { console: true }));
        assert!(p("grow-data --console").unwrap().console() && !p("grow-data").unwrap().console());
        assert!(p("grow-data vda").unwrap_err().contains("no positional"));
        assert_eq!(p("rollback"), Ok(Command::Rollback));
        assert!(p("check --source").unwrap_err().contains("--source needs a value"));
        assert!(p("snapshot --label").unwrap_err().contains("--label needs a value"));
        assert!(p("snapshot --label ../x").unwrap_err().contains("not a label"));
        assert!(p("restore ../etc").unwrap_err().contains("not a backup name"));
        assert!(p("delete").unwrap_err().contains("needs a name"));
        assert!(p("frobnicate").unwrap_err().contains("unknown command"));
        assert!(p("list --verbose").unwrap_err().contains("unknown flag"));
        assert!(p("").is_err());
    }

    #[test]
    fn a_model_command_names_one_model_of_the_catalogue() {
        let first = native_model::by_id("qwen3.8-27b").unwrap();
        assert_eq!(p("model-list"), Ok(Command::ModelList));
        assert_eq!(p("model-install qwen3.8-27b"), Ok(Command::ModelInstall { model: first }));
        assert_eq!(p("model-import qwen3.8-27b"), Ok(Command::ModelImport { model: first, part: Part::Model }));
        assert_eq!(p("model-import qwen3.8-27b images"), Ok(Command::ModelImport { model: first, part: Part::Images }));
        assert_eq!(p("model-import images").unwrap_err(), "not a native model: \"images\" (qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16)");
        assert_eq!(p("model-import qwen3.8-27b weights").unwrap_err(), "model-import takes one native model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16");
        assert_eq!(p("model-install qwen3.8-27b images").unwrap_err(), "model-install takes one native model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16", "an install brings both files");
        assert_eq!(p("model-verify qwen3.8-27b"), Ok(Command::ModelVerify { model: first }));
        assert_eq!(p("model-remove qwen4-35b-a3b"), Ok(Command::ModelRemove { model: native_model::by_id("qwen4-35b-a3b").unwrap() }));
        // The directory of a model this catalogue does not have: a name an
        // id could be, and no model of the catalogue.
        assert_eq!(p("model-remove-other qwen3.5-4b"), Ok(Command::ModelRemoveOther { name: "qwen3.5-4b".into() }));
        assert_eq!(p("model-remove-other qwen3.8-27b").unwrap_err(), "qwen3.8-27b is a model of the catalogue: model-remove removes its files");
        assert!(p("model-remove-other").unwrap_err().contains("needs a directory's name"));
        assert!(p("model-remove-other qwen3.5-4b qwen3.5-9b").unwrap_err().contains("takes one name"));
        for not_a_name in ["../models", ".lock", "Qwen3.5-4B", "a/b", "a_b"] {
            assert!(p(&format!("model-remove-other {not_a_name}")).unwrap_err().starts_with("not a name a model's directory has: "), "{not_a_name}");
        }
        assert_eq!(p("model-import").unwrap_err(), "model-import needs a native model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16");
        assert_eq!(p("model-verify qwen3.8-27b qwen4-35b-a3b").unwrap_err(), "model-verify takes one native model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16");
        for not_one in ["../etc", "qwen3.8-27b/..", "Qwen3.8-27B", "qwen3.8-9b", "Qwen3.8-27B-Q4_K_M.gguf", "qwen3.5-4b", "qwen3.5-9b"] {
            assert!(p(&format!("model-remove {not_one}")).unwrap_err().starts_with("not a native model: "), "{not_one}");
        }
        assert!(p("model-list all").unwrap_err().contains("no positional"));
        assert!(p("model-import qwen3.8-27b --console").is_ok_and(|c| !c.console()), "a model job speaks on stdio");
        // Every model command is in the usage.
        for command in ["model-list", "model-install <model>", "model-import <model> [images]", "model-verify <model>", "model-remove <model>", "model-remove-other <name>"] {
            assert!(USAGE.contains(&format!("\n  {command} ")), "{command}");
        }
    }

    #[test]
    fn a_name_is_one_path_component() {
        assert!(valid_name("2026-11-05_101200_pre-v0.24.0-phase2"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(".."));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name(""));
        assert!(!valid_name(&"x".repeat(81)));
        assert!(valid_label("nightly"));
        assert!(!valid_label(&"x".repeat(33)));
    }
}
