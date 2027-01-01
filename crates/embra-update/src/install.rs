//! `install`: embraOS onto a local disk from the installation medium, or
//! into the installation the disk already holds.
//!
//! A clean install gives the disk the layout's five partitions with DATA to
//! its end (sgdisk), the ESP formatted and filled from the medium's tree with
//! a fresh grubenv that makes slot A active, rootfs_a streamed from the
//! medium's squashfs and verified like a release (`slot::write_image`), STATE
//! and DATA formatted. The phases run in order and stop at the first failure,
//! after which the disk holds no bootable system and the installer says so.
//! The operator is asked twice, the disk's number and then its name, unless
//! `--yes --disk`.
//!
//! Before the disks are listed the installer shows what the OS is licensed
//! under and asks (`license_question`): `accept` goes on, `license` shows
//! the whole text a screen at a time and asks again, and any other answer,
//! or none, ends the run with nothing changed. An upgrade in place is asked
//! the same: the medium may carry a later text than the installation's. An
//! unattended run asks nothing and needs the acceptance on its command line
//! (`--accept-license`, from `embra.license=accept` on the kernel line).
//! The installer keeps no record of an acceptance: an upgrade writes
//! nothing to STATE.
//!
//! A clean install asks, once its plan is known and before anything is
//! written, whether STATE and DATA are encrypted (`encryption_choice`):
//! LUKS2 under one disk passphrase, asked twice, with ext4 made inside each
//! opened volume. An unattended run encrypts with `--passphrase-file`'s
//! passphrase and otherwise installs unencrypted, and says so: a passphrase
//! on the kernel line would be readable in /proc/cmdline. An upgrade in
//! place of an encrypted installation asks for no passphrase: it writes
//! neither volume, and DATA's engine, which it cannot read there, is the
//! installed release's.
//!
//! An upgrade in place leaves the partitions, STATE and DATA as they are: the
//! medium's squashfs goes into the slot that is not the default, the ESP's
//! loader and `grub.cfg` are replaced with the medium's while `grubenv`
//! stays, and the slot is staged there as an OS update stages one, so the
//! next boot is a trial with the snapshot and the fallback an update has.
//! The installer reads what the chosen disk holds before it asks anything
//! (`probe`), offers the upgrade beside the clean install when the
//! installation can take the medium's release (`offer`), and writes nothing
//! before an answer. `--upgrade` asks for the upgrade outright and never
//! becomes a clean install.

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use embra_boot::console::Secret;
use embra_boot::media::InstallManifest;
use embra_boot::{BootState, BootStatus, GrubEnv, Release, Slot, SlotStatus, disks, esp, layout, luks, partitions, slot::PARTITION_NAMES};

use crate::Outcome;
use crate::console::Operator;
use crate::manifest::{self, Verdict};

/// The phases, in the order they run; the real steps touch the disk, the
/// tests record them.
pub trait Steps {
    fn zap(&mut self, disk: &str) -> Result<(), String>;
    fn partition(&mut self, disk: &str) -> Result<(), String>;
    fn format_esp(&mut self, part: &str) -> Result<(), String>;
    /// An upgrade: the medium's rootfs, its first block read, and `part`
    /// opened for the `write_rootfs` that follows, `part` by the installer
    /// alone, before anything on the disk changes.
    fn hold_rootfs(&mut self, part: &str) -> Result<(), String>;
    /// The medium's rootfs into `part`, verified; `name` is the partition's
    /// GPT name, for the lines that say how far it is.
    fn write_rootfs(&mut self, part: &str, name: &str, op: &mut Operator) -> Result<(), String>;
    fn format_ext4(&mut self, part: &str, label: &str) -> Result<(), String>;
    /// An encrypted install: `part` made a LUKS2 volume under the passphrase.
    fn luks_format(&mut self, part: &str, s: &Secret) -> Result<(), String>;
    /// Opened as `mapping`: the mapping's device.
    fn luks_open(&mut self, part: &str, mapping: &str, s: &Secret) -> Result<String, String>;
    fn luks_close(&mut self, mapping: &str) -> Result<(), String>;
    fn boot_files(&mut self, part: &str) -> Result<(), String>;
    /// The disk read back; with `encrypted`, both volumes' headers too.
    fn verify(&mut self, disk: &str, rootfs_part: &str, esp_part: &str, encrypted: bool) -> Result<String, String>;
    /// An upgrade: the ESP's loader and `grub.cfg` replaced with the
    /// medium's; `grubenv` stays.
    fn refresh_boot_files(&mut self, part: &str) -> Result<(), String>;
    /// An upgrade: what the ESP's `grubenv` says of `slot` cleared, and the
    /// other slot the default, before `slot` is written over.
    fn clear_marks(&mut self, esp_part: &str, slot: Slot) -> Result<(), String>;
    /// An upgrade: `slot` staged in the ESP's `grubenv`; the line that says so.
    fn stage(&mut self, esp_part: &str, slot: Slot) -> Result<String, String>;
    /// An upgrade: the slot, the boot state and the boot files, read back.
    fn verify_upgrade(&mut self, slot: Slot, rootfs_part: &str, esp_part: &str) -> Result<String, String>;
}

/// The phases on `disk`, each announced; `Err` names the phase and its
/// reason. With a passphrase, STATE and DATA are LUKS2 volumes, each
/// formatted, opened, given its ext4 and closed.
pub fn run_phases(steps: &mut dyn Steps, disk: &str, encrypt: Option<&Secret>, op: &mut Operator) -> Result<String, String> {
    let dev = |n: u32| format!("/dev/{}", layout::partition_dev(disk, n));
    let [esp, rootfs_a, _rootfs_b, state, data] = [dev(1), dev(2), dev(3), dev(4), dev(5)];
    let starts = layout::planned_starts_mib();
    op.line(&format!(
        "partition table: esp {} MiB, rootfs_a {} MiB, rootfs_b {} MiB, state {} MiB, data the rest (from {} MiB)",
        layout::ESP_MIB, layout::SLOT_MIB, layout::SLOT_MIB, layout::STATE_MIB, starts[4]
    ));
    steps.zap(disk).map_err(|e| format!("zap: {e}"))?;
    steps.partition(disk).map_err(|e| format!("partition table: {e}"))?;
    op.line(&format!("esp: FAT16, label ESP ({esp})"));
    steps.format_esp(&esp).map_err(|e| format!("esp: {e}"))?;
    op.line(&format!("rootfs_a: the medium's rootfs → {rootfs_a}"));
    steps.write_rootfs(&rootfs_a, "rootfs_a", op).map_err(|e| format!("rootfs_a: {e}"))?;
    for (part, name, label, mapping) in [(&state, "state", "STATE", luks::STATE_MAPPING), (&data, "data", "DATA", luks::DATA_MAPPING)] {
        match encrypt {
            None => {
                op.line(&format!("{name}: ext4, label {label} ({part})"));
                steps.format_ext4(part, label).map_err(|e| format!("{name}: {e}"))?;
            }
            Some(s) => {
                op.line(&format!("{name}: LUKS2 under the disk passphrase, ext4 inside, label {label} ({part})"));
                steps.luks_format(part, s).map_err(|e| format!("{name}: {e}"))?;
                let mapped = steps.luks_open(part, mapping, s).map_err(|e| format!("{name}: {e}"))?;
                let made = steps.format_ext4(&mapped, label);
                let closed = steps.luks_close(mapping);
                made.map_err(|e| format!("{name}: {e}"))?;
                closed.map_err(|e| format!("{name}: {e}"))?;
            }
        }
    }
    op.line(&format!("boot files: GRUB's loader, grub.cfg, grubenv (slot A active) in EFI/BOOT → {esp}"));
    steps.boot_files(&esp).map_err(|e| format!("boot files: {e}"))?;
    let summary = steps.verify(disk, &rootfs_a, &esp, encrypt.is_some()).map_err(|e| format!("verify: {e}"))?;
    op.line(&format!("verify: {summary}"));
    Ok(summary)
}

/// A slot's letter as the installer says it (`A`, `B`).
fn up(slot: Slot) -> char {
    slot.letter().to_ascii_uppercase()
}

/// A slot's place in a pair held as `[slot A, slot B]`.
fn index(slot: Slot) -> usize {
    match slot {
        Slot::A => 0,
        Slot::B => 1,
    }
}

/// A slot's partition number in the layout: rootfs_a is the second
/// partition, rootfs_b the third.
fn slot_partition_number(slot: Slot) -> u32 {
    index(slot) as u32 + 2
}

/// The upgrade's phases on `disk`: `target`'s partition and the medium's
/// image taken hold of, what GRUB's block says of the slot cleared, the
/// image into the partition, the boot files, the staging, the read-back.
/// Nothing touches the partition table, STATE or DATA. `Err` names the
/// phase and its reason and, up to the staging, what the slot is left as.
pub fn run_upgrade_phases(steps: &mut dyn Steps, disk: &str, target: Slot, op: &mut Operator) -> Result<String, String> {
    let active = target.other();
    let dev = |n: u32| format!("/dev/{}", layout::partition_dev(disk, n));
    let esp = dev(1);
    let rootfs = dev(slot_partition_number(target));
    let name = target.partition_name();
    let (t, a) = (up(target), up(active));
    steps.hold_rootfs(&rootfs).map_err(|e| format!("{name}: {e}; nothing was changed"))?;
    steps.clear_marks(&esp, target).map_err(|e| format!("grubenv: {e}; slot {t} is as it was"))?;
    op.line(&format!("{name}: the medium's rootfs → {rootfs}"));
    steps
        .write_rootfs(&rootfs, name, op)
        .map_err(|e| format!("{name}: {e}; slot {t} is not staged and the disk boots slot {a} as before"))?;
    op.line(&format!("boot files: GRUB's loader and grub.cfg from the medium → {esp}; grubenv stays"));
    steps
        .refresh_boot_files(&esp)
        .map_err(|e| format!("boot files: {e}; slot {t} is written and verified but not staged"))?;
    let staged = steps
        .stage(&esp, target)
        .map_err(|e| format!("grubenv: {e}; slot {t} is written and verified but not staged, and the disk boots slot {a} as before"))?;
    op.line(&format!("staged: {staged}"));
    let summary = steps.verify_upgrade(target, &rootfs, &esp).map_err(|e| format!("verify: {e}"))?;
    op.line(&format!("verify: {summary}"));
    Ok(summary)
}

/// The mount source of `mountpoint` in `/proc/mounts` text (`/dev/sr0`).
pub fn mount_source(mounts: &str, mountpoint: &str) -> Option<String> {
    mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let src = f.next()?;
            let mnt = f.next()?;
            (mnt == mountpoint).then(|| src.to_string())
        })
        .next_back()
}

/// The disk chosen: `wanted` (`--disk`) must be offered, else the operator
/// picks a number from the list. `Err` is the refusal. Nothing is confirmed
/// here: what the disk holds decides what is asked next (`plan`).
pub fn pick_disk(disks: &[disks::Disk], wanted: Option<&str>, yes: bool, op: &mut Operator) -> Result<disks::Disk, Outcome> {
    let offered: Vec<&disks::Disk> = disks.iter().filter(|d| d.offered()).collect();
    if let Some(name) = wanted {
        return match disks.iter().find(|d| d.name == name) {
            Some(d) if d.offered() => Ok(d.clone()),
            Some(d) => Err(Outcome::Refused(format!("refused: {name} is not a target: {}", d.excluded.clone().unwrap_or_default()))),
            None => Err(Outcome::Refused(format!("refused: no disk named {name}"))),
        };
    }
    if yes {
        return Err(Outcome::Refused("refused: --yes needs --disk <name>; without it the installer asks".into()));
    }
    op.line("Disks:");
    let mut numbered: Vec<&disks::Disk> = Vec::new();
    for d in disks {
        match &d.excluded {
            None => {
                numbered.push(d);
                op.line(&format!("  [{}] {:<10} {:>10}  {}  {}", numbered.len(), d.name, d.size_text(), d.model, d.bus));
            }
            Some(why) => op.line(&format!("      {:<10} {:>10}  {}", d.name, d.size_text(), why)),
        }
    }
    if offered.is_empty() {
        return Err(Outcome::Refused("refused: no disk to install on".into()));
    }
    let Some(first) = op.ask(&format!("Install to which disk? [1-{}, q = reboot without installing]: ", numbered.len())) else {
        return Err(Outcome::Refused("install: nobody answered; nothing was changed".into()));
    };
    let Some(idx) = first.trim().parse::<usize>().ok().filter(|n| (1..=numbered.len()).contains(n)) else {
        return Err(Outcome::Refused("install: nothing chosen; nothing was changed".into()));
    };
    Ok(numbered[idx - 1].clone())
}

/// The clean install's confirmation: the disk's name, typed.
pub fn confirm_erase(disk: &disks::Disk, op: &mut Operator) -> Result<(), Outcome> {
    let Some(second) = op.ask(&format!(
        "Everything on {} ({}, {}) is erased. Type its name ({}) to confirm: ",
        disk.name, disk.size_text(), disk.model, disk.name
    )) else {
        return Err(Outcome::Refused("install: nobody confirmed; nothing was changed".into()));
    };
    if second.trim() != disk.name {
        return Err(Outcome::Refused("install: not confirmed; nothing was changed".into()));
    }
    Ok(())
}

