//! `encrypt` and `passphrase`: STATE and DATA as LUKS2 volumes, converted
//! where they are, and the disk passphrase changed (stage C of the plan of
//! 2026-12-05).
//!
//! `encrypt` runs in an encryption boot (the menu's entry,
//! `embra.mode=encrypt`, or embra-init's mark): STATE and DATA are tmpfs and
//! the volumes are not mounted. Nothing of the encryption is done before
//! both volumes are read, checked and measured: a volume that is neither
//! ext4 nor LUKS2 is refused first; a fresh start (both volumes plain)
//! shows what encryption means and asks for a typed `yes` and says when the
//! other slot could not open the volumes; each plain volume is then
//! checked (`e2fsck -f -p`: resize2fs measures only a filesystem that is
//! clean, and a cut shrink or a lost power leaves one that is not) and
//! measured, and one that cannot give 32 MiB is refused. Then the new
//! passphrase twice, or for a run that takes up an encryption under way the
//! one it was started with (both volumes finished: the entry chosen on an
//! encrypted machine, which says so and does each volume's end alone), and
//! each volume, STATE first:
//!
//! | The volume is | Steps |
//! |---|---|
//! | plain ext4 (checked) | labelled `embra-encrypting`; shrunk by 32 MiB unless it is already; `reencrypt --encrypt --init-only` in its directory on the ESP; resumed to its end |
//! | labelled, with a leftover header on the ESP that carries the requirement | the header put back from the leftover (a placement that was cut), then resumed |
//! | labelled, without one | as plain: the move had not ended, the volume's head is untouched |
//! | LUKS2 that cryptsetup cannot read, with such a leftover | put back, then resumed |
//! | LUKS2, unfinished | resumed (repaired first when the resume is refused); when the passphrase opens only a leftover that carries the requirement, the volume's keyslot was cut while the header was placed: put back first |
//! | LUKS2, finished | the end alone |
//!
//! The end, for every volume: opened, `e2fsck -f -p`, filled (the 16 MiB
//! its move took), its label put back (STATE, DATA), closed, its leftovers
//! removed. A cut anywhere is taken up at the next boot, which embra-init
//! makes an encryption boot (C0 of the plan: a cut placement can leave a
//! volume that looks like plain ext4, hence the label).
//!
//! `passphrase` runs in a passphrase boot, after embra-init opened both
//! volumes with the current passphrase: the new one is added to each volume
//! it does not open yet, and only then the current one removed from each it
//! still opens. One passphrase opens both at every point, and a second run
//! finishes what a cut first left.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use embra_boot::console::Secret;
use embra_boot::luks::{self, Outcome as Opened};
use embra_boot::{BootStatus, partitions, slot};

use crate::Outcome;
use crate::console::Operator;

mod room;

/// What a volume gives up for its LUKS2 header (`--reduce-device-size`):
/// the header takes 16 MiB and the data starts there; the other 16 MiB hold
/// the moved first segment until the end, and the fill gives them back.
pub const ROOM: u64 = 32 * 1024 * 1024;
/// The directory on the ESP each volume's encryption runs in: cryptsetup
/// writes its temporary header there, where a power cut does not take it.
pub const ESP_DIR: &str = "embraos-encrypt";
/// The name cryptsetup gives its temporary header: `LUKS2-temp-<uuid>.new`.
const LEFTOVER_PREFIX: &str = "LUKS2-temp-";
const LEFTOVER_SUFFIX: &str = ".new";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    pub name: &'static str,
    pub dev: PathBuf,
    pub mapping: &'static str,
}

impl Volume {
    pub fn state(dev: PathBuf) -> Volume {
        Volume { name: "STATE", dev, mapping: luks::STATE_MAPPING }
    }

    pub fn data(dev: PathBuf) -> Volume {
        Volume { name: "DATA", dev, mapping: luks::DATA_MAPPING }
    }

    /// Its directory on the ESP, under the ESP's root.
    pub fn esp_dir(&self) -> PathBuf {
        Path::new(ESP_DIR).join(self.name.to_ascii_lowercase())
    }
}

/// A volume as it stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Plain { errors: bool, encrypting: bool },
    Unfinished,
    Finished,
    Unreadable,
    Luks1,
    Other,
}

/// What happens to a volume in this run.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Plan {
    /// Plain: checked, shrunk, labelled, encrypted. `stale`: a leftover
    /// from before the move ended, removed first.
    Convert { stale: bool },
    /// The header put back from this leftover on the ESP, then resumed.
    PutBack(String),
    /// Resumed; `leftover` names a leftover on the ESP that carries the
    /// requirement: whether the volume's own keyslot or the leftover's
    /// opens with the passphrase decides between this and `PutBack`.
    Resume { leftover: Option<String> },
    Finish,
}

/// How resize2fs takes a plain volume's 32 MiB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shrink {
    /// As resize2fs judges by its own estimate.
    Checked,
    /// Forced (`-f`): its estimate refused, and dumpe2fs's listing shows
    /// the room ([`room::forced_fits`]).
    Forced,
}

/// The steps that touch a volume, the ESP and the other slot; the tests
/// record them.
pub trait Steps {
    fn state(&mut self, v: &Volume) -> Result<State, String>;
    fn partition_bytes(&mut self, v: &Volume) -> Result<u64, String>;
    /// The size of its ext4 filesystem, from the superblock.
    fn fs_bytes(&mut self, v: &Volume) -> Result<u64, String>;
    /// The smallest its filesystem can be (`resize2fs -P`).
    fn min_fs_bytes(&mut self, v: &Volume) -> Result<u64, String>;
    /// Whether `resize2fs -f` can shrink its filesystem to `bytes`, read
    /// from dumpe2fs's listing of it ([`room::forced_fits`]).
    fn forced_fits(&mut self, v: &Volume, bytes: u64) -> Result<bool, String>;
    /// `e2fsck -f -p`, or `-f -y` with `fix_all`, on `dev`: its exit code.
    fn fsck(&mut self, dev: &Path, fix_all: bool) -> Result<i32, String>;
    fn shrink(&mut self, v: &Volume, bytes: u64, how: Shrink) -> Result<(), String>;
    fn set_label(&mut self, dev: &Path, label: &str) -> Result<(), String>;
    /// The temporary header a cut left in the volume's directory on the ESP.
    fn leftover(&mut self, v: &Volume) -> Result<Option<String>, String>;
    /// Whether that header carries the requirement the library writes once
    /// the move has ended (C0 of the plan of 2026-12-05).
    fn leftover_moved(&mut self, v: &Volume, name: &str) -> Result<bool, String>;
    fn test_leftover(&mut self, v: &Volume, name: &str, s: &Secret) -> Result<Opened, String>;
    fn restore(&mut self, v: &Volume, name: &str) -> Result<(), String>;
    fn clear_leftovers(&mut self, v: &Volume) -> Result<(), String>;
    /// `reencrypt --encrypt --init-only`, in the volume's directory on the ESP.
    fn init(&mut self, v: &Volume, s: &Secret) -> Result<(), String>;
    /// `reencrypt --resume-only` to its end, the progress said.
    fn resume(&mut self, v: &Volume, s: &Secret, op: &mut Operator) -> Result<(), String>;
    fn repair(&mut self, v: &Volume, s: &Secret) -> Result<(), String>;
    fn test(&mut self, v: &Volume, s: &Secret) -> Result<Opened, String>;
    /// Opened, `--disable-keyring`: the mapping's device.
    fn open(&mut self, v: &Volume, s: &Secret) -> Result<PathBuf, String>;
    fn fill(&mut self, mapped: &Path) -> Result<(), String>;
    fn close(&mut self, v: &Volume) -> Result<(), String>;
    fn add_key(&mut self, v: &Volume, current: &Secret, new: &Secret) -> Result<(), String>;
    fn remove_key(&mut self, v: &Volume, s: &Secret) -> Result<(), String>;
    /// The other slot's release, and whether it can open the volumes (its
    /// root holds cryptsetup); `None` when it holds no release.
    fn other_slot(&mut self) -> Option<(String, bool)>;
}

/// What the first screen says, before anything is changed.
pub const FIRST_SCREEN: &[&str] = &[
    "Disk encryption: STATE and DATA become LUKS2 volumes, where they are, under one disk passphrase.",
    "- Every start of this machine then asks for the disk passphrase at its display or its serial line: after an update's restart and after a power cut too. A machine with neither cannot start.",
    "- The passphrase cannot be recovered. Forgotten, what STATE and DATA hold is lost.",
    "- Each volume is shrunk by 32 MiB first. A power cut while a volume is shrunk can cost what it holds; a cut later on is taken up where it stopped at the next start.",
    "- A backup downloaded from this machine is not encrypted.",
];
pub const CONFIRM: &str = "Type yes if a backup of this machine is kept off it, and the encryption starts: ";
pub const NEW_PROMPT: &str = "New disk passphrase (8 characters or more: letters, digits, punctuation, spaces): ";
pub const AGAIN_PROMPT: &str = "The same again: ";
pub const EXISTING_PROMPT: &str = "Disk passphrase: ";
pub const CURRENT_PROMPT: &str = "Current disk passphrase: ";
pub const DIFFER: &str = "The two passphrases differ; nothing was set. Type the new one again.";
/// What a run that takes up an encryption under way says first.
pub const UNDER_WAY: &str = "An encryption of STATE and DATA is under way: type the disk passphrase it was started with.";
/// What the entry says on a machine whose volumes are both encrypted: it
/// opens, checks and fills each, and changes nothing else.
pub const ALREADY: &str = "STATE and DATA are encrypted already. Type the disk passphrase: each is opened, checked and given back the 16 MiB its move took, if a cut left them out; nothing else changes.";
/// The last line of an encryption.
pub const ENCRYPTED: &str = "STATE and DATA are encrypted. From the next start on, the machine asks for the disk passphrase.";
/// The last line on a machine whose volumes were encrypted already.
pub const CHECKED: &str = "STATE and DATA are encrypted and checked, and each filesystem fills its volume.";

/// The typed confirmation: the word `yes`, nothing shorter.
fn typed_yes(answer: Option<&str>) -> bool {
    answer.map(str::trim) == Some("yes")
}

/// STATE and DATA, beside the slot this boot runs from.
fn volumes_here() -> Result<[Volume; 2], String> {
    let find = |name: &str| partitions::find_partition_beside_root(name).ok_or_else(|| format!("no partition named {name}"));
    Ok([Volume::state(find(slot::STATE_PARTITION)?), Volume::data(find(slot::DATA_PARTITION)?)])
}