/// What the command line asks for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wanted<'a> {
    /// `--disk <name>`.
    pub disk: Option<&'a str>,
    /// `--yes`: nothing is asked.
    pub yes: bool,
    /// `--upgrade`: the installation the disk holds is upgraded in place, or
    /// the run is refused; never a clean install.
    pub upgrade: bool,
    /// `--allow-downgrade`: an upgrade in place may write an older release.
    pub allow_downgrade: bool,
    /// `--accept-license`: the licence is accepted on the command line
    /// (`embra.license=accept` on the kernel line). An unattended run needs
    /// it; with it nothing is asked about the licence.
    pub accept_license: bool,
    /// `--passphrase-file <path>`: an unattended clean install encrypts
    /// STATE and DATA with the passphrase on the file's first line.
    pub passphrase_file: Option<&'a str>,
}

/// What a clean install says before it asks whether to encrypt.
pub const ENCRYPT_QUESTION: &str = "Disk encryption: STATE and DATA can be LUKS2 volumes under one disk passphrase. Every start of this machine then asks for it at its display or its serial line, after an update's restart and after a power cut too, and a forgotten passphrase loses what they hold. The boot menu's \"Encrypt STATE and DATA\" encrypts them later as well.";
/// What an unattended clean install without a passphrase file says.
pub const UNATTENDED_PLAIN: &str = "Unattended: STATE and DATA are not encrypted (a passphrase on the kernel line would be readable in /proc/cmdline); \"Encrypt STATE and DATA\" in the boot menu encrypts them later.";

/// Whether a clean install encrypts STATE and DATA, and under which
/// passphrase: asked once the plan is a clean install and before anything
/// is written. `--yes` asks nothing: the passphrase file's, or unencrypted.
pub fn encryption_choice(wanted: Wanted<'_>, op: &mut Operator) -> Result<Option<Secret>, Outcome> {
    if wanted.yes {
        let Some(path) = wanted.passphrase_file else {
            op.line(UNATTENDED_PLAIN);
            return Ok(None);
        };
        let mut bytes = std::fs::read(path).map_err(|e| Outcome::Refused(format!("refused: the passphrase file {path}: {e}; nothing was changed")))?;
        let first_line = bytes.split(|b| *b == b'\n').next().unwrap_or(&[]).to_vec();
        bytes.iter_mut().for_each(|b| *b = 0);
        let secret = Secret::from_line(&first_line);
        let secret = secret.ok_or_else(|| Outcome::Refused("refused: the passphrase file's first line is longer than 512 bytes; nothing was changed".into()))?;
        if let Some(why) = luks::new_passphrase_refusal(secret.as_bytes()) {
            return Err(Outcome::Refused(format!("refused: the passphrase file's passphrase: {why} Nothing was changed")));
        }
        op.line("STATE and DATA are encrypted under the passphrase of the passphrase file");
        return Ok(Some(secret));
    }
    op.line(ENCRYPT_QUESTION);
    match op.ask("Encrypt STATE and DATA? [y/n, q = reboot without installing]: ").as_deref().map(str::trim) {
        Some("y" | "Y" | "yes") => {}
        Some("n" | "N" | "no") => return Ok(None),
        _ => return Err(Outcome::Refused("install: nothing chosen; nothing was changed".into())),
    }
    crate::encrypt::new_passphrase(op).map(Some).ok_or_else(|| Outcome::Refused("install: no passphrase was typed; nothing was changed".into()))
}

/// What the installer shows before it asks about the licence. The wording
/// is the operator's licence review's (2026-11-26) and is used as written:
/// changed there first, and here as it is given. `{version}` is where the
/// text's version line goes, and the last paragraph is the question.
const LICENSE_NOTICE: &str = "\
embraOS is licensed, not sold, under the embraOS Proprietary License,
{version}. It is for personal and academic
non-commercial use; commercial use needs a separate license.

Installing erases the disk you choose. embraOS is experimental and is
provided as is, without warranty. By accepting you take on the risks of
running it on this machine, and you release Ward Software Defined Systems
LLC from claims, as Sections 7 to 12 of the license describe.

Type \"license\" to read the full text, \"accept\" to accept it and go on,
or q to reboot without installing:";

/// How many lines of the licence a screen shows at a time: under the 24
/// rows of a serial terminal, with the line that asks for more.
const LICENSE_PAGE: usize = 20;
const _: () = assert!(LICENSE_PAGE + 1 < 24, "a screen of the licence and its prompt fit a serial terminal's 24 rows");

/// The licence's text a screen at a time: Enter shows the next, `q` or no
/// answer stops the reading.
fn show_license(text: &str, op: &mut Operator) {
    let lines: Vec<&str> = text.lines().collect();
    let mut shown = 0;
    while shown < lines.len() {
        let end = (shown + LICENSE_PAGE).min(lines.len());
        for line in &lines[shown..end] {
            op.line(line);
        }
        shown = end;
        if shown == lines.len() {
            break;
        }
        match op.ask(&format!("-- line {shown} of {}; Enter for more, q to stop reading: ", lines.len())) {
            Some(answer) if !answer.trim().eq_ignore_ascii_case("q") => {}
            _ => break,
        }
    }
    op.line("");
}

/// The licence, before a disk is listed or anything is written. `text` is
/// the licence in the medium's root filesystem
/// (`embra_boot::license::PATH`), which the image build holds to the
/// repository's `LICENSE` byte for byte. `Err` is the refusal, and nothing
/// was changed.
///
/// An operator at the console is shown the notice and asked: `accept` goes
/// on, `license` shows the whole text and asks again, any other answer or
/// none refuses. An unattended run (`--yes`) asks nothing: it needs
/// `--accept-license`, and is refused without it. With `--accept-license`
/// nothing is asked of an attended run either: whoever wrote the command
/// line accepted there.
pub fn license_question(text: std::io::Result<String>, wanted: Wanted<'_>, op: &mut Operator) -> Result<(), Outcome> {
    let missing = |why: String| {
        Outcome::Refused(format!("refused: the license text of this medium cannot be shown ({why}: {}); nothing was changed", embra_boot::license::PATH))
    };
    let text = text.map_err(|e| missing(e.to_string()))?;
    let Some(version) = embra_boot::license::version_line(&text) else {
        return Err(missing("it is not the embraOS license's text".to_string()));
    };
    if wanted.accept_license {
        op.line(&format!("The embraOS Proprietary License, {version}, is accepted on the command line (embra.license=accept)."));
        return Ok(());
    }
    if wanted.yes {
        return Err(Outcome::Refused(
            "refused: an unattended install or upgrade needs embra.license=accept on the kernel line (--accept-license): the license is the file LICENSE on the medium; nothing was changed".into(),
        ));
    }
    let notice = LICENSE_NOTICE.replace("{version}", version);
    // The notice's last line is the question's own.
    let (said, question) = notice.rsplit_once('\n').unwrap_or(("", notice.as_str()));
    loop {
        for line in said.lines() {
            op.line(line);
        }
        let Some(answer) = op.ask(&format!("{question} ")) else {
            return Err(Outcome::Refused("install: nobody answered the license question; nothing was changed".into()));
        };
        match answer.trim().to_ascii_lowercase().as_str() {
            "accept" => return Ok(()),
            "license" | "licence" => show_license(&text, op),
            _ => return Err(Outcome::Refused("install: the license was not accepted; nothing was changed".into())),
        }
    }
}

/// What the chosen disk holds, read before anything is asked or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Not the layout's five partitions by name: no installation.
    Nothing,
    /// The layout is there and the boot state on its ESP cannot be read.
    Unreadable(String),
    Installed(Box<Installed>),
}

/// An installation: the boot state, what each slot holds and how large its
/// partition is, the database's engine, and what the default slot lacks of
/// the files the medium's boot menu reads from a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub state: BootState,
    /// What slot A and slot B hold.
    pub releases: [Option<Release>; 2],
    /// The size of slot A's and of slot B's partition.
    pub slot_bytes: [u64; 2],
    /// DATA's engine marker, when DATA has one.
    pub data_engine: Option<String>,
    /// The files the medium's boot menu reads from a slot that the default
    /// slot does not hold; `Err` when the menu could not be read for them.
    pub fallback_lacks: Result<Vec<String>, String>,
    /// STATE and DATA are LUKS2 volumes (their first bytes say so).
    pub encrypted: bool,
    /// Why DATA has no room for the snapshot that the first boot of a new
    /// release takes. None where it has, and where it was not to be told: an
    /// encrypted volume is not opened for the look, and a partition that did
    /// not mount says nothing of its room.
    pub no_room: Option<String>,
}

impl Installed {
    /// The slot GRUB boots by default; the fallback of an upgrade.
    pub fn active(&self) -> Slot {
        self.state.slot_active
    }

    /// The slot an upgrade writes: the one that is not the default.
    pub fn target(&self) -> Slot {
        self.active().other()
    }

    fn release(&self, slot: Slot) -> Option<&Release> {
        self.releases[index(slot)].as_ref()
    }

    /// What the disk holds, in one line.
    pub fn describe(&self, disk: &str) -> String {
        let slot_text = |slot: Slot| {
            let mut text = match self.release(slot) {
                Some(r) => format!("slot {} holds {} (build {}, {})", up(slot), r.version, r.build_id, r.engine),
                None => format!("slot {} holds no release", up(slot)),
            };
            if slot == self.active() {
                text.push_str(", the default");
            }
            if self.state.slot_try == Some(slot) {
                text.push_str(&format!(", staged with {} tries left", self.state.tries_left));
            } else if self.state.status_of(slot) == SlotStatus::Failed {
                text.push_str(", its trial failed");
            }
            text
        };
        let encrypted = if self.encrypted { " STATE and DATA are encrypted: an upgrade asks for no passphrase, and DATA's engine is the installed release's." } else { "" };
        format!("{disk} holds an embraOS installation: {}; {}.{encrypted}", slot_text(Slot::A), slot_text(Slot::B))
    }
}

/// What an upgrade in place would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The medium's version is above the installed one.
    Newer,
    /// The same version, another build.
    OtherBuild,
    /// An older version, allowed by `--allow-downgrade`.
    Downgrade,
}

/// Whether the installation can take the medium's release in place, and as
/// what. `Err` is the reason it cannot, a clause that completes "an upgrade
/// in place is not offered: ". The checks are the OS update's (`update.rs`):
/// the architecture, the engine of the data over the release's, the slot's
/// size, the version, and last the room for the trial's snapshot, which the
/// operator can make; and one of the installer's own, since it replaces the
/// boot menu: the default slot, the fallback, holds every file the medium's
/// menu reads from a slot.
pub fn offer(inst: &Installed, m: &InstallManifest, allow_downgrade: bool) -> Result<Kind, String> {
    let (active, target) = (inst.active(), inst.target());
    let Some(installed) = inst.release(active) else {
        return Err(format!("slot {}, the default, holds no release to upgrade from", up(active)));
    };
    if let Some(staged) = inst.release(target)
        && inst.state.slot_try == Some(target)
        && staged.version == m.version
        && staged.build_id == m.build_id
    {
        return Err(format!(
            "slot {} already holds this build ({}, {}), staged and not confirmed yet",
            up(target),
            staged.version,
            staged.build_id
        ));
    }
    if m.arch != installed.arch {
        return Err(format!("the medium is {} and the installed OS {}", m.arch, installed.arch));
    }
    let engine = inst.data_engine.as_deref().unwrap_or(installed.engine.as_str());
    if m.engine != engine {
        return Err(format!("the medium is built for the {} engine and the disk's database is {engine}", m.engine));
    }
    let room = inst.slot_bytes[index(target)];
    if m.rootfs_size > room {
        return Err(format!(
            "the medium's image is {} bytes and slot {} is {room}: this disk's slots are too small for it",
            m.rootfs_size,
            up(target)
        ));
    }
    match &inst.fallback_lacks {
        Err(why) => return Err(format!("the medium's boot menu cannot be read for the files it takes from a slot ({why})")),
        Ok(lacks) if !lacks.is_empty() => {
            return Err(format!(
                "slot {} has no {}, which the boot menu this medium installs reads from a slot: the menu could not boot it as the fallback",
                up(active),
                lacks.join(", ")
            ));
        }
        Ok(_) => {}
    }
    let kind = match manifest::version_verdict(&m.version, &m.build_id, &installed.version, &installed.build_id) {
        Verdict::Newer => Kind::Newer,
        Verdict::SameVersionOtherBuild => Kind::OtherBuild,
        Verdict::Older if allow_downgrade => Kind::Downgrade,
        Verdict::Older => {
            return Err(format!(
                "the medium's {} is older than slot {}'s {}, and an older OS halts on a newer knowledge-graph schema (embra.downgrade=1 on the installer's kernel line allows it)",
                m.version,
                up(active),
                installed.version
            ));
        }
        Verdict::SameBuild => return Err(format!("slot {} already holds this build ({}, {})", up(active), installed.version, installed.build_id)),
        Verdict::Mismatch(why) => return Err(why),
    };
    match &inst.no_room {
        Some(why) => Err(why.clone()),
        None => Ok(kind),
    }
}

/// What the installer does with the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Everything on the disk is replaced.
    Clean,
    /// The medium's OS into `target`, staged; STATE and DATA stay.
    Upgrade { target: Slot },
}

/// The medium's release against the default slot's, as the menu and the
/// confirmation say it.
fn kind_sentence(kind: Kind, installed: &Release, active: Slot) -> String {
    match kind {
        Kind::Newer => format!("newer than slot {}'s {}", up(active), installed.version),
        Kind::OtherBuild => format!("the same version as slot {}'s, another build (slot {} holds {})", up(active), up(active), installed.build_id),
        Kind::Downgrade => format!("older than slot {}'s {} (embra.downgrade=1 allows it)", up(active), installed.version),
    }
}

/// The upgrade's confirmation: what is written where, and what goes.
fn confirm_upgrade(disk: &disks::Disk, inst: &Installed, m: &InstallManifest, kind: Kind, op: &mut Operator) -> Result<(), Outcome> {
    let (active, target) = (inst.active(), inst.target());
    let note = match kind {
        Kind::Newer => String::new(),
        Kind::OtherBuild => format!("It is the same version as slot {}'s, another build. ", up(active)),
        Kind::Downgrade => format!(
            "It is older than slot {}'s {}: an older OS halts on a newer knowledge-graph schema, and the snapshot the trial boot takes is the way back. ",
            up(active),
            inst.release(active).map(|r| r.version.as_str()).unwrap_or("release")
        ),
    };
    let goes = match inst.release(target) {
        Some(r) => format!("{}, build {}", r.version, r.build_id),
        None => "no release".to_string(),
    };
    let answer = op.ask(&format!(
        "Write {} (build {}) into slot {} of {}? {note}Slot {}'s content ({goes}) is gone from the first byte; slot {} stays as the fallback. [y/N] ",
        m.version,
        m.build_id,
        up(target),
        disk.name,
        up(target),
        up(active)
    ));
    if crate::console::confirmed(answer.as_deref()) {
        Ok(())
    } else {
        Err(Outcome::Refused("install: the upgrade was not confirmed; nothing was changed".into()))
    }
}

/// A disk under the layout's size that holds an installation is a target
/// still: the upgrade in place writes one of its slots and nothing else, and
/// `plan` offers it nothing more. A disk excluded for anything but its size
/// (the medium's, a mounted one) stays out.
fn offer_small_installations(found: &mut [disks::Disk], holds_an_installation: impl Fn(&str) -> bool) {
    for d in found.iter_mut().filter(|d| d.too_small) {
        if holds_an_installation(&d.name) {
            d.excluded = None;
        }
    }
}

/// Whether `disk` takes a clean install: the layout's smallest disk. A
/// smaller disk that holds an installation is still upgraded in place,
/// which writes one of its own slots and nothing else.
fn takes_a_clean_install(disk: &disks::Disk) -> bool {
    disk.bytes >= layout::MIN_DISK_MIB * layout::MIB
}

/// Why `disk` takes no clean install.
fn too_small_for_a_clean_install(disk: &disks::Disk) -> String {
    format!("{} is {}, and a clean install needs at least {} MiB", disk.name, disk.size_text(), layout::MIN_DISK_MIB)
}

/// What to do with `disk`, from what it holds and what was asked: the
/// questions are put here and nothing is written. A disk without an
/// installation gets the clean install and its confirmation. One with an
/// installation is described; when it can take the medium's release in place
/// the operator chooses between the upgrade and the clean install, with no
/// default, and confirms the one chosen; when it cannot, the reason is said
/// and the clean install's confirmation follows. `--upgrade` is the upgrade
/// or a refusal; `--yes` without it is the clean install it always was. A
/// disk smaller than the layout is offered the upgrade alone, and says why.
pub fn plan(disk: &disks::Disk, found: &Found, m: &InstallManifest, wanted: Wanted<'_>, op: &mut Operator) -> Result<Plan, Outcome> {
    let clean_fits = takes_a_clean_install(disk);
    let inst = match found {
        Found::Installed(inst) => inst,
        other => {
            if let Found::Unreadable(why) = other {
                op.line(&format!("{} carries the embraOS partitions, but its boot state cannot be read: {why}", disk.name));
            }
            if wanted.upgrade {
                let why = match other {
                    Found::Unreadable(_) => "its boot state cannot be read",
                    _ => "it holds no embraOS installation",
                };
                return Err(Outcome::Refused(format!("refused: {} is not upgraded in place: {why}; nothing was changed", disk.name)));
            }
            if !clean_fits {
                return Err(Outcome::Refused(format!("refused: {}; nothing was changed", too_small_for_a_clean_install(disk))));
            }
            if !wanted.yes {
                confirm_erase(disk, op)?;
            }
            return Ok(Plan::Clean);
        }
    };
    op.line(&inst.describe(&disk.name));
    let (active, target) = (inst.active(), inst.target());
    let offered = offer(inst, m, wanted.allow_downgrade);
    let medium_line = |kind: Kind| match inst.release(active) {
        Some(installed) => format!("The medium carries {} (build {}): {}.", m.version, m.build_id, kind_sentence(kind, installed, active)),
        None => format!("The medium carries {} (build {}).", m.version, m.build_id),
    };
    if wanted.upgrade {
        let kind = offered.map_err(|why| Outcome::Refused(format!("refused: {} is not upgraded in place: {why}; nothing was changed", disk.name)))?;
        op.line(&medium_line(kind));
        if !wanted.yes {
            confirm_upgrade(disk, inst, m, kind, op)?;
        }
        return Ok(Plan::Upgrade { target });
    }
    if wanted.yes {
        if !clean_fits {
            return Err(Outcome::Refused(format!(
                "refused: --yes without --upgrade erases {} for a clean install, and {}; --upgrade upgrades its installation in place; nothing was changed",
                disk.name,
                too_small_for_a_clean_install(disk)
            )));
        }
        op.line(&format!("--yes without --upgrade: the installation on {} is erased", disk.name));
        return Ok(Plan::Clean);
    }
    let kind = match offered {
        Ok(kind) => kind,
        Err(why) => {
            op.line(&format!("An upgrade in place is not offered: {why}."));
            if !clean_fits {
                return Err(Outcome::Refused(format!("refused: {}; nothing was changed", too_small_for_a_clean_install(disk))));
            }
            confirm_erase(disk, op)?;
            return Ok(Plan::Clean);
        }
    };
    op.line(&medium_line(kind));
    if !clean_fits {
        op.line(&format!("A clean install is not offered: {}.", too_small_for_a_clean_install(disk)));
        confirm_upgrade(disk, inst, m, kind, op)?;
        return Ok(Plan::Upgrade { target });
    }
    op.line(&format!(
        "  [u] upgrade in place: the medium's OS goes into slot {} and is tried at the next boot, slot {} stays as the fallback; STATE and DATA (the identity, the memories, the knowledge graph, the workspace) are not touched",
        up(target),
        up(active)
    ));
    op.line(&format!("  [c] clean install: everything on {} is erased", disk.name));
    let Some(choice) = op.ask("Upgrade in place or clean install? [u/c, q = reboot without installing]: ") else {
        return Err(Outcome::Refused("install: nobody answered; nothing was changed".into()));
    };
    match choice.trim() {
        "u" | "U" => {
            confirm_upgrade(disk, inst, m, kind, op)?;
            Ok(Plan::Upgrade { target })
        }
        "c" | "C" => {
            confirm_erase(disk, op)?;
            Ok(Plan::Clean)
        }
        _ => Err(Outcome::Refused("install: nothing chosen; nothing was changed".into())),
    }
}

/// The files a boot menu reads from a slot: every `$2/boot/<name>` on a
/// line that is no comment, which is how `boot_slot` in `grub.cfg.in` names
/// the kernel and the initrds of the slot it is handed. Read from the
/// medium's own `grub.cfg`, the menu an upgrade installs, so the list is
/// that menu's and no second copy of it.
pub fn slot_files_of_menu(grub_cfg: &str) -> Vec<String> {
    const MARK: &str = "$2/boot/";
    let mut files: Vec<String> = Vec::new();
    for line in grub_cfg.lines().filter(|l| !l.trim_start().starts_with('#')) {
        for (at, _) in line.match_indices(MARK) {
            let name: String = line[at + MARK.len()..].chars().take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ';')).collect();
            let file = format!("boot/{name}");
            if !name.is_empty() && !files.contains(&file) {
                files.push(file);
            }
        }
    }
    files
}

/// What `disk` holds: the five partitions by their GPT names, the boot state
/// on the ESP, each slot's release and size, DATA's engine marker, and what
/// the default slot lacks of the files the medium's boot menu reads from a
/// slot. Every partition is mounted read-only for its read, DATA without a
/// replay of its journal, and unmounted again: nothing on the disk changes.
fn probe(disk: &str, media: &Path) -> Found {
    let named = PARTITION_NAMES.iter().enumerate().all(|(i, name)| {
        let part = layout::partition_dev(disk, i as u32 + 1);
        std::fs::read_to_string(format!("/sys/class/block/{disk}/{part}/uevent"))
            .map(|u| u.lines().any(|l| l == format!("PARTNAME={name}")))
            .unwrap_or(false)
    });
    if !named {
        return Found::Nothing;
    }
    let dev = |n: u32| PathBuf::from(format!("/dev/{}", layout::partition_dev(disk, n)));
    let state = match esp::with_env(&dev(1), BootState::from_env) {
        Ok(state) => state,
        Err(e) => return Found::Unreadable(format!("grubenv on {}: {e}", dev(1).display())),
    };
    let mut releases = [None, None];
    let mut slot_bytes = [0u64; 2];
    for slot in [Slot::A, Slot::B] {
        let part = dev(slot_partition_number(slot));
        releases[index(slot)] = crate::slot::release_of(slot, &part).ok().flatten();
        slot_bytes[index(slot)] = partitions::size_bytes(&part).unwrap_or(0);
    }
    let active = state.slot_active;
    let menu_path = media.join("embraos/esp/EFI/BOOT/grub.cfg");
    let fallback_lacks = match std::fs::read_to_string(&menu_path) {
        Ok(menu) => {
            let wanted = slot_files_of_menu(&menu);
            if wanted.is_empty() {
                Err(format!("{} names none as $2/boot/<file>", menu_path.display()))
            } else if releases[index(active)].is_some() {
                Ok(crate::slot::missing_files(active, &dev(slot_partition_number(active)), &wanted).unwrap_or(wanted))
            } else {
                Ok(Vec::new())
            }
        }
        Err(e) => Err(format!("{}: {e}", menu_path.display())),
    };
    // What DATA gains at the next boot, before the snapshot that needs the room.
    let grows_by = disks::geometry_in(Path::new("/sys/block"), &layout::partition_dev(disk, 5))
        .ok()
        .and_then(|geometry| crate::grow::plan(&geometry, crate::grow::MIN_GAIN_BYTES))
        .map_or(0, |growth| growth.for_files());
    let (data_engine, no_room) = look_at_state_and_data(Path::new("/run/embra/probe"), &dev(4), &dev(5), grows_by);
    let encrypted = [4, 5].iter().all(|n| luks::first_bytes(&dev(*n)).is_ok_and(|b| luks::classify(&b) == luks::VolumeKind::Luks2));
    Found::Installed(Box::new(Installed { state, releases, slot_bytes, data_engine, fallback_lacks, encrypted, no_room }))
}

/// DATA's engine marker (`wardsondb/.engine`) and whether DATA lacks the room
/// for a trial's snapshot, through read-only mounts under `parent` that
/// replay no journal (`noload`): nothing on either is to change before the
/// operator answers. What did not mount is not judged.
fn look_at_state_and_data(parent: &Path, state: &Path, data: &Path, grows_by: u64) -> (Option<String>, Option<String>) {
    let roots = crate::snapshot::Roots { parent: parent.to_path_buf(), backups: parent.join("data/backups") };
    if !look(data, &roots.data()) {
        return (None, None);
    }
    let engine = std::fs::read_to_string(roots.data().join("wardsondb/.engine")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let no_room = if look(state, &roots.state()) {
        let no_room = crate::snapshot::known_to_lack_room(&roots, grows_by);
        unmount(&roots.state());
        no_room
    } else {
        None
    };
    unmount(&roots.data());
    (engine, no_room)
}

/// Mounts a partition to be looked at and not written, its journal included.
fn look(part: &Path, mnt: &Path) -> bool {
    use std::ffi::CString;
    let named = |path: &Path| CString::new(path.to_string_lossy().as_bytes());
    let (Ok(()), Ok(src), Ok(dst)) = (std::fs::create_dir_all(mnt), named(part), named(mnt)) else { return false };
    let flags = libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    // SAFETY: the strings live for the call; the data pointer is ext4's option text, NUL-terminated.
    unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), c"ext4".as_ptr(), flags, c"noload".as_ptr().cast()) == 0 }
}