/// The command `encrypt`: refused outside an encryption boot.
pub fn encrypt_command(op: &mut Operator) -> Outcome {
    if BootStatus::read().map(|s| s.mode) != Some("encrypt".to_string()) {
        return Outcome::Refused("refused: not an encryption boot (choose \"Encrypt STATE and DATA\" in the boot menu)".into());
    }
    let (volumes, esp) = match (volumes_here(), partitions::find_partition_beside_root(slot::ESP_PARTITION)) {
        (Ok(v), Some(e)) => (v, e),
        (Err(e), _) => return Outcome::Refused(format!("refused: {e}")),
        (_, None) => return Outcome::Refused(format!("refused: no partition named {}", slot::ESP_PARTITION)),
    };
    let mut real = Real { esp };
    encrypt_with(&mut real, &volumes, op)
}

/// The encryption on `volumes` (STATE, DATA).
pub fn encrypt_with(steps: &mut dyn Steps, volumes: &[Volume; 2], op: &mut Operator) -> Outcome {
    // Both volumes read, and the plan of each made, before anything changes.
    let mut plans: Vec<Plan> = Vec::new();
    for v in volumes {
        let state = match steps.state(v) {
            Ok(s) => s,
            Err(e) => return Outcome::Failed(format!("{} could not be read: {e}", v.name)),
        };
        let plan = match plan_of(steps, v, state) {
            Ok(p) => p,
            Err(refused) => return Outcome::Refused(format!("refused: {refused}; nothing was changed")),
        };
        plans.push(plan);
    }
    let fresh = plans.iter().all(|p| *p == Plan::Convert { stale: false });
    if fresh {
        for line in FIRST_SCREEN {
            op.line(line);
        }
        if !typed_yes(op.ask(CONFIRM).as_deref()) {
            return Outcome::Refused("encryption: not confirmed; nothing was changed".into());
        }
        if let Some((release, false)) = steps.other_slot() {
            op.line(&format!(
                "The other slot holds embraOS {release}, which cannot open encrypted volumes: once STATE and DATA are encrypted it is no fallback. GRUB does not start it on its own; chosen by hand in the boot menu it halts at its start and changes nothing, and a rollback to it is refused. The next update replaces it."
            ));
            if !typed_yes(op.ask("Type yes to go on: ").as_deref()) {
                return Outcome::Refused("encryption: not confirmed; nothing was changed".into());
            }
        }
    }
    // Each plain volume checked, then measured: resize2fs and dumpe2fs
    // measure only a clean filesystem. A refusal here leaves the volumes
    // plain.
    let mut shrinks = [Shrink::Checked; 2];
    for ((v, plan), shrink) in volumes.iter().zip(&plans).zip(&mut shrinks) {
        if let Plan::Convert { .. } = plan {
            if let Err(e) = check(steps, v, op) {
                return Outcome::Refused(format!("refused: {}: {e}; nothing of the encryption was done", v.name));
            }
            match room_for(steps, v) {
                Ok(how) => *shrink = how,
                Err(refused) => return Outcome::Refused(format!("refused: {refused}; nothing of the encryption was done")),
            }
        }
    }
    let existing = plans.iter().any(|p| !matches!(p, Plan::Convert { .. }));
    // Both finished: the entry chosen on an encrypted machine, which ends
    // each volume and nothing else.
    let already = plans.iter().all(|p| *p == Plan::Finish);
    let secret = if existing {
        match existing_passphrase(steps, volumes, &plans, if already { ALREADY } else { UNDER_WAY }, op) {
            Some(s) => {
                settle(steps, volumes, &mut plans, &s);
                s
            }
            None => return Outcome::Refused("encryption: no passphrase was typed; nothing was changed".into()),
        }
    } else {
        match new_passphrase(op) {
            Some(s) => s,
            None => return Outcome::Refused("encryption: no passphrase was typed; nothing was changed".into()),
        }
    };
    for ((v, plan), shrink) in volumes.iter().zip(&plans).zip(shrinks) {
        if let Err(e) = take(steps, v, plan, shrink, &secret, op) {
            return Outcome::Failed(format!("{}: {e}. The next start takes the encryption up where it stopped", v.name));
        }
    }
    op.line(if already { CHECKED } else { ENCRYPTED });
    Outcome::Done
}

/// What happens to a volume, from what it is: `Err` refuses the run.
fn plan_of(steps: &mut dyn Steps, v: &Volume, state: State) -> Result<Plan, String> {
    let moved_leftover = |steps: &mut dyn Steps| -> Result<Option<String>, String> {
        match steps.leftover(v)? {
            Some(name) if steps.leftover_moved(v, &name)? => Ok(Some(name)),
            _ => Ok(None),
        }
    };
    match state {
        State::Plain { encrypting: false, .. } => Ok(Plan::Convert { stale: false }),
        State::Plain { encrypting: true, .. } => Ok(match moved_leftover(steps)? {
            Some(name) => Plan::PutBack(name),
            None => Plan::Convert { stale: true },
        }),
        State::Unreadable => match moved_leftover(steps)? {
            Some(name) => Ok(Plan::PutBack(name)),
            None => Err(format!("{}'s LUKS2 header cannot be read, and the ESP holds no copy of it", v.name)),
        },
        State::Unfinished => Ok(Plan::Resume { leftover: moved_leftover(steps)? }),
        State::Finished => Ok(Plan::Finish),
        State::Luks1 => Err(format!("{} is a LUKS1 volume, which embraOS never makes", v.name)),
        State::Other => Err(format!("{} holds neither an ext4 filesystem nor a LUKS2 volume", v.name)),
    }
}