/// The command: preconditions, the disk, what it holds, the plan, the
/// phases, the last prompt.
pub fn install_command(media: &Path, wanted: Wanted<'_>, force: bool, op: &mut Operator) -> Outcome {
    if !force && BootStatus::read().map(|s| s.mode) != Some("install".to_string()) {
        return Outcome::Refused("refused: not an install boot (boot the installation medium; --force overrides)".into());
    }
    let manifest = match InstallManifest::read(media) {
        Ok(m) => m,
        Err(e) => return Outcome::Refused(format!("refused: {} is not the installation medium: {e}", media.display())),
    };
    let release = Release::read().ok();
    if let Some(r) = &release
        && r.arch != manifest.arch
    {
        return Outcome::Refused(format!("refused: the medium is {} and this machine runs {}", manifest.arch, r.arch));
    }
    let rootfs = media.join(&manifest.rootfs);
    match std::fs::metadata(&rootfs) {
        Ok(m) if m.len() == manifest.rootfs_size => {}
        Ok(m) => return Outcome::Refused(format!("refused: {} is {} bytes, the manifest says {}", rootfs.display(), m.len(), manifest.rootfs_size)),
        Err(e) => return Outcome::Refused(format!("refused: {}: {e}", rootfs.display())),
    }
    op.line(&format!("embraOS installer {} (build {}, {}, {})", manifest.version, manifest.build_id, manifest.arch, manifest.engine));
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let source = mount_source(&mounts, &media.to_string_lossy());
    op.line(&format!("Installation medium: {} at {}", source.as_deref().unwrap_or("?"), media.display()));
    // The licence, before a disk is listed: the installer runs from the
    // medium's root filesystem, whose copy of the text this is.
    if let Err(refused) = license_question(std::fs::read_to_string(embra_boot::license::PATH), wanted, op) {
        return refused;
    }
    let mut found = disks::list(Path::new("/sys/block"), &mounts, source.as_deref(), layout::MIN_DISK_MIB * layout::MIB);
    offer_small_installations(&mut found, |name| matches!(probe(name, media), Found::Installed(_)));
    let disk = match pick_disk(&found, wanted.disk, wanted.yes, op) {
        Ok(d) => d,
        Err(o) => return o,
    };
    let on_disk = probe(&disk.name, media);
    let plan = match plan(&disk, &on_disk, &manifest, wanted, op) {
        Ok(p) => p,
        Err(o) => return o,
    };
    let mut real = Real { media: media.to_path_buf(), manifest: manifest.clone(), disk_bytes: disk.bytes, held: None };
    match plan {
        Plan::Clean => {
            let secret = match encryption_choice(wanted, op) {
                Ok(s) => s,
                Err(o) => return o,
            };
            match run_phases(&mut real, &disk.name, secret.as_ref(), op) {
                Ok(_) => {}
                Err(e) => return Outcome::Failed(format!("install on {} stopped at {e}; the disk holds no bootable system yet", disk.name)),
            }
            let data_gib = (disk.bytes.saturating_sub(layout::planned_starts_mib()[4] * layout::MIB + layout::MIB)) as f64 / (1u64 << 30) as f64;
            op.line(&format!("done: embraOS {} is installed on {}; DATA is {:.1} GiB", manifest.version, disk.name, data_gib));
        }
        Plan::Upgrade { target } => {
            if let Err(e) = run_upgrade_phases(&mut real, &disk.name, target, op) {
                return Outcome::Failed(format!("upgrade of {} stopped at {e}", disk.name));
            }
            op.line(&format!(
                "done: embraOS {} (build {}) is in slot {} of {} and staged. The next boot tries it: a snapshot of STATE and DATA is taken first, before the knowledge graph migrates, and GRUB falls back to slot {} if the new release does not come up.",
                manifest.version,
                manifest.build_id,
                up(target),
                disk.name,
                up(target.other())
            ));
        }
    }
    if !wanted.yes {
        let _ = op.ask_timeout("Remove the installation medium and press Enter to reboot (60 s): ", Duration::from_secs(60));
    }
    Outcome::Done
}

/// The size of a disk's own sectors in bytes ([`disks::logical_sector_in`]).
fn sector_of(disk: &str) -> Result<u64, String> {
    disks::logical_sector_in(Path::new("/sys/block"), disk).map_err(|e| format!("the size of /dev/{disk}'s sectors could not be read: {e}"))
}

/// The steps on the machine.
struct Real {
    media: PathBuf,
    manifest: InstallManifest,
    disk_bytes: u64,
    /// What `hold_rootfs` opened and `write_rootfs` takes.
    held: Option<(crate::slot::Begun<std::fs::File>, crate::slot::Alone)>,
}

impl Real {
    /// The medium's rootfs with its first block read, and `part` opened for
    /// writing by this process alone.
    fn open_rootfs(&self, part: &str) -> Result<(crate::slot::Begun<std::fs::File>, crate::slot::Alone), String> {
        let path = self.media.join(&self.manifest.rootfs);
        let body = std::fs::File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let image = crate::slot::begin(body, self.manifest.rootfs_size).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok((image, crate::slot::open_alone(Path::new(part))?))
    }
}

fn tool(candidates: &[&str]) -> Result<PathBuf, String> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .ok_or_else(|| format!("{} is not in this image", candidates[0]))
}

fn run(tool_path: &Path, args: &[String]) -> Result<(), String> {
    let out = Command::new(tool_path)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", tool_path.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("{} {}: {} ({})", tool_path.display(), args.join(" "), err.lines().last().unwrap_or("").trim(), out.status))
    }
}