/// Whether a plain volume can give its 32 MiB, and how: given already, or
/// resize2fs's estimate leaves the room, or (the estimate runs high on a
/// filesystem with `flex_bg`) dumpe2fs's listing shows the room for a
/// forced shrink.
fn room_for(steps: &mut dyn Steps, v: &Volume) -> Result<Shrink, String> {
    let part = steps.partition_bytes(v)?;
    let target = part.saturating_sub(ROOM);
    if steps.fs_bytes(v)? <= target {
        return Ok(Shrink::Checked);
    }
    let min = steps.min_fs_bytes(v)?;
    if min <= target {
        return Ok(Shrink::Checked);
    }
    match steps.forced_fits(v, target) {
        Ok(true) => Ok(Shrink::Forced),
        Ok(false) => Err(no_room(v, min, part)),
        Err(e) => Err(format!("{} (its free room could not be counted: {e})", no_room(v, min, part))),
    }
}

/// The refusal of a volume without the room: resize2fs's estimate named as
/// its own, and what makes room.
fn no_room(v: &Volume, min: u64, part: u64) -> String {
    const MB: u64 = 1024 * 1024;
    let remedy = if v.name == "DATA" {
        "Free room on DATA (a native model: /native remove; older snapshots: /backup delete) or give it a larger disk"
    } else {
        "Free room on STATE"
    };
    format!(
        "{name} cannot give the 32 MiB its LUKS2 header takes: resize2fs estimates that {name} cannot be smaller than {} MiB of its {} MiB, and {name} has too little free room to move what lies in its last 32 MiB without that estimate. {remedy}, then choose Encrypt STATE and DATA in the boot menu again",
        min.div_ceil(MB),
        part / MB,
        name = v.name,
    )
}

/// A new passphrase, twice, by the rules (`luks::new_passphrase_refusal`).
pub(crate) fn new_passphrase(op: &mut Operator) -> Option<Secret> {
    loop {
        let first = op.ask_secret(NEW_PROMPT)?;
        if let Some(why) = luks::new_passphrase_refusal(first.as_bytes()) {
            op.line(&why);
            continue;
        }
        let again = op.ask_secret(AGAIN_PROMPT)?;
        if first != again {
            op.line(DIFFER);
            continue;
        }
        return Some(first);
    }
}

/// The passphrase the volumes already take (an encryption under way, or one
/// finished), once, after `first`, checked against the first volume that
/// holds it (or its leftover).
fn existing_passphrase(steps: &mut dyn Steps, volumes: &[Volume; 2], plans: &[Plan], first: &str, op: &mut Operator) -> Option<Secret> {
    op.line(first);
    loop {
        let typed = op.ask_secret(EXISTING_PROMPT)?;
        let opened = volumes.iter().zip(plans).find_map(|(v, plan)| match plan {
            Plan::PutBack(name) => Some(steps.test_leftover(v, name, &typed)),
            Plan::Resume { leftover: Some(name) } => Some(match steps.test(v, &typed) {
                Ok(Opened::Ok) => Ok(Opened::Ok),
                _ => steps.test_leftover(v, name, &typed),
            }),
            Plan::Resume { leftover: None } | Plan::Finish => Some(steps.test(v, &typed)),
            Plan::Convert { .. } => None,
        });
        match opened {
            Some(Ok(Opened::Ok)) | None => return Some(typed),
            Some(Ok(Opened::WrongPassphrase)) => op.line("That passphrase does not open it. Type it again."),
            Some(Ok(other)) => op.line(&format!("cryptsetup could not try it ({other:?}). Type it again.")),
            Some(Err(e)) => op.line(&format!("cryptsetup could not try it ({e}). Type it again.")),
        }
    }
}

/// An unfinished volume whose own keyslot does not open with the passphrase
/// while the leftover's does: its header was placed and its keyslot area cut
/// short. It is put back from the leftover instead of resumed.
fn settle(steps: &mut dyn Steps, volumes: &[Volume; 2], plans: &mut [Plan], s: &Secret) {
    for (v, plan) in volumes.iter().zip(plans.iter_mut()) {
        if let Plan::Resume { leftover: Some(name) } = plan
            && steps.test(v, s) != Ok(Opened::Ok)
            && steps.test_leftover(v, name, s) == Ok(Opened::Ok)
        {
            *plan = Plan::PutBack(name.clone());
        }
    }
}

/// One volume, from where it stands to its end.
fn take(steps: &mut dyn Steps, v: &Volume, plan: &Plan, shrink: Shrink, s: &Secret, op: &mut Operator) -> Result<(), String> {
    match plan {
        Plan::Convert { stale } => {
            if *stale {
                steps.clear_leftovers(v)?;
            }
            convert(steps, v, shrink, s, op)?;
        }
        Plan::PutBack(name) => {
            op.line(&format!("{}: the placement of its new header was cut; putting it back from the copy on the ESP", v.name));
            steps.restore(v, name)?;
            resume(steps, v, s, op)?;
        }
        Plan::Resume { .. } => resume(steps, v, s, op)?,
        Plan::Finish => {}
    }
    finish(steps, v, s, op)
}