/// cryptsetup from the installer's root, in /run, the passphrase (or none)
/// on its standard input.
fn luks_call(args: &[&str], s: Option<&Secret>) -> Result<(), String> {
    let mut child = luks::command(Path::new("/"), Path::new("/run"), args)
        .stdin(if s.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{} could not be started: {e}", luks::CRYPTSETUP))?;
    if let (Some(s), Some(mut stdin)) = (s, child.stdin.take()) {
        stdin.write_all(s.as_bytes()).map_err(|e| format!("the passphrase could not be handed to cryptsetup: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("cryptsetup could not be waited for: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("cryptsetup {}: {} ({})", args[0], err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim(), out.status))
    }
}

const BLKRRPART: libc::c_ulong = 0x125F;

impl Steps for Real {
    /// The old tables, and the first 4 MiB at each planned start: a stale
    /// slot B, STATE or DATA signature would otherwise show through.
    fn zap(&mut self, disk: &str) -> Result<(), String> {
        let sgdisk = tool(&["/usr/sbin/sgdisk", "/sbin/sgdisk", "/usr/bin/sgdisk"])?;
        let dev = format!("/dev/{disk}");
        run(&sgdisk, &["--zap-all".to_string(), dev.clone()])?;
        let mut f = std::fs::OpenOptions::new().write(true).open(&dev).map_err(|e| format!("open {dev}: {e}"))?;
        let zeros = vec![0u8; 4 * 1024 * 1024];
        for start in layout::planned_starts_mib() {
            let offset = start * layout::MIB;
            if offset + zeros.len() as u64 > self.disk_bytes {
                break;
            }
            f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
            f.write_all(&zeros).map_err(|e| format!("wiping {dev} at {start} MiB: {e}"))?;
        }
        f.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn partition(&mut self, disk: &str) -> Result<(), String> {
        let sgdisk = tool(&["/usr/sbin/sgdisk", "/sbin/sgdisk", "/usr/bin/sgdisk"])?;
        let dev = format!("/dev/{disk}");
        run(&sgdisk, &layout::sgdisk_create_args(&dev, sector_of(disk)?))?;
        {
            let f = std::fs::File::open(&dev).map_err(|e| format!("open {dev}: {e}"))?;
            use std::os::unix::io::AsRawFd;
            // SAFETY: BLKRRPART takes no argument; the kernel re-reads the table.
            let rc = unsafe { libc::ioctl(f.as_raw_fd(), BLKRRPART as _) };
            if rc < 0 {
                return Err(format!("the kernel did not re-read {dev}'s partition table: {}", std::io::Error::last_os_error()));
            }
        }
        // The five children, by name, within five seconds.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let present = PARTITION_NAMES.iter().enumerate().all(|(i, name)| {
                let part = layout::partition_dev(disk, i as u32 + 1);
                std::fs::read_to_string(format!("/sys/class/block/{disk}/{part}/uevent"))
                    .map(|u| u.lines().any(|l| l == format!("PARTNAME={name}")))
                    .unwrap_or(false)
                    && Path::new(&format!("/dev/{part}")).exists()
            });
            if present {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("the five partitions of {disk} did not appear within 5 s"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn format_esp(&mut self, part: &str) -> Result<(), String> {
        let mkfs = tool(&["/sbin/mkfs.fat", "/usr/sbin/mkfs.fat", "/sbin/mkfs.vfat", "/usr/sbin/mkfs.vfat"])?;
        let disk = disks::parent_disk_in(Path::new("/sys/block"), part.strip_prefix("/dev/").unwrap_or(part));
        run(&mkfs, &layout::esp_format_args(part, sector_of(&disk)?))
    }

    fn hold_rootfs(&mut self, part: &str) -> Result<(), String> {
        self.held = Some(self.open_rootfs(part)?);
        Ok(())
    }

    fn write_rootfs(&mut self, part: &str, name: &str, op: &mut Operator) -> Result<(), String> {
        let (image, slot) = match self.held.take() {
            Some(held) => held,
            None => self.open_rootfs(part)?,
        };
        let total = self.manifest.rootfs_size;
        let mut last_tenth = 0u64;
        crate::slot::write_image(image, slot, &self.manifest.rootfs_sha256, |done| {
            let tenth = (done * 10).checked_div(total).unwrap_or(10);
            if tenth > last_tenth {
                last_tenth = tenth;
                op.line(&format!("{name}: {}%", tenth * 10));
            }
        })?;
        op.line(&format!("{name}: verified (sha256 as streamed and as read back)"));
        Ok(())
    }

    /// e2fsprogs' mke2fs with the feature set of the image's STATE and DATA
    /// (the same mke2fs.conf); the lazy-init flags genimage sets for an
    /// image file are not wanted on a live disk, where the kernel finishes
    /// the tables in the background.
    fn format_ext4(&mut self, part: &str, label: &str) -> Result<(), String> {
        let mke2fs = tool(&["/sbin/mke2fs", "/usr/sbin/mke2fs", "/sbin/mkfs.ext4", "/usr/sbin/mkfs.ext4"])?;
        run(&mke2fs, &["-q".into(), "-F".into(), "-t".into(), "ext4".into(), "-I".into(), "256".into(), "-E".into(), "root_owner=0:0".into(), "-L".into(), label.into(), part.to_string()])
    }

    /// The disk's ESP tree from the medium (GRUB's loader under the
    /// architecture's name, bootx64.efi or bootaa64.efi, and grub.cfg), and
    /// a fresh grubenv: slot A active, as post_image.sh writes it.
    fn boot_files(&mut self, part: &str) -> Result<(), String> {
        let mnt = Path::new("/run/embra/esp-install");
        std::fs::create_dir_all(mnt).map_err(|e| e.to_string())?;
        mount_vfat(part, mnt)?;
        let result = (|| -> Result<(), String> {
            let from = self.media.join("embraos/esp/EFI/BOOT");
            let to = mnt.join("EFI/BOOT");
            std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
            for entry in std::fs::read_dir(&from).map_err(|e| format!("{}: {e}", from.display()))?.flatten() {
                let name = entry.file_name();
                if name == "grubenv" {
                    continue;
                }
                let dst = to.join(&name);
                std::fs::copy(entry.path(), &dst).map_err(|e| format!("copying {}: {e}", entry.path().display()))?;
                std::fs::File::open(&dst).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
            }
            let mut env = GrubEnv::new();
            for (k, v) in [("slot_active", "a"), ("slot_try", ""), ("tries_left", "0"), ("slot_a_status", "ok"), ("slot_b_status", ""), ("menu_timeout", "3")] {
                env.set(k, v).map_err(|e| e.to_string())?;
            }
            env.write_new(&to.join("grubenv")).map_err(|e| format!("grubenv: {e}"))?;
            std::fs::File::open(&to).and_then(|d| d.sync_all()).map_err(|e| e.to_string())?;
            Ok(())
        })();
        unmount(mnt);
        result
    }

    fn luks_format(&mut self, part: &str, s: &Secret) -> Result<(), String> {
        luks_call(&["luksFormat", "--type", "luks2", "--sector-size", "512", "--key-file", "-", part], Some(s))
    }

    fn luks_open(&mut self, part: &str, mapping: &str, s: &Secret) -> Result<String, String> {
        luks_call(&["open", "--type", "luks2", "--disable-keyring", "--key-file", "-", part, mapping], Some(s))?;
        Ok(format!("/dev/mapper/{mapping}"))
    }

    fn luks_close(&mut self, mapping: &str) -> Result<(), String> {
        luks_call(&["close", mapping], None)
    }

    fn verify(&mut self, disk: &str, rootfs_part: &str, esp_part: &str, encrypted: bool) -> Result<String, String> {
        let sgdisk = tool(&["/usr/sbin/sgdisk", "/sbin/sgdisk", "/usr/bin/sgdisk"])?;
        run(&sgdisk, &["-v".into(), format!("/dev/{disk}")])?;
        if encrypted {
            for n in [4, 5] {
                let part = format!("/dev/{}", layout::partition_dev(disk, n));
                luks_call(&["isLuks", "--type", "luks2", &part], None).map_err(|e| format!("{part} holds no LUKS2 header: {e}"))?;
            }
        }
        let release = crate::slot::release_of(Slot::A, Path::new(rootfs_part))?
            .ok_or_else(|| format!("{rootfs_part} holds no release stamp"))?;
        if release.version != self.manifest.version || release.build_id != self.manifest.build_id {
            return Err(format!("{rootfs_part} holds {} ({}), the medium {} ({})", release.version, release.build_id, self.manifest.version, self.manifest.build_id));
        }
        let mnt = Path::new("/run/embra/esp-install");
        mount_vfat(esp_part, mnt)?;
        let env = GrubEnv::read_file(&mnt.join("EFI/BOOT/grubenv")).map_err(|e| format!("grubenv: {e}"));
        unmount(mnt);
        let env = env?;
        if env.get("slot_active") != Some("a") {
            return Err("grubenv does not say slot_active=a".into());
        }
        let volumes = if encrypted { ", STATE and DATA are LUKS2" } else { "" };
        Ok(format!("{}: both GPT headers, slot A holds {} ({}), grubenv says slot A{volumes}", disk, release.version, release.build_id))
    }

    /// The medium's loader and `grub.cfg` over the disk's. Every file is
    /// first written beside its destination under a name of its own and
    /// synced, so a medium that cannot be read or an ESP without room
    /// replaces nothing; then the names are switched, the loader before
    /// `grub.cfg`: a loader with the menu of the release before it boots,
    /// and a menu ahead of its loader may name a command the loader lacks.
    /// `grubenv` is never touched here.
    fn refresh_boot_files(&mut self, part: &str) -> Result<(), String> {
        let mnt = Path::new("/run/embra/esp-install");
        std::fs::create_dir_all(mnt).map_err(|e| e.to_string())?;
        mount_vfat(part, mnt)?;
        let result = (|| -> Result<(), String> {
            let from = self.media.join("embraos/esp/EFI/BOOT");
            let to = mnt.join("EFI/BOOT");
            if !to.join("grubenv").is_file() {
                return Err(format!("{part} has no EFI/BOOT/grubenv; nothing on the ESP was replaced"));
            }
            let mut names: Vec<std::ffi::OsString> = std::fs::read_dir(&from)
                .map_err(|e| format!("{}: {e}; nothing on the ESP was replaced", from.display()))?
                .flatten()
                .map(|entry| entry.file_name())
                .filter(|name| name != "grubenv")
                .collect();
            // grub.cfg last.
            names.sort_by_key(|name| name == "grub.cfg");
            let staged = |name: &std::ffi::OsStr| {
                let mut new = name.to_os_string();
                new.push(".new");
                to.join(new)
            };
            let written = names.iter().try_for_each(|name| -> Result<(), String> {
                let tmp = staged(name);
                std::fs::copy(from.join(name), &tmp).map_err(|e| format!("copying {}: {e}", from.join(name).display()))?;
                std::fs::File::open(&tmp).and_then(|f| f.sync_all()).map_err(|e| format!("syncing {}: {e}", tmp.display()))
            });
            if let Err(e) = written {
                for name in &names {
                    let _ = std::fs::remove_file(staged(name));
                }
                return Err(format!("{e}; nothing on the ESP was replaced"));
            }
            for (done, name) in names.iter().enumerate() {
                std::fs::rename(staged(name), to.join(name)).map_err(|e| {
                    format!("replacing {}: {e}; {done} of the ESP's {} boot files are the medium's, the rest the disk's own", to.join(name).display(), names.len())
                })?;
            }
            std::fs::File::open(&to).and_then(|d| d.sync_all()).map_err(|e| e.to_string())?;
            Ok(())
        })();
        unmount(mnt);
        result
    }

    fn clear_marks(&mut self, esp_part: &str, slot: Slot) -> Result<(), String> {
        let cleared = esp::with_env_mut(Path::new(esp_part), |env| {
            let mut state = BootState::from_env(env);
            state.before_writing(slot);
            state.apply(env)
        });
        match cleared {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("{esp_part}: {e}")),
        }
    }

    /// The slot staged as an OS update stages one (`BootState::stage`, the
    /// block rewritten in place, a fresh staging for its trial's snapshot):
    /// GRUB tries it at the next boots and keeps the default until embrad
    /// confirms it.
    fn stage(&mut self, esp_part: &str, slot: Slot) -> Result<String, String> {
        let staging = embra_boot::state::new_staging().map_err(|e| format!("no staging could be drawn: {e}"))?;
        let staged = esp::with_env_mut(Path::new(esp_part), |env| {
            let mut state = BootState::from_env(env);
            state.stage(slot, staging);
            state.apply(env).map(|()| state)
        });
        match staged {
            Ok(Ok(state)) => Ok(format!(
                "slot {} is pending with {} tries; slot {} stays the default until the new release confirms",
                up(slot),
                state.tries_left,
                up(state.slot_active)
            )),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(format!("{esp_part}: {e}")),
        }
    }

    fn verify_upgrade(&mut self, slot: Slot, rootfs_part: &str, esp_part: &str) -> Result<String, String> {
        let release = crate::slot::release_of(slot, Path::new(rootfs_part))?.ok_or_else(|| format!("{rootfs_part} holds no release stamp"))?;
        if release.version != self.manifest.version || release.build_id != self.manifest.build_id {
            return Err(format!("{rootfs_part} holds {} ({}), the medium {} ({})", release.version, release.build_id, self.manifest.version, self.manifest.build_id));
        }
        let state = esp::with_env(Path::new(esp_part), BootState::from_env).map_err(|e| format!("grubenv: {e}"))?;
        if state.slot_try != Some(slot) || state.status_of(slot) != SlotStatus::Pending || state.slot_active != slot.other() {
            return Err(format!("grubenv does not stage slot {} beside the default slot {}", up(slot), up(slot.other())));
        }
        let mnt = Path::new("/run/embra/esp-install");
        mount_vfat(esp_part, mnt)?;
        let same = (|| -> Result<(), String> {
            let from = self.media.join("embraos/esp/EFI/BOOT");
            for entry in std::fs::read_dir(&from).map_err(|e| format!("{}: {e}", from.display()))?.flatten() {
                let name = entry.file_name();
                if name == "grubenv" {
                    continue;
                }
                let on_disk = mnt.join("EFI/BOOT").join(&name);
                let theirs = std::fs::read(entry.path()).map_err(|e| format!("{}: {e}", entry.path().display()))?;
                let ours = std::fs::read(&on_disk).map_err(|e| format!("{}: {e}", on_disk.display()))?;
                if theirs != ours {
                    return Err(format!("{} on the ESP is not the medium's", name.to_string_lossy()));
                }
            }
            Ok(())
        })();
        unmount(mnt);
        same?;
        Ok(format!(
            "slot {} holds {} ({}), grubenv tries it next and keeps slot {} as the default, the loader and grub.cfg are the medium's",
            up(slot),
            release.version,
            release.build_id,
            up(slot.other())
        ))
    }
}

fn mount_vfat(part: &str, mnt: &Path) -> Result<(), String> {
    use std::ffi::CString;
    let src = CString::new(part).map_err(|e| e.to_string())?;
    let dst = CString::new(mnt.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let fstype = CString::new("vfat").expect("a literal");
    // SAFETY: the strings live for the call; no data string is passed.
    let rc = unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), fstype.as_ptr(), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, std::ptr::null()) };
    if rc == 0 { Ok(()) } else { Err(format!("mount {part} on {}: {}", mnt.display(), std::io::Error::last_os_error())) }
}

fn unmount(mnt: &Path) {
    use std::ffi::CString;
    if let Ok(dst) = CString::new(mnt.to_string_lossy().as_bytes()) {
        // SAFETY: the string lives for the call.
        unsafe {
            libc::umount(dst.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(name: &str, gib: u64, excluded: Option<&str>) -> disks::Disk {
        disks::Disk { name: name.into(), bytes: gib << 30, model: format!("{name} model"), bus: "ata".into(), removable: false, excluded: excluded.map(str::to_string), too_small: false }
    }

    /// An upgrade is refused for a DATA that is known to lack the room, and the
    /// room that the disk's growth brings is what it gives to files. Judged by
    /// the plain look an upgrade was refused for what the look could not tell,
    /// and counted with the whole gain it was offered and halted.
    #[test]
    fn an_upgrade_is_held_to_the_room_that_is_known() {
        let code = include_str!("install.rs").split("#[cfg(test)]").next().unwrap();
        let of = |name: &str| code.split(&format!("\nfn {name}(")).nth(1).unwrap().split("\n}\n").next().unwrap();
        assert!(of("probe").contains("growth.for_files()") && !of("probe").contains("gain_"), "what the growth gives to files");
        assert!(of("look_at_state_and_data").contains("snapshot::known_to_lack_room(&roots, grows_by)"));
        assert_eq!(code.matches("lack_room").count() + code.matches("lacks_room").count(), 1, "and by nothing else");
    }

    /// Records the phases; fails the one it is told to.
    struct Recording {
        phases: Vec<String>,
        fail_at: Option<&'static str>,
    }

    impl Recording {
        fn step(&mut self, name: &str) -> Result<(), String> {
            self.phases.push(name.to_string());
            if self.fail_at == Some(name) { Err(format!("{name} refused")) } else { Ok(()) }
        }
    }

    impl Steps for Recording {
        fn zap(&mut self, _d: &str) -> Result<(), String> { self.step("zap") }
        fn partition(&mut self, _d: &str) -> Result<(), String> { self.step("partition") }
        fn format_esp(&mut self, _p: &str) -> Result<(), String> { self.step("esp") }
        fn hold_rootfs(&mut self, _p: &str) -> Result<(), String> { self.step("hold") }
        fn write_rootfs(&mut self, _p: &str, _name: &str, _op: &mut Operator) -> Result<(), String> { self.step("rootfs") }
        fn format_ext4(&mut self, p: &str, label: &str) -> Result<(), String> {
            let on = if p.starts_with("/dev/mapper/") { " on the mapping" } else { "" };
            self.step(&format!("{}{on}", label.to_lowercase()))
        }
        fn luks_format(&mut self, p: &str, _s: &Secret) -> Result<(), String> { self.step(&format!("luks-format {p}")) }
        fn luks_open(&mut self, p: &str, mapping: &str, _s: &Secret) -> Result<String, String> { self.step(&format!("luks-open {p}")).map(|_| format!("/dev/mapper/{mapping}")) }
        fn luks_close(&mut self, mapping: &str) -> Result<(), String> { self.step(&format!("luks-close {mapping}")) }
        fn boot_files(&mut self, _p: &str) -> Result<(), String> { self.step("boot") }
        fn verify(&mut self, d: &str, _r: &str, _e: &str, encrypted: bool) -> Result<String, String> {
            self.step(if encrypted { "verify with the headers" } else { "verify" }).map(|_| format!("{d} verified"))
        }
        fn refresh_boot_files(&mut self, _p: &str) -> Result<(), String> { self.step("refresh") }
        fn clear_marks(&mut self, _e: &str, _slot: Slot) -> Result<(), String> { self.step("clear-marks") }
        fn stage(&mut self, _e: &str, slot: Slot) -> Result<String, String> { self.step("stage").map(|_| format!("slot {} is pending", up(slot))) }
        fn verify_upgrade(&mut self, slot: Slot, _r: &str, _e: &str) -> Result<String, String> { self.step("verify-upgrade").map(|_| format!("slot {} verified", up(slot))) }
    }

    fn release(version: &str, build: &str) -> Release {
        Release { version: version.into(), build_id: build.into(), arch: "x86_64".into(), engine: "fjall".into(), built: "2026-11-13T16:46:39Z".into() }
    }

    /// The medium: 0.23.1, build `new0000000`, x86_64, fjall, an 800 MiB image.
    fn medium() -> InstallManifest {
        InstallManifest {
            version: "0.23.1".into(),
            build_id: "new0000000".into(),
            arch: "x86_64".into(),
            engine: "fjall".into(),
            built: "2026-11-13T16:46:39Z".into(),
            kernel: "boot/bzImage".into(),
            rootfs: "embraos/rootfs.squashfs".into(),
            rootfs_size: 800 << 20,
            rootfs_sha256: "00".repeat(32),
        }
    }

    /// An installation as a first boot leaves it: slot A holds `in_a` and is
    /// the default, slot B is empty, 2048 MiB slots.
    fn installed(in_a: Release) -> Installed {
        let mut state = BootState::from_env(&GrubEnv::new());
        state.set_status(Slot::A, SlotStatus::Ok);
        Installed { state, releases: [Some(in_a), None], slot_bytes: [2048 << 20; 2], data_engine: None, fallback_lacks: Ok(Vec::new()), encrypted: false, no_room: None }
    }

    fn found(inst: Installed) -> Found {
        Found::Installed(Box::new(inst))
    }

    fn interactive() -> Wanted<'static> {
        Wanted::default()
    }

    /// `plan` with the answers given; what it came to and what was said.
    fn planned(found: &Found, wanted: Wanted<'_>, answers: &[&str]) -> (Result<Plan, String>, String) {
        planned_on(&disk("vda", 20, None), found, wanted, answers)
    }

    /// `planned` on another disk.
    fn planned_on(on: &disks::Disk, found: &Found, wanted: Wanted<'_>, answers: &[&str]) -> (Result<Plan, String>, String) {
        let mut op = Operator::scripted(answers);
        let out = plan(on, found, &medium(), wanted, &mut op).map_err(|o| match o {
            Outcome::Refused(why) => why,
            _ => "an outcome other than a refusal".to_string(),
        });
        (out, op.transcript())
    }

    /// A disk smaller than the layout that holds an installation is upgraded
    /// in place and never installed clean: the upgrade is the one choice, the
    /// clean install's absence is said with the sizes, `--yes` alone and an
    /// upgrade that is not offered are refused with nothing changed, and an
    /// empty small disk is no target at all.
    #[test]
    fn a_disk_smaller_than_the_layout_is_upgraded_in_place_and_never_installed_clean() {
        let small = disk("vda", 4, None);
        assert!(!takes_a_clean_install(&small) && takes_a_clean_install(&disk("vda", 20, None)));
        let floor = format!("vda is 4.0 GiB, and a clean install needs at least {} MiB", layout::MIN_DISK_MIB);
        let older = found(installed(release("0.23.0", "old0000000")));

        // At the console: the upgrade's own confirmation, with the reason there is no other choice.
        let (out, said) = planned_on(&small, &older, interactive(), &["y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(said.contains(&format!("A clean install is not offered: {floor}.")), "{said}");
        assert!(said.contains("Write 0.23.1 (build new0000000) into slot B of vda?"), "{said}");
        assert!(!said.contains("[c] clean install") && !said.contains("Everything on vda"), "{said}");
        let (out, _) = planned_on(&small, &older, interactive(), &["n"]);
        assert_eq!(out, Err("install: the upgrade was not confirmed; nothing was changed".to_string()));

        // Unattended: the upgrade as asked, and the clean install refused.
        let (out, _) = planned_on(&small, &older, Wanted { upgrade: true, yes: true, ..Default::default() }, &[]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        let (out, _) = planned_on(&small, &older, Wanted { yes: true, ..Default::default() }, &[]);
        assert_eq!(out, Err(format!("refused: --yes without --upgrade erases vda for a clean install, and {floor}; --upgrade upgrades its installation in place; nothing was changed")));

        // An upgrade that is not offered leaves nothing to do.
        let newer = found(installed(release("0.24.0", "new1111111")));
        let (out, said) = planned_on(&small, &newer, interactive(), &["vda"]);
        assert_eq!(out, Err(format!("refused: {floor}; nothing was changed")));
        assert!(said.contains("An upgrade in place is not offered:"), "{said}");
        // A small disk with no installation is no target.
        let (out, _) = planned_on(&small, &Found::Nothing, interactive(), &["vda"]);
        assert_eq!(out, Err(format!("refused: {floor}; nothing was changed")));
    }

    /// A disk left out for its size alone is offered again when it holds an
    /// installation; an empty small disk, the medium's disk and a mounted one
    /// stay out, whatever they hold.
    #[test]
    fn a_small_disk_with_an_installation_is_offered_again_and_no_other_left_out_disk_is() {
        let small = |name: &str| disks::Disk { too_small: true, ..disk(name, 4, Some("too small: embraOS needs at least 12610 MiB")) };
        let mut found = vec![small("vda"), small("vdb"), disk("sdb", 4, Some("holds the installation medium")), disk("nvme0n1", 4, Some("mounted")), disk("sda", 40, None)];
        offer_small_installations(&mut found, |name| ["vda", "sdb", "nvme0n1"].contains(&name));
        let offered: Vec<&str> = found.iter().filter(|d| d.offered()).map(|d| d.name.as_str()).collect();
        assert_eq!(offered, ["vda", "sda"]);
        assert_eq!(found[1].excluded.as_deref(), Some("too small: embraOS needs at least 12610 MiB"));
    }

    /// The repository's licence: the text an image carries (the image build
    /// holds its root filesystem's copy to this file).
    const LICENSE_TEXT: &str = include_str!("../../../LICENSE");

    fn license_version() -> &'static str {
        embra_boot::license::version_line(LICENSE_TEXT).expect("the licence has a version line")
    }

    /// What an operator at the console reads before the question, with the
    /// question's own line as the prompt: the operator's wording, word for
    /// word, with the text's version line in its place.
    fn license_notice() -> String {
        format!(
            "embraOS is licensed, not sold, under the embraOS Proprietary License,\n\
             {}. It is for personal and academic\n\
             non-commercial use; commercial use needs a separate license.\n\
             \n\
             Installing erases the disk you choose. embraOS is experimental and is\n\
             provided as is, without warranty. By accepting you take on the risks of\n\
             running it on this machine, and you release Ward Software Defined Systems\n\
             LLC from claims, as Sections 7 to 12 of the license describe.\n\
             \n\
             Type \"license\" to read the full text, \"accept\" to accept it and go on,\n\
             or q to reboot without installing: ",
            license_version()
        )
    }

    /// The licence question as an operator answers it, and its transcript.
    fn asked_license(wanted: Wanted<'_>, answers: &[&str]) -> (Result<(), String>, String) {
        let mut op = Operator::scripted(answers);
        let out = license_question(Ok(LICENSE_TEXT.to_string()), wanted, &mut op).map_err(|o| match o {
            Outcome::Refused(why) => why,
            _ => "an outcome other than a refusal".to_string(),
        });
        (out, op.transcript())
    }

    /// The installer shows the notice and asks before a disk is listed. The
    /// word accept goes on, and nothing but the notice was written to the
    /// console.
    #[test]
    fn the_license_is_shown_first_and_accept_goes_on() {
        for word in ["accept", " accept ", "ACCEPT"] {
            let (out, said) = asked_license(Wanted::default(), &[word]);
            assert_eq!(out, Ok(()), "{word:?}");
            assert_eq!(said, license_notice(), "{word:?}");
        }
        // An upgrade in place is asked the same.
        let (out, said) = asked_license(Wanted { upgrade: true, ..Default::default() }, &["accept"]);
        assert_eq!((out, said), (Ok(()), license_notice()));
        // The notice as it is written: plain text of a console's width, the
        // version line in its one place, the question last.
        assert_eq!(LICENSE_NOTICE.matches("{version}").count(), 1);
        assert!(LICENSE_NOTICE.is_ascii() && LICENSE_NOTICE.lines().all(|line| line.len() <= 74 && line.trim_end() == line), "{LICENSE_NOTICE}");
        assert!(license_notice().lines().all(|line| line.len() <= 74 + 1), "with the version line in place");
        assert!(LICENSE_NOTICE.ends_with("or q to reboot without installing:"));
        for must in ["licensed, not sold", "personal and academic", "Installing erases the disk you choose", "Ward Software Defined Systems", "Sections 7 to 12"] {
            assert!(LICENSE_NOTICE.contains(must), "{must}");
        }
    }

    /// Any other answer, and no answer, end the run before a disk is listed:
    /// the refusal says that nothing was changed, and the question was
    /// asked once.
    #[test]
    fn any_other_answer_to_the_license_question_and_none_refuse_and_change_nothing() {
        for answer in ["q", "Q", "", "y", "yes", "no", "accept it", "1", "vda"] {
            let (out, said) = asked_license(Wanted::default(), &[answer, "accept"]);
            assert_eq!(out, Err("install: the license was not accepted; nothing was changed".to_string()), "{answer:?}");
            assert_eq!(said, license_notice(), "{answer:?}: asked once, and the next line was not read");
        }
        let (out, said) = asked_license(Wanted::default(), &[]);
        assert_eq!(out, Err("install: nobody answered the license question; nothing was changed".to_string()));
        assert_eq!(said, license_notice());
    }

    /// The word license shows the whole text, a screen at a time, and the
    /// question is asked again; q stops the reading, and so does a console
    /// nobody answers at.
    #[test]
    fn license_shows_the_whole_text_a_screen_at_a_time_and_asks_again() {
        let lines: Vec<&str> = LICENSE_TEXT.lines().collect();
        let screens = lines.len().div_ceil(LICENSE_PAGE);
        assert!(screens > 3, "the text is longer than a few screens: {} lines", lines.len());
        // Enter at every screen but the last, then accept.
        let mut answers = vec!["license"];
        answers.extend(std::iter::repeat_n("", screens - 1));
        answers.push("accept");
        let (out, said) = asked_license(Wanted::default(), &answers);
        assert_eq!(out, Ok(()));
        let mut at = 0;
        for line in &lines {
            let found = said[at..].find(&format!("{line}\n")).unwrap_or_else(|| panic!("the line {line:?} is not shown, in order"));
            at += found + line.len() + 1;
        }
        assert_eq!(said.matches("; Enter for more, q to stop reading: ").count(), screens - 1, "a prompt after every screen but the last");
        assert!(said.contains(&format!("-- line {LICENSE_PAGE} of {}; Enter for more, q to stop reading: ", lines.len())), "{}", &said[..said.len().min(2400)]);
        assert_eq!(said.matches("or q to reboot without installing: ").count(), 2, "the question, the text, the question again");
        assert!(said.starts_with(&license_notice()) && said.ends_with(&license_notice()));

        // q stops the reading after the first screen; the other spelling asks for the text too.
        let (out, said) = asked_license(Wanted::default(), &["licence", "q", "accept"]);
        assert_eq!(out, Ok(()));
        assert_eq!(said.matches("; Enter for more, q to stop reading: ").count(), 1);
        let last = lines.iter().rev().find(|line| !line.trim().is_empty()).expect("a last line");
        assert!(said.contains(lines[0]) && !said.contains(last), "the first screen and not the last");
        // Nobody at the console: the reading stops, and the question's own refusal follows.
        let (out, said) = asked_license(Wanted::default(), &["license"]);
        assert_eq!(out, Err("install: nobody answered the license question; nothing was changed".to_string()));
        assert_eq!(said.matches("; Enter for more, q to stop reading: ").count(), 1);
        // The text read twice, then declined.
        let (out, _) = asked_license(Wanted::default(), &["license", "q", "license", "q", "q"]);
        assert_eq!(out, Err("install: the license was not accepted; nothing was changed".to_string()));
    }

    /// An unattended run asks nothing: without the acceptance on its
    /// command line it is refused before anything is read from a console,
    /// with the knob's name; with it, it says in one line what was accepted
    /// and goes on. The same for an upgrade in place.
    #[test]
    fn an_unattended_run_needs_the_acceptance_on_its_command_line_and_asks_nothing() {
        let refusal = "refused: an unattended install or upgrade needs embra.license=accept on the kernel line (--accept-license): the license is the file LICENSE on the medium; nothing was changed";
        for wanted in [
            Wanted { disk: Some("vda"), yes: true, ..Default::default() },
            Wanted { disk: Some("vda"), yes: true, upgrade: true, ..Default::default() },
            Wanted { yes: true, ..Default::default() },
        ] {
            // An answer is there to be read, and is not.
            let (out, said) = asked_license(wanted, &["accept"]);
            assert_eq!(out, Err(refusal.to_string()));
            assert_eq!(said, "", "nothing was shown or asked");
        }
        let accepted_line = format!("The embraOS Proprietary License, {}, is accepted on the command line (embra.license=accept).\n", license_version());
        for wanted in [
            Wanted { disk: Some("vda"), yes: true, accept_license: true, ..Default::default() },
            Wanted { disk: Some("vda"), yes: true, upgrade: true, accept_license: true, ..Default::default() },
            // At the installer's own questions the flag answers the first.
            Wanted { accept_license: true, ..Default::default() },
        ] {
            let (out, said) = asked_license(wanted, &[]);
            assert_eq!(out, Ok(()));
            assert_eq!(said, accepted_line);
        }
    }

    /// A medium whose licence cannot be read, or whose file is another
    /// text, installs nothing: what is accepted is a text that was shown.
    #[test]
    fn a_medium_without_the_licences_text_installs_nothing() {
        let refused = |text: std::io::Result<String>, wanted: Wanted<'_>| {
            let mut op = Operator::scripted(&["accept"]);
            let out = match license_question(text, wanted, &mut op) {
                Err(Outcome::Refused(why)) => why,
                _ => panic!("not refused"),
            };
            assert_eq!(op.transcript(), "", "nothing was shown or asked");
            out
        };
        let accepted = Wanted { disk: Some("vda"), yes: true, accept_license: true, ..Default::default() };
        for wanted in [Wanted::default(), accepted] {
            let why = refused(Err(std::io::Error::from(std::io::ErrorKind::NotFound)), wanted);
            assert!(
                why.starts_with("refused: the license text of this medium cannot be shown (") && why.ends_with(": /usr/share/licenses/embraos/LICENSE); nothing was changed"),
                "{why}"
            );
            assert_eq!(
                refused(Ok("Another text\n\nVersion 9\n".to_string()), wanted),
                "refused: the license text of this medium cannot be shown (it is not the embraOS license's text: /usr/share/licenses/embraos/LICENSE); nothing was changed"
            );
        }
    }

    #[test]
    fn the_installer_phases_run_in_order_and_stop_at_the_first_failure() {
        let mut rec = Recording { phases: vec![], fail_at: None };
        let mut op = Operator::scripted(&[]);
        assert_eq!(run_phases(&mut rec, "vda", None, &mut op).unwrap(), "vda verified");
        assert_eq!(rec.phases, ["zap", "partition", "esp", "rootfs", "state", "data", "boot", "verify"]);
        let text = op.transcript();
        assert!(text.contains("esp: FAT16, label ESP (/dev/vda1)") && text.contains("data: ext4, label DATA (/dev/vda5)"), "{text}");

        let mut rec = Recording { phases: vec![], fail_at: Some("state") };
        let err = run_phases(&mut rec, "nvme0n1", None, &mut Operator::scripted(&[])).unwrap_err();
        assert_eq!(err, "state: state refused");
        assert_eq!(rec.phases, ["zap", "partition", "esp", "rootfs", "state"], "nothing after the failure");
    }

    #[test]
    fn an_encrypted_install_formats_opens_makes_the_filesystem_on_the_mapping_and_closes() {
        let secret = Secret::from_line(b"open sesame now").unwrap();
        let mut rec = Recording { phases: vec![], fail_at: None };
        let mut op = Operator::scripted(&[]);
        assert_eq!(run_phases(&mut rec, "vda", Some(&secret), &mut op).unwrap(), "vda verified");
        assert_eq!(
            rec.phases,
            [
                "zap", "partition", "esp", "rootfs",
                "luks-format /dev/vda4", "luks-open /dev/vda4", "state on the mapping", "luks-close embra-state",
                "luks-format /dev/vda5", "luks-open /dev/vda5", "data on the mapping", "luks-close embra-data",
                "boot", "verify with the headers",
            ]
        );
        assert!(op.transcript().contains("state: LUKS2 under the disk passphrase, ext4 inside, label STATE (/dev/vda4)"));
        // A filesystem that fails is reported after its mapping is closed.
        let mut rec = Recording { phases: vec![], fail_at: Some("state on the mapping") };
        let err = run_phases(&mut rec, "vda", Some(&secret), &mut Operator::scripted(&[])).unwrap_err();
        assert_eq!(err, "state: state on the mapping refused");
        assert_eq!(rec.phases.last().map(String::as_str), Some("luks-close embra-state"), "closed all the same");
    }

    #[test]
    fn a_clean_install_asks_whether_to_encrypt_and_the_passphrase_twice() {
        let asked = Wanted::default();
        let mut op = Operator::scripted(&["y", "open sesame now", "something else", "open sesame now", "open sesame now"]);
        let secret = encryption_choice(asked, &mut op).unwrap().expect("encrypted");
        assert_eq!(secret.as_bytes(), b"open sesame now");
        let said = op.transcript();
        assert!(said.contains(ENCRYPT_QUESTION) && said.contains(crate::encrypt::DIFFER), "{said}");
        assert!(!said.contains("open sesame now"), "the passphrase is never in the transcript");
        assert!(encryption_choice(asked, &mut Operator::scripted(&["n"])).unwrap().is_none());
        assert!(encryption_choice(asked, &mut Operator::scripted(&["q"])).is_err(), "anything else ends the run, nothing changed");
        // Unattended: nothing asked; unencrypted, and said.
        let mut op = Operator::scripted(&[]);
        assert!(encryption_choice(Wanted { yes: true, ..Default::default() }, &mut op).unwrap().is_none());
        assert!(op.transcript().contains(UNATTENDED_PLAIN));
        // Unattended with a passphrase file: its first line, by the rules.
        let dir = std::env::temp_dir().join(format!("embra-install-pass-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("pass");
        std::fs::write(&file, "a rig's passphrase\nanything after\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let wanted = Wanted { yes: true, passphrase_file: Some(&path), ..Default::default() };
        assert_eq!(encryption_choice(wanted, &mut Operator::scripted(&[])).unwrap().unwrap().as_bytes(), b"a rig's passphrase");
        std::fs::write(&file, "short\n").unwrap();
        assert!(encryption_choice(wanted, &mut Operator::scripted(&[])).is_err(), "the rules hold for a file too");
        std::fs::remove_dir_all(&dir).unwrap();
        // The question comes after the plan and before the phases.
        let src = include_str!("install.rs");
        let cmd = &src[src.find("pub fn install_command(").unwrap()..];
        let (planned, asked, phases) = (cmd.find("let plan = match plan(").unwrap(), cmd.find("encryption_choice(wanted, op)").unwrap(), cmd.find("run_phases(&mut real").unwrap());
        assert!(planned < asked && asked < phases);
    }

    #[test]
    fn an_upgrade_of_an_encrypted_disk_takes_the_installed_releases_engine_and_says_so() {
        let mut inst = installed(release("0.22.0", "old0000000"));
        inst.encrypted = true;
        inst.data_engine = None;
        let said = inst.describe("vda");
        assert!(said.contains("STATE and DATA are encrypted: an upgrade asks for no passphrase, and DATA's engine is the installed release's"), "{said}");
        assert!(offer(&inst, &medium(), false).is_ok(), "the engine the release says");
        let mut rocks = inst.clone();
        rocks.releases[0].as_mut().unwrap().engine = "rocksdb".into();
        assert!(offer(&rocks, &medium(), false).unwrap_err().contains("the disk's database is rocksdb"));
    }

    #[test]
    fn an_upgrade_writes_the_other_slot_replaces_the_boot_files_and_stages_it_and_stops_at_the_first_failure() {
        let mut rec = Recording { phases: vec![], fail_at: None };
        let mut op = Operator::scripted(&[]);
        assert_eq!(run_upgrade_phases(&mut rec, "vda", Slot::B, &mut op).unwrap(), "slot B verified");
        assert_eq!(rec.phases, ["hold", "clear-marks", "rootfs", "refresh", "stage", "verify-upgrade"], "no table, no format: the partitions, STATE and DATA stay");
        let text = op.transcript();
        assert!(text.contains("rootfs_b: the medium's rootfs → /dev/vda3"), "{text}");
        assert!(text.contains("→ /dev/vda1; grubenv stays") && text.contains("staged: slot B is pending"), "{text}");

        // Slot A is the second partition, on a disk whose partitions take a `p`.
        let mut op = Operator::scripted(&[]);
        run_upgrade_phases(&mut Recording { phases: vec![], fail_at: None }, "nvme0n1", Slot::A, &mut op).unwrap();
        assert!(op.transcript().contains("rootfs_a: the medium's rootfs → /dev/nvme0n1p2"), "{}", op.transcript());

        // Each failure stops the run and says what the disk boots now.
        for (fail_at, ran, says) in [
            ("hold", &["hold"][..], "nothing was changed"),
            ("clear-marks", &["hold", "clear-marks"], "slot B is as it was"),
            ("rootfs", &["hold", "clear-marks", "rootfs"], "slot B is not staged and the disk boots slot A as before"),
            ("refresh", &["hold", "clear-marks", "rootfs", "refresh"], "slot B is written and verified but not staged"),
            ("stage", &["hold", "clear-marks", "rootfs", "refresh", "stage"], "the disk boots slot A as before"),
        ] {
            let mut rec = Recording { phases: vec![], fail_at: Some(fail_at) };
            let err = run_upgrade_phases(&mut rec, "vda", Slot::B, &mut Operator::scripted(&[])).unwrap_err();
            assert!(err.contains(&format!("{fail_at} refused")) && err.contains(says), "{fail_at}: {err}");
            assert_eq!(rec.phases, ran, "nothing after {fail_at}");
        }
    }

    #[test]
    fn the_installer_prompt_takes_a_number_then_the_device_name_and_anything_else_reboots_without_writing() {
        // A disk without an installation: the number, then the clean
        // install's confirmation, as before the upgrade existed.
        let choose = |disks: &[disks::Disk], answers: &[&str]| {
            let mut op = Operator::scripted(answers);
            let chosen = pick_disk(disks, None, false, &mut op).and_then(|d| plan(&d, &Found::Nothing, &medium(), interactive(), &mut op).map(|p| (d, p)));
            (chosen, op.transcript())
        };
        let disks = vec![disk("sda", 40, None), disk("sdb", 8, Some("holds the installation medium")), disk("vda", 20, None), disk("sdc", 4, Some("too small"))];
        let (chosen, text) = choose(&disks, &["2", "vda"]);
        let (chosen, what) = chosen.expect("chosen");
        assert_eq!((chosen.name.as_str(), what), ("vda", Plan::Clean));
        assert!(text.contains("[1] sda") && text.contains("[2] vda") && text.contains("sdb") && text.contains("holds the installation medium"), "{text}");
        assert!(text.contains("Everything on vda (20.0 GiB, vda model) is erased. Type its name (vda) to confirm: "));
        assert!(!text.contains("upgrade"), "a blank disk is asked nothing about an upgrade: {text}");
        for answers in [&["2", "sda"][..], &["q"], &["3"], &["2"], &[], &["0", "sda"]] {
            assert!(matches!(choose(&disks, answers).0, Err(Outcome::Refused(_))), "{answers:?}");
        }
        assert!(matches!(choose(&[disk("sdc", 4, Some("too small"))], &["1"]).0, Err(Outcome::Refused(_))), "nothing offered");
    }

    #[test]
    fn a_yes_run_names_its_disk_and_asks_nothing_and_an_excluded_disk_is_refused() {
        let disks = vec![disk("sda", 40, None), disk("sdb", 8, Some("holds the installation medium"))];
        let mut op = Operator::scripted(&[]);
        assert_eq!(pick_disk(&disks, Some("sda"), true, &mut op).expect("chosen").name, "sda");
        assert!(!op.transcript().contains('?'), "nothing asked: {}", op.transcript());
        match pick_disk(&disks, Some("sdb"), true, &mut Operator::scripted(&[])) {
            Err(Outcome::Refused(r)) => assert!(r.contains("holds the installation medium"), "{r}"),
            _ => panic!("an excluded disk is refused"),
        }
        assert!(matches!(pick_disk(&disks, Some("sdz"), true, &mut Operator::scripted(&[])), Err(Outcome::Refused(_))));
        assert!(matches!(pick_disk(&disks, None, true, &mut Operator::scripted(&[])), Err(Outcome::Refused(_))), "--yes without --disk");
        // On a blank disk `--yes` is the clean install, with nothing asked.
        let (out, text) = planned(&Found::Nothing, Wanted { disk: Some("vda"), yes: true, ..Default::default() }, &[]);
        assert_eq!(out, Ok(Plan::Clean));
        assert!(!text.contains('?'), "{text}");
    }

    #[test]
    fn a_disk_that_holds_an_installation_is_asked_upgrade_or_clean_install_and_anything_else_changes_nothing() {
        let found = found(installed(release("0.23.0", "old0000000")));
        // The upgrade: `u`, then its own yes.
        let (out, text) = planned(&found, interactive(), &["u", "y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(
            text.contains("vda holds an embraOS installation: slot A holds 0.23.0 (build old0000000, fjall), the default; slot B holds no release."),
            "{text}"
        );
        assert!(text.contains("The medium carries 0.23.1 (build new0000000): newer than slot A's 0.23.0."), "{text}");
        assert!(text.contains("[u] upgrade in place: the medium's OS goes into slot B") && text.contains("STATE and DATA"), "{text}");
        assert!(text.contains("[c] clean install: everything on vda is erased"), "{text}");
        assert!(text.contains("Upgrade in place or clean install? [u/c, q = reboot without installing]: "), "{text}");
        assert!(
            text.contains("Write 0.23.1 (build new0000000) into slot B of vda? Slot B's content (no release) is gone from the first byte; slot A stays as the fallback. [y/N] "),
            "{text}"
        );
        assert!(!text.contains("is erased. Type its name"), "an upgrade asks for no erasure: {text}");

        // The clean install: `c`, then the disk's name, as on a blank disk.
        let (out, text) = planned(&found, interactive(), &["c", "vda"]);
        assert_eq!(out, Ok(Plan::Clean));
        assert!(text.contains("Everything on vda (20.0 GiB, vda model) is erased. Type its name (vda) to confirm: "), "{text}");

        // No default, and every other answer writes nothing.
        for answers in [&[][..], &[""], &["q"], &["y"], &["upgrade"], &["u"], &["u", "n"], &["u", ""], &["c"], &["c", "sda"], &["c", "y"]] {
            let (out, _) = planned(&found, interactive(), answers);
            assert!(matches!(&out, Err(why) if why.contains("nothing was changed")), "{answers:?}: {out:?}");
        }
    }

    #[test]
    fn the_same_version_in_another_build_is_offered_and_its_confirmation_says_so() {
        let found = found(installed(release("0.23.1", "old0000000")));
        let (out, text) = planned(&found, interactive(), &["u", "y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(text.contains("The medium carries 0.23.1 (build new0000000): the same version as slot A's, another build (slot A holds old0000000)."), "{text}");
        assert!(
            text.contains("Write 0.23.1 (build new0000000) into slot B of vda? It is the same version as slot A's, another build. Slot B's content"),
            "{text}"
        );
        // Unconfirmed, it is not written.
        assert!(planned(&found, interactive(), &["u", "n"]).0.is_err());
    }

    #[test]
    fn an_upgrade_goes_into_the_slot_that_is_not_the_default_whatever_that_slot_holds() {
        // Slot B is the default (an update confirmed there), slot A holds the
        // release from before it: the upgrade writes slot A.
        let mut inst = installed(release("0.22.0", "older00000"));
        inst.releases[1] = Some(release("0.23.0", "old0000000"));
        inst.state.stage(Slot::B, "0123456789abcdef".into());
        assert!(inst.state.confirm(Slot::B));
        let (out, text) = planned(&found(inst.clone()), interactive(), &["u", "y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::A }));
        assert!(text.contains("slot A holds 0.22.0 (build older00000, fjall); slot B holds 0.23.0 (build old0000000, fjall), the default."), "{text}");
        assert!(text.contains("into slot A of vda? Slot A's content (0.22.0, build older00000) is gone from the first byte; slot B stays as the fallback."), "{text}");

        // A release staged and not yet tried is in the slot the upgrade
        // writes: it is replaced and staged again, and the line says it.
        let mut inst = installed(release("0.23.0", "old0000000"));
        inst.releases[1] = Some(release("0.23.0", "staged0000"));
        inst.state.stage(Slot::B, "0123456789abcdef".into());
        let (out, text) = planned(&found(inst), interactive(), &["u", "y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(text.contains("slot B holds 0.23.0 (build staged0000, fjall), staged with 3 tries left."), "{text}");
    }

    #[test]
    fn an_upgrade_in_place_is_refused_with_its_reason_and_the_clean_install_stays() {
        let base = || installed(release("0.23.0", "old0000000"));
        let refused = |inst: Installed, m: &InstallManifest, allow_downgrade: bool| offer(&inst, m, allow_downgrade).unwrap_err();

        // An older medium, unless the downgrade is allowed.
        let newer_installed = installed(release("0.24.0", "next000000"));
        let why = refused(newer_installed.clone(), &medium(), false);
        assert!(why.contains("the medium's 0.23.1 is older than slot A's 0.24.0") && why.contains("embra.downgrade=1"), "{why}");
        assert_eq!(offer(&newer_installed, &medium(), true), Ok(Kind::Downgrade));

        // The build that is installed already.
        let why = refused(installed(release("0.23.1", "new0000000")), &medium(), true);
        assert!(why.contains("slot A already holds this build (0.23.1, new0000000)"), "{why}");

        // Another engine: DATA's marker says what the database is, over the release's.
        let mut rocks = base();
        rocks.data_engine = Some("rocksdb".into());
        let why = refused(rocks, &medium(), false);
        assert!(why.contains("the medium is built for the fjall engine and the disk's database is rocksdb"), "{why}");
        let mut marker_agrees = installed(Release { engine: "rocksdb".into(), ..release("0.23.0", "old0000000") });
        marker_agrees.data_engine = Some("fjall".into());
        assert_eq!(offer(&marker_agrees, &medium(), false), Ok(Kind::Newer), "the marker wins over the release's engine");
        let why = refused(installed(Release { engine: "rocksdb".into(), ..release("0.23.0", "old0000000") }), &medium(), false);
        assert!(why.contains("the disk's database is rocksdb"), "without a marker the release's engine: {why}");

        // Another architecture.
        let why = refused(installed(Release { arch: "aarch64".into(), ..release("0.23.0", "old0000000") }), &medium(), false);
        assert!(why.contains("the medium is x86_64 and the installed OS aarch64"), "{why}");

        // Slots too small for the medium's image: the slot that would be written.
        let mut small = base();
        small.slot_bytes = [2048 << 20, 512 << 20];
        let why = refused(small, &medium(), false);
        assert!(why.contains("slot B is 536870912") && why.contains("too small"), "{why}");
        let mut exact = base();
        exact.slot_bytes = [0, 800 << 20];
        assert_eq!(offer(&exact, &medium(), false), Ok(Kind::Newer), "an image the size of the slot fits");

        // DATA has no room for the snapshot of the new release's first boot, which would halt at each of its tries.
        let mut full = base();
        full.no_room = Some("the first boot of a new release takes a snapshot".into());
        assert_eq!(refused(full.clone(), &medium(), false), "the first boot of a new release takes a snapshot");
        // Room is what an operator can make, so it is asked for last: a medium that would be refused with it as well says that.
        full.releases[0] = Some(release("0.24.0", "newer000000"));
        let why = refused(full, &medium(), false);
        assert!(why.contains("is older than slot A's 0.24.0"), "{why}");

        // The default slot could not be booted by the menu the medium installs.
        let mut lacks = base();
        lacks.fallback_lacks = Ok(vec!["boot/ucode.cpio".into(), "boot/firmware.cpio.gz".into()]);
        let why = refused(lacks, &medium(), false);
        assert!(why.contains("slot A has no boot/ucode.cpio, boot/firmware.cpio.gz") && why.contains("fallback"), "{why}");
        // A menu on the medium that cannot be read for that list refuses too: the fallback is not taken on trust.
        let mut unread = base();
        unread.fallback_lacks = Err("/run/embra/media/embraos/esp/EFI/BOOT/grub.cfg: No such file or directory".into());
        let why = refused(unread, &medium(), false);
        assert!(why.contains("the medium's boot menu cannot be read") && why.contains("No such file"), "{why}");

        // The medium's build is in the other slot already, staged and not booted: nothing to write again.
        let mut again = base();
        again.releases[1] = Some(release("0.23.1", "new0000000"));
        again.state.stage(Slot::B, "0123456789abcdef".into());
        let why = refused(again.clone(), &medium(), false);
        assert!(why.contains("slot B already holds this build (0.23.1, new0000000), staged and not confirmed yet"), "{why}");
        // Once that trial has failed, or after a rollback, the slot is no longer staged and the upgrade is offered again.
        again.state.slot_try = None;
        again.state.set_status(Slot::B, SlotStatus::Failed);
        assert_eq!(offer(&again, &medium(), false), Ok(Kind::Newer));

        // The default slot holds no release.
        let mut empty = base();
        empty.releases = [None, Some(release("0.23.0", "old0000000"))];
        let why = refused(empty, &medium(), false);
        assert!(why.contains("slot A, the default, holds no release"), "{why}");

        // A version that does not compare.
        let why = refused(installed(release("nightly", "old0000000")), &medium(), true);
        assert!(why.contains("does not compare"), "{why}");

        // At the prompt the reason is said and the clean install's confirmation follows: no menu.
        let found = found(newer_installed);
        let (out, text) = planned(&found, interactive(), &["vda"]);
        assert_eq!(out, Ok(Plan::Clean));
        assert!(text.contains("An upgrade in place is not offered: the medium's 0.23.1 is older than slot A's 0.24.0"), "{text}");
        assert!(!text.contains("[u]") && text.contains("Everything on vda (20.0 GiB, vda model) is erased. Type its name (vda) to confirm: "), "{text}");
        assert!(planned(&found, interactive(), &["u"]).0.is_err(), "`u` is not the disk's name");
        // With the downgrade allowed it is offered, and both lines say what it is.
        let (out, text) = planned(&found, Wanted { allow_downgrade: true, ..Default::default() }, &["u", "y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(text.contains("The medium carries 0.23.1 (build new0000000): older than slot A's 0.24.0 (embra.downgrade=1 allows it)."), "{text}");
        assert!(text.contains("It is older than slot A's 0.24.0: an older OS halts on a newer knowledge-graph schema"), "{text}");
    }

    #[test]
    fn an_unattended_upgrade_asks_nothing_and_never_becomes_a_clean_install() {
        let unattended = Wanted { disk: Some("vda"), yes: true, upgrade: true, allow_downgrade: false, accept_license: false, passphrase_file: None };
        let (out, text) = planned(&found(installed(release("0.23.0", "old0000000"))), unattended, &[]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(!text.contains('?'), "nothing asked: {text}");
        assert!(text.contains("vda holds an embraOS installation") && text.contains("The medium carries 0.23.1"), "{text}");
        // Another build of the same version is the upgrade a rebuild is: `--yes` covers it.
        let (out, _) = planned(&found(installed(release("0.23.1", "old0000000"))), unattended, &[]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));

        // No installation, an unreadable one, an upgrade that is refused: a refusal each, never the clean install.
        for (found, says) in [
            (Found::Nothing, "it holds no embraOS installation"),
            (Found::Unreadable("grubenv on /dev/vda1: No such file or directory".into()), "its boot state cannot be read"),
            (found(installed(release("0.24.0", "next000000"))), "older than slot A's 0.24.0"),
            (found(installed(release("0.23.1", "new0000000"))), "already holds this build"),
        ] {
            let (out, text) = planned(&found, unattended, &[]);
            let why = out.expect_err("refused");
            assert!(why.starts_with("refused: vda is not upgraded in place: ") && why.contains(says) && why.ends_with("nothing was changed"), "{why}");
            assert!(!text.contains('?'), "{text}");
        }

        // `--upgrade` without `--yes` goes straight to the upgrade's own confirmation.
        let asked = Wanted { disk: Some("vda"), yes: false, upgrade: true, allow_downgrade: false, accept_license: false, passphrase_file: None };
        let found = found(installed(release("0.23.0", "old0000000")));
        let (out, text) = planned(&found, asked, &["y"]);
        assert_eq!(out, Ok(Plan::Upgrade { target: Slot::B }));
        assert!(!text.contains("[u]") && text.contains("into slot B of vda?"), "{text}");
        assert!(planned(&found, asked, &["n"]).0.is_err() && planned(&found, asked, &[]).0.is_err());
    }

    #[test]
    fn an_unattended_clean_install_stays_one_on_a_disk_that_holds_an_installation() {
        // `embra.install=<disk>` erased the disk before the upgrade existed, and still does.
        let unattended = Wanted { disk: Some("vda"), yes: true, upgrade: false, allow_downgrade: false, accept_license: false, passphrase_file: None };
        let (out, text) = planned(&found(installed(release("0.23.0", "old0000000"))), unattended, &[]);
        assert_eq!(out, Ok(Plan::Clean));
        assert!(!text.contains('?'), "nothing asked: {text}");
        assert!(text.contains("vda holds an embraOS installation") && text.contains("--yes without --upgrade: the installation on vda is erased"), "{text}");
        // An installation whose boot state cannot be read is said, and the clean install's confirmation follows.
        let (out, text) = planned(&Found::Unreadable("grubenv on /dev/vda1: Input/output error".into()), interactive(), &["vda"]);
        assert_eq!(out, Ok(Plan::Clean));
        assert!(text.contains("vda carries the embraOS partitions, but its boot state cannot be read: grubenv on /dev/vda1: Input/output error"), "{text}");
    }

    #[test]
    fn the_files_the_boot_menu_reads_from_a_slot_are_the_ones_its_boot_slot_names() {
        // The template the medium's grub.cfg is rendered from: the kernel
        // (its name a placeholder there) and the three initrds, in the
        // order boot_slot loads them.
        let template = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).expect("grub.cfg.in");
        assert_eq!(
            slot_files_of_menu(&template),
            ["boot/@KERNEL_IMAGE@", "boot/ucode.cpio", "boot/firmware.cpio.gz", "boot/initramfs.cpio.gz"],
            "boot_slot names what it reads from a slot as \"$2/boot/<file>\"; the installer reads the medium's menu for that list"
        );
        // Rendered, quoted or not, named twice, and never from a comment.
        let menu = "# linux \"$2/boot/old\"\n    linux \"$2/boot/bzImage\" quiet embra.slot=$1\n    initrd $2/boot/ucode.cpio \"$2/boot/initramfs.cpio.gz\"\n    initrd \"$2/boot/ucode.cpio\"\n";
        assert_eq!(slot_files_of_menu(menu), ["boot/bzImage", "boot/ucode.cpio", "boot/initramfs.cpio.gz"]);
        assert!(slot_files_of_menu("menuentry \"x\" { linux /boot/bzImage }\n").is_empty(), "a menu that names no slot file");
    }

    #[test]
    fn the_medium_s_mount_source_is_read_from_proc_mounts() {
        let mounts = "tmpfs /run tmpfs rw 0 0\n/dev/sr0 /run/embra/media iso9660 ro 0 0\n/dev/vda2 / squashfs ro 0 0\n";
        assert_eq!(mount_source(mounts, "/run/embra/media").as_deref(), Some("/dev/sr0"));
        assert_eq!(mount_source(mounts, "/mnt"), None);
    }
}