/// e2fsck's exit codes that leave a filesystem clean: 0, 1 (fixed), 2
/// (fixed; a mounted root would reboot).
fn clean(code: i32) -> bool {
    (0..=2).contains(&code)
}

/// `e2fsck -f -p` on a plain volume; exit 4 asks before `-y`.
fn check(steps: &mut dyn Steps, v: &Volume, op: &mut Operator) -> Result<(), String> {
    op.line(&format!("{}: checking its filesystem (e2fsck -f -p)", v.name));
    let mut code = steps.fsck(&v.dev, false)?;
    if code == 4 {
        op.line(&format!("{}: e2fsck left errors it fixes only when told to (exit 4).", v.name));
        if typed_yes(op.ask("Type yes to let it fix them all (e2fsck -f -y): ").as_deref()) {
            code = steps.fsck(&v.dev, true)?;
        }
    }
    if !clean(code) {
        return Err(format!("e2fsck left its filesystem with errors (exit {code})"));
    }
    Ok(())
}

/// A plain volume, checked already: labelled, shrunk, encrypted. The label
/// comes first: from the conversion's first write on, a power cut makes the
/// next start an encryption boot, whose check asks before it repairs (a
/// cut shrink leaves errors that `e2fsck -p` does not fix), and never a
/// normal boot that mounts the volume as it is.
fn convert(steps: &mut dyn Steps, v: &Volume, shrink: Shrink, s: &Secret, op: &mut Operator) -> Result<(), String> {
    steps.set_label(&v.dev, luks::ENCRYPTING_LABEL)?;
    let target = steps.partition_bytes(v)?.saturating_sub(ROOM);
    if steps.fs_bytes(v)? > target {
        op.line(&match shrink {
            Shrink::Checked => format!("{}: shrinking its filesystem by 32 MiB", v.name),
            Shrink::Forced => format!(
                "{}: shrinking its filesystem by 32 MiB, forced: resize2fs's estimate runs high, and its free room was counted",
                v.name
            ),
        });
        steps.shrink(v, target, shrink)?;
    }
    op.line(&format!("{}: encrypting it where it is", v.name));
    steps.init(v, s)?;
    resume(steps, v, s, op)
}

/// To its end; a refused resume is repaired and resumed once more.
fn resume(steps: &mut dyn Steps, v: &Volume, s: &Secret, op: &mut Operator) -> Result<(), String> {
    if let Err(first) = steps.resume(v, s, op) {
        op.line(&format!("{}: the encryption did not go on ({first}); repairing it first", v.name));
        steps.repair(v, s)?;
        steps.resume(v, s, op)?;
    }
    Ok(())
}

/// Opened, checked, filled, its label put back, closed, its leftovers gone.
fn finish(steps: &mut dyn Steps, v: &Volume, s: &Secret, op: &mut Operator) -> Result<(), String> {
    let mapped = steps.open(v, s)?;
    let done = (|| {
        let code = steps.fsck(&mapped, false)?;
        if !clean(code) {
            return Err(format!("e2fsck left the encrypted filesystem with errors (exit {code})"));
        }
        steps.fill(&mapped)?;
        steps.set_label(&mapped, v.name)
    })();
    let closed = steps.close(v);
    done?;
    closed?;
    steps.clear_leftovers(v)?;
    op.line(&format!("{} is encrypted", v.name));
    Ok(())
}

/// The command `passphrase`: refused outside a passphrase boot.
pub fn passphrase_command(op: &mut Operator) -> Outcome {
    if BootStatus::read().map(|s| s.mode) != Some("passphrase".to_string()) {
        return Outcome::Refused("refused: not a passphrase boot (choose \"Change the disk passphrase\" in the boot menu)".into());
    }
    let volumes = match volumes_here() {
        Ok(v) => v,
        Err(e) => return Outcome::Refused(format!("refused: {e}")),
    };
    let mut real = Real { esp: PathBuf::new() };
    passphrase_with(&mut real, &volumes, op)
}

/// The passphrase changed on `volumes`: the new one added where it does not
/// open yet, then the current one removed where it still opens.
pub fn passphrase_with(steps: &mut dyn Steps, volumes: &[Volume; 2], op: &mut Operator) -> Outcome {
    for v in volumes {
        match steps.state(v) {
            Ok(State::Finished) => {}
            Ok(State::Plain { .. }) => return Outcome::Refused("refused: STATE and DATA are not encrypted; nothing was changed".into()),
            Ok(other) => return Outcome::Refused(format!("refused: {} is {other:?}: the encryption is finished first (the boot menu's \"Encrypt STATE and DATA\")", v.name)),
            Err(e) => return Outcome::Failed(format!("{} could not be read: {e}", v.name)),
        }
    }
    let current = loop {
        let Some(typed) = op.ask_secret(CURRENT_PROMPT) else {
            return Outcome::Refused("passphrase: nothing was typed; nothing was changed".into());
        };
        let opens = volumes.iter().any(|v| steps.test(v, &typed) == Ok(Opened::Ok));
        if opens {
            break typed;
        }
        op.line("That passphrase opens neither STATE nor DATA. Type it again.");
    };
    let Some(new) = new_passphrase(op) else {
        return Outcome::Refused("passphrase: nothing was typed; nothing was changed".into());
    };
    if new == current {
        return Outcome::Nothing("The new passphrase is the current one; nothing was changed".into());
    }
    for v in volumes {
        if steps.test(v, &new) == Ok(Opened::Ok) {
            continue;
        }
        if steps.test(v, &current) != Ok(Opened::Ok) {
            return Outcome::Failed(format!("the current passphrase does not open {}, so the new one cannot be added to it; nothing was removed", v.name));
        }
        if let Err(e) = steps.add_key(v, &current, &new) {
            return Outcome::Failed(format!("the new passphrase could not be added to {} ({e}); nothing was removed, and the current passphrase opens both", v.name));
        }
        op.line(&format!("{}: the new passphrase opens it", v.name));
    }
    for v in volumes {
        if steps.test(v, &current) == Ok(Opened::Ok)
            && let Err(e) = steps.remove_key(v, &current)
        {
            return Outcome::Failed(format!(
                "the old passphrase could not be removed from {} ({e}); the new one opens both, and a second run removes the old one",
                v.name
            ));
        }
    }
    op.line("The disk passphrase is changed on STATE and DATA: the old one opens neither.");
    Outcome::Done
}

/// Whether this machine runs on encrypted volumes: STATE is mounted from a
/// LUKS2 crypt mapping.
pub fn this_machine_is_encrypted() -> bool {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    luks::source_of_mount(&mounts, "/embra/state").is_some_and(|source| luks::is_crypt_mapping_in(Path::new("/sys"), &source))
}

/// The file in a slot's root that opens encrypted volumes.
pub const UNLOCKS: &str = "usr/sbin/cryptsetup";

/// The real steps.
struct Real {
    esp: PathBuf,
}

fn dev_arg(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// A cryptsetup call from the running root, in `/run`, the passphrase (or
/// none) on its standard input: how it ended, and its last line of stderr.
fn cryptsetup(args: &[&str], secret: Option<&Secret>, dir: &Path) -> (Opened, String) {
    run_with_input(luks::command(Path::new("/"), dir, args), secret)
}

fn run_with_input(mut cmd: Command, secret: Option<&Secret>) -> (Opened, String) {
    let child = cmd.stdin(if secret.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::null()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (Opened::Failed(None), format!("{} could not be started: {e}", luks::CRYPTSETUP)),
    };
    if let (Some(s), Some(mut stdin)) = (secret, child.stdin.take()) {
        let _ = stdin.write_all(s.as_bytes());
    }
    match child.wait_with_output() {
        Ok(out) => (luks::outcome(out.status.code()), last_line(&out.stderr)),
        Err(e) => (Opened::Failed(None), format!("it could not be waited for: {e}")),
    }
}

fn last_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string()
}

fn ok(ran: (Opened, String), what: &str) -> Result<(), String> {
    match ran {
        (Opened::Ok, _) => Ok(()),
        (outcome, why) => Err(format!("{what}: {why} ({outcome:?})")),
    }
}

/// resize2fs's arguments for a shrink to `bytes`: forced (`-f`, which also
/// skips its own wish for a fresh `e2fsck -f`, run just before) only where
/// the room was counted.
fn shrink_args(dev: &Path, bytes: u64, how: Shrink) -> Vec<String> {
    let force = (how == Shrink::Forced).then(|| "-f".to_string());
    force.into_iter().chain([dev_arg(dev), format!("{}K", bytes / 1024)]).collect()
}

/// A program of e2fsprogs from the running root: its exit code, and its
/// last line of stderr.
fn e2fsprogs(program: &str, args: &[String]) -> Result<(Option<i32>, String), String> {
    let out = luks::tool(program, Path::new("/"), Path::new("/run"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{program} could not be started: {e}"))?;
    let why = if out.stderr.is_empty() { last_line(&out.stdout) } else { last_line(&out.stderr) };
    Ok((out.status.code(), why))
}

impl Real {
    /// `f` with the ESP mounted (read-only or not) and the volume's
    /// directory on it.
    fn on_esp<T>(&self, v: &Volume, read_only: bool, f: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
        let dir = v.esp_dir();
        embra_boot::esp::with_mounted(&self.esp, read_only, |mnt| f(&mnt.join(&dir))).map_err(|e| format!("the ESP could not be mounted: {e}"))?
    }
}

impl Steps for Real {
    fn state(&mut self, v: &Volume) -> Result<State, String> {
        let first = luks::first_bytes(&v.dev).map_err(|e| format!("{}: {e}", v.dev.display()))?;
        Ok(match luks::classify(&first) {
            luks::VolumeKind::Ext4 { errors, encrypting } => State::Plain { errors, encrypting },
            luks::VolumeKind::Luks1 => State::Luks1,
            luks::VolumeKind::Other => State::Other,
            luks::VolumeKind::Luks2 => {
                let out = luks::command(Path::new("/"), Path::new("/run"), &["luksDump", "--dump-json-metadata", &dev_arg(&v.dev)])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .map_err(|e| format!("{} could not be started: {e}", luks::CRYPTSETUP))?;
                if !out.status.success() {
                    State::Unreadable
                } else if luks::dump_says_reencrypting(&String::from_utf8_lossy(&out.stdout)) {
                    State::Unfinished
                } else {
                    State::Finished
                }
            }
        })
    }

    fn partition_bytes(&mut self, v: &Volume) -> Result<u64, String> {
        let name = v.dev.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let sectors = std::fs::read_to_string(Path::new("/sys/class/block").join(&name).join("size")).map_err(|e| format!("{name}'s size: {e}"))?;
        sectors.trim().parse::<u64>().map(|s| s * 512).map_err(|e| format!("{name}'s size: {e}"))
    }

    fn fs_bytes(&mut self, v: &Volume) -> Result<u64, String> {
        let first = luks::first_bytes(&v.dev).map_err(|e| format!("{}: {e}", v.dev.display()))?;
        luks::ext4_bytes(&first).ok_or_else(|| format!("{} holds no ext4 superblock", v.dev.display()))
    }

    fn min_fs_bytes(&mut self, v: &Volume) -> Result<u64, String> {
        let out = luks::tool(luks::RESIZE2FS, Path::new("/"), Path::new("/run"))
            .args(["-P".to_string(), dev_arg(&v.dev)])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{} could not be started: {e}", luks::RESIZE2FS))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let blocks = text
            .lines()
            .find_map(|l| l.split_once("minimum size of the filesystem:").map(|(_, n)| n.trim().to_string()))
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| format!("resize2fs -P said no minimum: {}", last_line(&out.stderr)))?;
        let first = luks::first_bytes(&v.dev).map_err(|e| e.to_string())?;
        let block = 1024u64 << u32::from_le_bytes([first[1048], first[1049], first[1050], first[1051]]).min(6);
        Ok(blocks * block)
    }

    fn forced_fits(&mut self, v: &Volume, bytes: u64) -> Result<bool, String> {
        let out = luks::tool(luks::DUMPE2FS, Path::new("/"), Path::new("/run"))
            .arg(dev_arg(&v.dev))
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{} could not be started: {e}", luks::DUMPE2FS))?;
        if !out.status.success() {
            return Err(format!("dumpe2fs: {}", last_line(&out.stderr)));
        }
        room::forced_fits(&String::from_utf8_lossy(&out.stdout), bytes)
    }

    fn fsck(&mut self, dev: &Path, fix_all: bool) -> Result<i32, String> {
        let flag = if fix_all { "-y" } else { "-p" };
        let (code, why) = e2fsprogs(luks::E2FSCK, &["-f".to_string(), flag.to_string(), dev_arg(dev)])?;
        code.ok_or_else(|| format!("e2fsck ended without an exit code: {why}"))
    }

    fn shrink(&mut self, v: &Volume, bytes: u64, how: Shrink) -> Result<(), String> {
        match e2fsprogs(luks::RESIZE2FS, &shrink_args(&v.dev, bytes, how))? {
            (Some(0), _) => Ok(()),
            (code, why) => Err(format!("resize2fs did not shrink it ({code:?}): {why}")),
        }
    }

    fn set_label(&mut self, dev: &Path, label: &str) -> Result<(), String> {
        match e2fsprogs(luks::E2LABEL, &[dev_arg(dev), label.to_string()])? {
            (Some(0), _) => Ok(()),
            (code, why) => Err(format!("e2label {label} ({code:?}): {why}")),
        }
    }

    fn leftover(&mut self, v: &Volume) -> Result<Option<String>, String> {
        self.on_esp(v, true, |dir| {
            let Ok(entries) = std::fs::read_dir(dir) else { return Ok(None) };
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(LEFTOVER_PREFIX) && n.ends_with(LEFTOVER_SUFFIX))
                .collect();
            names.sort();
            Ok(names.into_iter().next())
        })
    }

    fn leftover_moved(&mut self, v: &Volume, name: &str) -> Result<bool, String> {
        self.on_esp(v, true, |dir| {
            let out = luks::command(Path::new("/"), Path::new("/run"), &["luksDump", "--dump-json-metadata", &dev_arg(&dir.join(name))])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|e| format!("{} could not be started: {e}", luks::CRYPTSETUP))?;
            Ok(out.status.success() && luks::dump_says_reencrypting(&String::from_utf8_lossy(&out.stdout)))
        })
    }

    fn test_leftover(&mut self, v: &Volume, name: &str, s: &Secret) -> Result<Opened, String> {
        self.on_esp(v, true, |dir| {
            let header = dev_arg(&dir.join(name));
            Ok(cryptsetup(&["open", "--test-passphrase", "--header", &header, "--key-file", "-", &dev_arg(&v.dev)], Some(s), Path::new("/run")).0)
        })
    }

    fn restore(&mut self, v: &Volume, name: &str) -> Result<(), String> {
        self.on_esp(v, true, |dir| {
            let header = dev_arg(&dir.join(name));
            ok(cryptsetup(&["luksHeaderRestore", "--header-backup-file", &header, &dev_arg(&v.dev)], None, Path::new("/run")), "the header was not put back")
        })
    }

    fn clear_leftovers(&mut self, v: &Volume) -> Result<(), String> {
        self.on_esp(v, false, |dir| {
            if dir.exists() {
                std::fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            if let Some(parent) = dir.parent() {
                let _ = std::fs::remove_dir(parent);
            }
            Ok(())
        })
    }

    fn init(&mut self, v: &Volume, s: &Secret) -> Result<(), String> {
        let dev = dev_arg(&v.dev);
        self.on_esp(v, false, |dir| {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            ok(
                cryptsetup(
                    &["reencrypt", "--encrypt", "--init-only", "--type", "luks2", "--sector-size", "512", "--reduce-device-size", "32m", "--key-file", "-", &dev],
                    Some(s),
                    dir,
                ),
                "cryptsetup did not start the encryption",
            )
        })
    }

    fn resume(&mut self, v: &Volume, s: &Secret, op: &mut Operator) -> Result<(), String> {
        let dev = dev_arg(&v.dev);
        let mut child = luks::command(Path::new("/"), Path::new("/run"), &["reencrypt", "--resume-only", "--key-file", "-", "--progress-json", "--progress-frequency", "10", &dev])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{} could not be started: {e}", luks::CRYPTSETUP))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(s.as_bytes());
        }
        if let Some(stdout) = child.stdout.take() {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(said) = progress_line(v.name, &line) {
                    op.line(&said);
                }
            }
        }
        let out = child.wait_with_output().map_err(|e| format!("cryptsetup could not be waited for: {e}"))?;
        ok((luks::outcome(out.status.code()), last_line(&out.stderr)), "the encryption stopped")
    }

    fn repair(&mut self, v: &Volume, s: &Secret) -> Result<(), String> {
        ok(cryptsetup(&["repair", "--key-file", "-", &dev_arg(&v.dev)], Some(s), Path::new("/run")), "cryptsetup did not repair it")
    }

    fn test(&mut self, v: &Volume, s: &Secret) -> Result<Opened, String> {
        Ok(cryptsetup(&["open", "--test-passphrase", "--key-file", "-", &dev_arg(&v.dev)], Some(s), Path::new("/run")).0)
    }

    fn open(&mut self, v: &Volume, s: &Secret) -> Result<PathBuf, String> {
        ok(cryptsetup(&["open", "--type", "luks2", "--disable-keyring", "--key-file", "-", &dev_arg(&v.dev), v.mapping], Some(s), Path::new("/run")), "it was not opened")?;
        Ok(Path::new("/dev/mapper").join(v.mapping))
    }

    fn fill(&mut self, mapped: &Path) -> Result<(), String> {
        match e2fsprogs(luks::RESIZE2FS, &[dev_arg(mapped)])? {
            (Some(0), _) => Ok(()),
            (code, why) => Err(format!("resize2fs did not fill it ({code:?}): {why}")),
        }
    }

    fn close(&mut self, v: &Volume) -> Result<(), String> {
        ok(cryptsetup(&["close", v.mapping], None, Path::new("/run")), "it was not closed")
    }

    fn add_key(&mut self, v: &Volume, current: &Secret, new: &Secret) -> Result<(), String> {
        // The current passphrase on standard input, the new one on a pipe
        // the child reads as fd 3 (C0, item 6): neither is an argument.
        let (read, mut write) = std::io::pipe().map_err(|e| format!("a pipe: {e}"))?;
        let mut cmd = luks::command(Path::new("/"), Path::new("/run"), &["luksAddKey", "--key-file", "-", "--new-keyfile", "/proc/self/fd/3", &dev_arg(&v.dev)]);
        let read_fd = std::os::fd::OwnedFd::from(read);
        let raw = std::os::fd::AsRawFd::as_raw_fd(&read_fd);
        // SAFETY: dup2 and fcntl in the child before exec, on a descriptor
        // that is open there; async-signal-safe, no allocation. A pipe is
        // made close-on-exec: dup2 clears that on fd 3, and where the read
        // end is fd 3 already it is cleared by hand.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                let rc = if raw == 3 { libc::fcntl(3, libc::F_SETFD, 0) } else { libc::dup2(raw, 3) };
                if rc < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let feeder = {
            let new = new.as_bytes().to_vec();
            std::thread::spawn(move || {
                let mut new = new;
                let _ = write.write_all(&new);
                new.iter_mut().for_each(|b| *b = 0);
            })
        };
        let ran = run_with_input(cmd, Some(current));
        drop(read_fd);
        let _ = feeder.join();
        ok(ran, "luksAddKey")
    }

    fn remove_key(&mut self, v: &Volume, s: &Secret) -> Result<(), String> {
        ok(cryptsetup(&["luksRemoveKey", "--key-file", "-", &dev_arg(&v.dev)], Some(s), Path::new("/run")), "luksRemoveKey")
    }

    fn other_slot(&mut self) -> Option<(String, bool)> {
        let booted = BootStatus::read()?.slot?;
        let other = booted.other();
        let dev = partitions::find_partition_beside_root(other.partition_name())?;
        let release = crate::slot::release_of(other, &dev).ok()??;
        let missing = crate::slot::missing_files(other, &dev, &[UNLOCKS.to_string()]).unwrap_or_else(|_| vec![UNLOCKS.to_string()]);
        Some((format!("{} ({})", release.version, release.build_id), missing.is_empty()))
    }
}

/// A progress line of cryptsetup's (`--progress-json`) as a line for the
/// consoles: the volume, the share done and the bytes.
fn progress_line(name: &str, json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let field = |k: &str| value.get(k)?.as_str()?.parse::<u64>().ok();
    let (done, size) = (field("device_bytes")?, field("device_size")?);
    if size == 0 {
        return None;
    }
    const GIB: f64 = (1u64 << 30) as f64;
    Some(format!("{name}: {}% encrypted ({:.1} of {:.1} GiB)", done * 100 / size, done as f64 / GIB, size as f64 / GIB))
}

#[cfg(test)]
mod tests;
