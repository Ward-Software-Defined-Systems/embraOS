//! The update: the signed manifest checked against this release, the slot
//! image streamed into the inactive partition and verified, the slot
//! staged in grubenv for GRUB to try; the status; the rollback.

use std::io::Write;
use std::path::Path;

use embra_boot::{BootState, BootStatus, Release, Slot, SlotStatus, esp, partitions, slot};

use crate::fetch;
use crate::manifest::{self, Manifest, Verdict};
use crate::pubkey;
use crate::slot as slot_io;
use crate::source::{self, Source};
use crate::Outcome;

fn mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// What `check` establishes before anything is written.
pub struct Checked {
    pub manifest: Manifest,
    pub verdict: Verdict,
    pub source: Source,
    /// The release this machine runs, as the verdict compared it.
    pub release: Release,
    /// The slot an apply would write and its size, when it could be read.
    pub room: Option<Room>,
}

impl Checked {
    /// The sentence that a newer release does not fit this disk's slots,
    /// when it does not. `None` when it fits, when the room could not be
    /// read, and for every other verdict, which offers nothing to apply.
    pub fn does_not_fit(&self) -> Option<String> {
        let room = self.room?;
        (self.verdict == Verdict::Newer && self.manifest.rootfs.size > room.bytes)
            .then(|| too_large_for_slot(self.manifest.rootfs.size, room.slot, room.bytes))
    }
}

/// The slot an apply writes, and the size of its partition: the room a
/// release has on this disk. A slot's size is fixed on the disk that carries
/// it, set when the disk was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub slot: Slot,
    pub bytes: u64,
}

/// The room of the slot that is not running. `None` where it cannot be
/// read (a boot with no slot on its kernel line, no partition of that name,
/// a size that could not be read): the check then says nothing of the fit,
/// and an apply reads the partition itself before it writes.
fn room_of_other_slot() -> Option<Room> {
    let slot = BootStatus::read()?.slot?.other();
    let dev = partitions::find_partition_beside_root(slot.partition_name())?;
    let bytes = partitions::size_bytes(&dev).ok()?;
    Some(Room { slot, bytes })
}

/// Why a release cannot go into a slot of this disk, and the way onto it:
/// the one sentence of the check and of an apply's refusal. A clean install
/// erases STATE and DATA, so the backup goes off the machine before it and
/// comes back after.
pub fn too_large_for_slot(image: u64, slot: Slot, room: u64) -> String {
    format!(
        "the release's image is {image} bytes and slot {slot} is {room}: this disk's slots are too small for it. \
         It goes onto this machine by a clean install from its installer medium: download a backup of STATE and DATA \
         first (/backup), then upload it and restore it at the first boot"
    )
}

pub fn keys() -> Vec<[u8; 32]> {
    pubkey::load_keys(&[Path::new(pubkey::SHIPPED_KEYS), Path::new(pubkey::STATE_KEYS)])
}

fn data_engine() -> Option<String> {
    std::fs::read_to_string("/embra/data/wardsondb/.engine").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Fetch and verify the manifest at the source; print what was found.
pub fn check(source_flag: Option<&str>, tag: Option<&str>, out: &mut impl Write) -> Result<Checked, Outcome> {
    let refused = |msg: String| Outcome::Refused(msg);
    let keys = keys();
    if keys.is_empty() {
        return Err(refused("refused: no release signing key is installed; the image ships one at /usr/share/embra/update-signing.pub, or the operator's goes to /embra/state/update-signing.pub".into()));
    }
    let release = Release::read().map_err(|e| refused(format!("refused: this is not an embraOS slot ({e})")))?;
    let source = source::resolve(source_flag, tag, Path::new(source::STATE_SOURCE_FILE)).map_err(|e| refused(format!("refused: {e}")))?;
    let engine = data_engine();
    let client = fetch::client().map_err(|e| refused(format!("refused: {e}")))?;
    let manifest_url = source.manifest_url(&release.arch, engine.as_deref().unwrap_or(&release.engine));
    let _ = writeln!(out, "source: {}", source.base);
    let bytes = fetch::get_small(&client, &manifest_url, fetch::SMALL_MAX)
        .map_err(|e| refused(format!("update check failed: {e}; no manifest for {}-{} is published at this source", release.arch, engine.as_deref().unwrap_or(&release.engine))))?;
    let sig = fetch::get_small(&client, &source.signature_url(&release.arch, engine.as_deref().unwrap_or(&release.engine)), fetch::SMALL_MAX)
        .map_err(|e| refused(format!("update check failed: {e}")))?;
    let sig = String::from_utf8_lossy(&sig).to_string();
    let manifest = manifest::verify(&bytes, &sig, &keys).map_err(|e| refused(format!("refused: {e}")))?;
    let verdict = manifest::compare(&release, engine.as_deref(), &manifest);
    let _ = writeln!(out, "running: {} ({}) {} {}{}", release.version, release.build_id, release.arch, release.engine, engine.as_ref().filter(|e| **e != release.engine).map(|e| format!(" (DATA holds a {e} database)")).unwrap_or_default());
    let _ = writeln!(
        out,
        "available: {} ({}) schema {} kernel {}, {} MB, built {}; signature verified",
        manifest.version, manifest.build_id, manifest.schema_version, manifest.kernel, mb(manifest.rootfs.size), manifest.built
    );
    if !manifest.notes_url.is_empty() {
        let _ = writeln!(out, "notes: {}", manifest.notes_url);
    }
    let room = room_of_other_slot();
    Ok(Checked { manifest, verdict, source, release, room })
}

/// The check as one object, the form the brain reads (`check --json`): the
/// verdict by a word, the release this machine runs, the one the source
/// publishes, and the source without any credentials it carries. A newer
/// release larger than the slot an apply would write is `does_not_fit`,
/// with the sentence an apply refuses it with. The object exists only for a
/// manifest whose signature was verified: a check that fails before that
/// prints no object, and its reason is the last stderr line.
pub fn check_json(checked: &Checked) -> serde_json::Value {
    let too_large = checked.does_not_fit();
    let (verdict, reason) = match (&checked.verdict, &too_large) {
        (_, Some(why)) => ("does_not_fit", Some(why.as_str())),
        (Verdict::Newer, None) => ("newer", None),
        (Verdict::SameBuild, None) => ("same_build", None),
        (Verdict::SameVersionOtherBuild, None) => ("same_version_other_build", None),
        (Verdict::Older, None) => ("older", None),
        (Verdict::Mismatch(why), None) => ("mismatch", Some(why.as_str())),
    };
    serde_json::json!({
        "verdict": verdict,
        "reason": reason,
        "running": {
            "version": checked.release.version,
            "build_id": checked.release.build_id,
            "arch": checked.release.arch,
            "engine": checked.release.engine,
        },
        "available": {
            "version": checked.manifest.version,
            "build_id": checked.manifest.build_id,
            "built": checked.manifest.built,
            "notes_url": checked.manifest.notes_url,
        },
        "source": checked.source.shown(),
    })
}

/// `check` as a command: the verdict and the next action, and its exit code.
/// With `json` the object is all that is printed, under the same exit codes:
/// 0 for a newer release this disk can take, 3 for nothing to do, 2 for a
/// release that is not this machine's or does not fit its slots.
pub fn check_command(source_flag: Option<&str>, tag: Option<&str>, json: bool, out: &mut impl Write) -> Outcome {
    if json {
        let checked = match check(source_flag, tag, &mut std::io::sink()) {
            Ok(c) => c,
            Err(o) => return o,
        };
        let _ = writeln!(out, "{}", check_json(&checked));
        return json_outcome(&checked);
    }
    let checked = match check(source_flag, tag, out) {
        Ok(c) => c,
        Err(o) => return o,
    };
    verdict_outcome(&checked, out)
}

/// The exit code beside the object of `check --json`.
fn json_outcome(checked: &Checked) -> Outcome {
    if let Some(why) = checked.does_not_fit() {
        return Outcome::Refused(format!("refused: {why}"));
    }
    match &checked.verdict {
        Verdict::Newer => Outcome::Done,
        Verdict::Mismatch(why) => Outcome::Refused(format!("refused: {why}")),
        Verdict::SameBuild | Verdict::SameVersionOtherBuild | Verdict::Older => Outcome::Nothing(String::new()),
    }
}

/// The verdict as the command says it, with the next action.
fn verdict_outcome(checked: &Checked, out: &mut impl Write) -> Outcome {
    if let Some(why) = checked.does_not_fit() {
        return Outcome::Refused(format!("refused: {why}"));
    }
    match &checked.verdict {
        Verdict::Newer => {
            let _ = writeln!(out, "verdict: an update is available — embra-update apply (or /update apply) stages it into the inactive slot");
            Outcome::Done
        }
        Verdict::SameBuild => Outcome::Nothing("verdict: this build is running; nothing to do".into()),
        Verdict::SameVersionOtherBuild => Outcome::Nothing(format!("verdict: the same version, another build ({}); apply only if you meant to", checked.manifest.build_id)),
        Verdict::Older => Outcome::Nothing("verdict: the source's release is older than this one; apply takes --allow-downgrade".into()),
        Verdict::Mismatch(why) => Outcome::Refused(format!("refused: {why}")),
    }
}

/// Whether this boot is a trial that has not confirmed yet. A trial that
/// confirmed in this boot (embrad's `confirmed=yes`) made its slot the
/// default, and the next release is staged as from any boot.
fn trial_unconfirmed(status: &BootStatus) -> bool {
    status.trial && status.confirmed != "yes"
}

/// Why a slot that is staged and not yet tried is neither written over by
/// an apply nor made the default by a rollback, and the way that works: no
/// command takes a staging back, and a reboot tries it.
fn staged_untried(other: Slot, booted: Slot) -> String {
    format!("slot {other} is staged and not yet tried: a reboot tries it, and GRUB comes back to slot {booted} if it does not come up")
}

/// Where the inactive slot is and whether it may be written over.
struct Target {
    booted: Slot,
    other: Slot,
    dev: std::path::PathBuf,
    esp: std::path::PathBuf,
}

fn target(status: &BootStatus) -> Result<Target, String> {
    let booted = status.slot.ok_or("this boot has no slot on its kernel line (the direct-kernel path), so there is no inactive slot to write")?;
    let other = booted.other();
    if status.pending == Some(other) || status.status_of(other) == Some(SlotStatus::Pending) {
        return Err(format!("{}; once it has confirmed, an apply writes slot {booted}", staged_untried(other, booted)));
    }
    if trial_unconfirmed(status) || status.pending == Some(booted) {
        return Err("this boot is a trial of a staged slot; let it confirm (every service healthy) before staging another release".into());
    }
    let dev = partitions::find_partition_beside_root(other.partition_name()).ok_or_else(|| format!("no partition named {}", other.partition_name()))?;
    let esp = partitions::find_partition_beside_root(slot::ESP_PARTITION).ok_or_else(|| format!("no partition named {}", slot::ESP_PARTITION))?;
    Ok(Target { booted, other, dev, esp })
}

/// `apply`: check, the preconditions, the write, the staging.
pub fn apply_command(
    source_flag: Option<&str>,
    tag: Option<&str>,
    yes: bool,
    console: bool,
    allow_downgrade: bool,
    out: &mut crate::console::Operator,
) -> Outcome {
    let checked = match check(source_flag, tag, out) {
        Ok(c) => c,
        Err(o) => return o,
    };
    match &checked.verdict {
        Verdict::Newer => {}
        Verdict::Older if allow_downgrade => {
            let _ = writeln!(out, "verdict: older than this release; applied on --allow-downgrade");
        }
        Verdict::Older => return Outcome::Refused("refused: the source's release is older than this one (--allow-downgrade overrides)".into()),
        Verdict::SameBuild => return Outcome::Nothing("this build is running; nothing to do".into()),
        Verdict::SameVersionOtherBuild if allow_downgrade => {
            let _ = writeln!(out, "verdict: the same version, another build; applied on --allow-downgrade");
        }
        Verdict::SameVersionOtherBuild => {
            return Outcome::Refused(format!("refused: the same version, another build ({}); --allow-downgrade applies it anyway", checked.manifest.build_id));
        }
        Verdict::Mismatch(why) => return Outcome::Refused(format!("refused: {why}")),
    }
    let Some(status) = BootStatus::read() else {
        return Outcome::Refused("refused: no boot status (/run/embra/boot-status); is this embraOS, booted through GRUB?".into());
    };
    let target = match target(&status) {
        Ok(t) => t,
        Err(e) => return Outcome::Refused(format!("refused: {e}")),
    };
    let slot_bytes = match partitions::size_bytes(&target.dev) {
        Ok(b) => b,
        Err(e) => return Outcome::Refused(format!("refused: the size of {} could not be read: {e}", target.dev.display())),
    };
    if checked.manifest.rootfs.size > slot_bytes {
        return Outcome::Refused(format!("refused: {}", too_large_for_slot(checked.manifest.rootfs.size, target.other, slot_bytes)));
    }
    if !yes && !console {
        return Outcome::Refused(format!(
            "refused: --yes to write {} ({}) into slot {} ({}); the slot's previous content is gone from the first byte",
            checked.manifest.version, checked.manifest.build_id, target.other, target.dev.display()
        ));
    }
    if console && !yes {
        let answer = out.ask(&format!(
            "Apply {} to slot {} ({})? The slot's previous content is gone from the first byte. [y/N] ",
            checked.manifest.version, target.other, target.dev.display()
        ));
        if !crate::console::confirmed(answer.as_deref()) {
            return Outcome::Refused("apply: not confirmed; nothing was changed".into());
        }
    }
    let client = match fetch::client() {
        Ok(c) => c,
        Err(e) => return Outcome::Refused(format!("refused: {e}")),
    };
    let url = checked.source.rootfs_url(&checked.manifest.rootfs.file);
    let _ = writeln!(out, "download: {} ({} MB) → slot {} ({})", checked.manifest.rootfs.file, mb(checked.manifest.rootfs.size), target.other, target.dev.display());
    let mut body = match fetch::open(&client, &url) {
        Ok(r) => r,
        Err(e) => return Outcome::Refused(format!("download failed before anything was written: {e}")),
    };
    let size = checked.manifest.rootfs.size;
    let step = (size / 10).max(1);
    let mut next_mark = step;
    let total_mb = mb(size);
    let written = slot_io::write_image(&mut body, &target.dev, size, &checked.manifest.rootfs.sha256, |done| {
        if done >= next_mark {
            let _ = writeln!(out, "download: {}/{} MB", mb(done), total_mb);
            let _ = out.flush();
            next_mark += step;
        }
    });
    if let Err(e) = written {
        return Outcome::Failed(format!("{e}; GRUB will not boot slot {} (it is not staged)", target.other));
    }
    let _ = writeln!(out, "verify: sha256 matches the signed manifest (streamed and read back)");
    let other = target.other;
    if let Some(refusal) = unlock_refusal(
        crate::encrypt::this_machine_is_encrypted(),
        || slot_io::missing_files(other, &target.dev, &[crate::encrypt::UNLOCKS.to_string()]),
        other,
        &format!("{} {}", checked.manifest.version, checked.manifest.build_id),
    ) {
        return Outcome::Refused(format!("{refusal}; it is written but not staged, and GRUB will not boot it"));
    }
    // A fresh staging for this one: its trial's snapshot is taken once for
    // it, whatever an earlier staging of the same release took.
    let staging = match embra_boot::state::new_staging() {
        Ok(staging) => staging,
        Err(e) => return Outcome::Failed(format!("the image is in slot {other} and verified, but no staging could be drawn ({e}); GRUB will not boot it (it is not staged)")),
    };
    let staged = esp::with_env_mut(&target.esp, |env| {
        let mut st = BootState::from_env(env);
        st.stage(other, staging);
        st.apply(env).map(|()| st)
    });
    match staged {
        Ok(Ok(st)) => {
            let _ = writeln!(
                out,
                "staged: slot {other} holds {} ({}), pending with {} tries; slot {} stays the default until it confirms. Reboot to apply; GRUB falls back to slot {} if the new release does not come up",
                checked.manifest.version, checked.manifest.build_id, st.tries_left, target.booted, target.booted
            );
            put_state_on_record(out, &st);
            Outcome::Done
        }
        Ok(Err(e)) => Outcome::Failed(format!("the image is in slot {other} and verified, but grubenv could not be written: {e}")),
        Err(e) => Outcome::Failed(format!("the image is in slot {other} and verified, but the ESP could not be written: {e}")),
    }
}

/// `status`: the boot status and what each slot holds.
pub fn status_command(out: &mut impl Write) -> Outcome {
    let Some(status) = BootStatus::read() else {
        return Outcome::Refused("no boot status (/run/embra/boot-status); is this embraOS, booted through GRUB?".into());
    };
    let _ = writeln!(out, "slots: {}", status.summary());
    let _ = writeln!(out, "confirmed: {}", status.confirmed);
    for s in [Slot::A, Slot::B] {
        let line = if Some(s) == status.slot {
            match Release::read() {
                Ok(r) => format!("{} ({}, {}, {})", r.version, r.build_id, r.arch, r.engine),
                Err(e) => format!("unreadable: {e}"),
            }
        } else {
            match partitions::find_partition_beside_root(s.partition_name()) {
                Some(dev) => match slot_io::release_of(s, &dev) {
                    Ok(Some(r)) => format!("{} ({}, {}, {})", r.version, r.build_id, r.arch, r.engine),
                    Ok(None) => "empty or unreadable".to_string(),
                    Err(e) => format!("unreadable: {e}"),
                },
                None => "no partition".to_string(),
            }
        };
        let mark = status.status_of(s).map(|st| st.as_str()).filter(|t| !t.is_empty()).map(|t| format!(" [{t}]")).unwrap_or_default();
        let booted = if Some(s) == status.slot { " (booted)" } else { "" };
        let _ = writeln!(out, "slot {s}: {line}{mark}{booted}");
    }
    let _ = writeln!(out, "boot menu: {}", crate::boot_menu::standing_words(&crate::boot_menu::standing()));
    Outcome::Done
}

/// `rollback`: the other slot becomes the default again; the reboot is separate.
pub fn rollback_command(out: &mut impl Write) -> Outcome {
    let Some(status) = BootStatus::read() else {
        return Outcome::Refused("no boot status (/run/embra/boot-status); is this embraOS, booted through GRUB?".into());
    };
    let Some(booted) = status.slot else {
        return Outcome::Refused("refused: this boot has no slot on its kernel line, so there is no other slot".into());
    };
    let other = booted.other();
    let Some(dev) = partitions::find_partition_beside_root(other.partition_name()) else {
        return Outcome::Refused(format!("refused: no partition named {}", other.partition_name()));
    };
    let release = match slot_io::release_of(other, &dev) {
        Ok(Some(r)) => r,
        Ok(None) => return Outcome::Refused(format!("refused: slot {other} holds no release to roll back to")),
        Err(e) => return Outcome::Refused(format!("refused: slot {other} could not be read: {e}")),
    };
    if status.status_of(other) == Some(SlotStatus::Pending) || status.pending == Some(other) {
        return Outcome::Refused(format!("refused: {}; once it has confirmed, a rollback brings slot {booted} back", staged_untried(other, booted)));
    }
    if let Some(refusal) = unlock_refusal(
        crate::encrypt::this_machine_is_encrypted(),
        || slot_io::missing_files(other, &dev, &[crate::encrypt::UNLOCKS.to_string()]),
        other,
        &format!("{} {}", release.version, release.build_id),
    ) {
        return Outcome::Refused(refusal);
    }
    let Some(esp_dev) = partitions::find_partition_beside_root(slot::ESP_PARTITION) else {
        return Outcome::Refused(format!("refused: no partition named {}", slot::ESP_PARTITION));
    };
    match esp::with_env_mut(&esp_dev, |env| {
        let mut st = BootState::from_env(env);
        st.activate(other);
        st.apply(env).map(|()| st)
    }) {
        Ok(Ok(st)) => {
            let _ = writeln!(out, "slot {other} ({} {}) is the default again; reboot to boot it", release.version, release.build_id);
            put_state_on_record(out, &st);
            Outcome::Done
        }
        Ok(Err(e)) => Outcome::Failed(format!("grubenv could not be written: {e}")),
        Err(e) => Outcome::Failed(format!("the ESP could not be written: {e}")),
    }
}

/// The state just written to GRUB's block, in the running boot's status
/// file: `/update status` says it, and an apply or a rollback later in the
/// same boot checks against it (a rollback refuses a slot staged and not
/// yet tried). A failure is said; what was written stays written.
fn put_state_on_record(out: &mut impl Write, st: &BootState) {
    if let Err(e) = embra_boot::status::record_state(st) {
        let _ = writeln!(out, "note: the boot status could not be brought up to date ({e}): until the next boot, /update status shows the slots as this boot found them");
    }
}

/// On a machine whose STATE and DATA are encrypted, a slot whose release
/// cannot open them (its root holds no cryptsetup) would not start: it is
/// never made the default, by a rollback or by an update's stage. `None`
/// on a machine that is not encrypted, or for a slot that can.
fn unlock_refusal(encrypted: bool, missing: impl FnOnce() -> Result<Vec<String>, String>, slot: Slot, release: &str) -> Option<String> {
    if !encrypted {
        return None;
    }
    match missing() {
        Ok(m) if m.is_empty() => None,
        Ok(_) => Some(format!("refused: STATE and DATA are encrypted, and slot {slot} holds embraOS {release}, which cannot open them: it would not start")),
        Err(e) => Some(format!("refused: STATE and DATA are encrypted, and slot {slot} could not be read to see whether it can open them: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::test_support::{key_pair, sample, sign_b64};

    #[test]
    fn a_rollback_to_a_release_that_cannot_unlock_is_refused_on_an_encrypted_machine() {
        let without = || Ok(vec![crate::encrypt::UNLOCKS.to_string()]);
        let with = || Ok(Vec::new());
        let refused = unlock_refusal(true, without, Slot::B, "0.30.0 abc").expect("refused");
        assert!(refused.contains("slot b holds embraOS 0.30.0 abc, which cannot open them"), "{refused}");
        assert_eq!(unlock_refusal(true, with, Slot::B, "0.31.0 def"), None, "a release that can");
        assert_eq!(unlock_refusal(false, || panic!("not read on a machine that is not encrypted"), Slot::B, "x"), None);
        assert!(unlock_refusal(true, || Err("no filesystem".into()), Slot::A, "x").is_some_and(|r| r.contains("could not be read")));
        // Both commands ask before the ESP is written: the rollback before it
        // activates the slot, the update before it stages the slot it wrote.
        let src = include_str!("update.rs");
        for (start, write) in [("pub fn rollback_command(", "st.activate(other);"), ("pub fn apply_command(", "st.stage(other, staging);")] {
            let body = &src[src.find(start).expect(start)..];
            let asked = body.find("unlock_refusal(").expect("asked");
            assert!(asked < body.find(write).expect(write), "{start}: asked before {write}");
        }
    }

    /// A slot staged and not yet tried (in the boot that staged it, now that
    /// the boot status says so, or in any later one) is written over by no
    /// apply and made the default by no rollback; each refusal names the
    /// way that works, and neither sends the operator to the other command.
    #[test]
    fn a_staged_slot_is_refused_with_the_way_that_works() {
        let status = BootStatus::parse("slot=a\ntrial=0\nconfirmed=not-needed\nactive=a\ntry=b\ntries_left=3\nslot_a_status=ok\nslot_b_status=pending\n");
        let refused = target(&status).err().expect("refused");
        assert!(refused.starts_with("slot b is staged and not yet tried: a reboot tries it, and GRUB comes back to slot a if it does not come up"), "{refused}");
        assert!(!refused.contains("rollback") && !refused.contains("confirm this boot"), "{refused}");
        let src = include_str!("update.rs");
        let rollback = &src[src.find("pub fn rollback_command(").unwrap()..];
        assert!(rollback[..rollback.find("\n}\n").unwrap()].contains("staged_untried(other, booted)"), "the rollback says the same");
        assert!(!src.contains(&["or apply", " again"].concat()), "no refusal sends the operator to the other command");
    }

    /// Both writes of GRUB's block in a running boot put the new state on
    /// record after the write (`embra_boot::status::record_state`):
    /// `/update status` says it, and a rollback in the boot that staged a
    /// slot finds that slot staged and refuses it.
    #[test]
    fn both_writes_of_the_block_put_the_new_state_on_record() {
        let src = include_str!("update.rs");
        for (start, write) in [("pub fn rollback_command(", "st.activate(other);"), ("pub fn apply_command(", "st.stage(other, staging);")] {
            let body = &src[src.find(start).expect(start)..];
            let body = &body[..body.find("\n}\n").expect("the function's end")];
            let wrote = body.find(write).expect(write);
            let recorded = body.find("put_state_on_record(out, &st);").unwrap_or_else(|| panic!("{start}: puts the state on record"));
            assert!(wrote < recorded, "{start}: on record after {write}");
        }
        let helper = &src[src.find("fn put_state_on_record(").expect("the helper")..];
        assert!(helper[..helper.find("\n}\n").unwrap()].contains("embra_boot::status::record_state(st)"));
    }

    fn checked(running: (&str, &str), published: (&str, &str), base: &str) -> Checked {
        let (kp, public) = key_pair();
        let bytes = sample(published.0, published.1, "x86_64", "fjall").into_bytes();
        let manifest = manifest::verify(&bytes, &sign_b64(&kp, &bytes), &[public]).unwrap();
        let release = Release::parse(&format!("VERSION={}\nBUILD_ID={}\nARCH=x86_64\nENGINE=fjall\nBUILT=now\n", running.0, running.1)).unwrap();
        let verdict = manifest::compare(&release, None, &manifest);
        Checked { manifest, verdict, source: Source { base: base.to_string() }, release, room: None }
    }

    /// The brain reads this object and nothing else of a check: each verdict
    /// has its word, and both releases are named by version and build.
    #[test]
    fn the_object_names_the_verdict_by_a_word_and_both_releases() {
        let base = "https://github.com/Ward-Software-Defined-Systems/embraOS/releases/latest/download";
        let newer = check_json(&checked(("0.24.0-phase2", "aaa"), ("0.25.0-phase2", "bbb"), base));
        assert_eq!(newer["verdict"], "newer");
        assert_eq!(newer["reason"], serde_json::Value::Null);
        assert_eq!(newer["running"], serde_json::json!({"version": "0.24.0-phase2", "build_id": "aaa", "arch": "x86_64", "engine": "fjall"}));
        assert_eq!(newer["available"]["version"], "0.25.0-phase2");
        assert_eq!(newer["available"]["build_id"], "bbb");
        assert_eq!(newer["available"]["built"], "2026-11-05T10:12:00Z");
        assert_eq!(newer["available"]["notes_url"], "https://example/notes");
        assert_eq!(newer["source"], base);
        for (running, published, word) in [
            (("0.25.0-phase2", "bbb"), ("0.25.0-phase2", "bbb"), "same_build"),
            (("0.25.0-phase2", "ccc"), ("0.25.0-phase2", "bbb"), "same_version_other_build"),
            (("0.26.0-phase2", "ddd"), ("0.25.0-phase2", "bbb"), "older"),
        ] {
            assert_eq!(check_json(&checked(running, published, base))["verdict"], word, "{running:?} against {published:?}");
        }
        // A release for another machine: the word, and why.
        let mut other = checked(("0.24.0-phase2", "aaa"), ("0.25.0-phase2", "bbb"), base);
        other.verdict = manifest::compare(&Release::parse("VERSION=0.24.0-phase2\nBUILD_ID=aaa\nARCH=aarch64\nENGINE=fjall\nBUILT=now\n").unwrap(), None, &other.manifest);
        let object = check_json(&other);
        assert_eq!(object["verdict"], "mismatch");
        assert!(object["reason"].as_str().unwrap().contains("aarch64"), "{object}");
    }

    /// A newer release larger than the slot an apply would write is no
    /// "newer": the check names it by its own word, with the sentence an
    /// apply refuses it with, exits 2, and offers no apply. A release that
    /// fills the slot exactly fits; a room that could not be read says
    /// nothing of the fit; the verdicts that offer nothing keep their words.
    #[test]
    fn a_newer_release_larger_than_the_slot_does_not_fit_and_the_way_onto_it_is_said() {
        let base = "https://github.com/Ward-Software-Defined-Systems/embraOS/releases/latest/download";
        let mut c = checked(("0.24.0-phase2", "aaa"), ("0.25.0-phase2", "bbb"), base);
        let image = c.manifest.rootfs.size;
        c.room = Some(Room { slot: Slot::B, bytes: image - 1 });
        let object = check_json(&c);
        assert_eq!(object["verdict"], "does_not_fit");
        let reason = object["reason"].as_str().unwrap().to_string();
        assert_eq!(reason, too_large_for_slot(image, Slot::B, image - 1));
        for words in [format!("{image} bytes"), format!("slot {} is {}", Slot::B, image - 1), "clean install".into(), "installer medium".into(), "backup".into(), "restore".into()] {
            assert!(reason.contains(&words), "{words:?} not in {reason}");
        }
        assert!(!reason.contains("apply"), "the way onto it is no apply: {reason}");
        assert!(matches!(json_outcome(&c), Outcome::Refused(m) if m == format!("refused: {reason}")));
        let mut said = Vec::new();
        assert!(matches!(verdict_outcome(&c, &mut said), Outcome::Refused(m) if m == format!("refused: {reason}")));
        assert!(said.is_empty(), "nothing offers an apply: {}", String::from_utf8_lossy(&said));

        // The image that fills the slot exactly fits.
        c.room = Some(Room { slot: Slot::B, bytes: image });
        assert_eq!(check_json(&c)["verdict"], "newer");
        assert!(matches!(json_outcome(&c), Outcome::Done));
        let mut said = Vec::new();
        assert!(matches!(verdict_outcome(&c, &mut said), Outcome::Done));
        assert!(String::from_utf8_lossy(&said).contains("an update is available"));
        // A room that could not be read says nothing of the fit.
        c.room = None;
        assert_eq!(check_json(&c)["verdict"], "newer");

        // The verdicts that offer nothing keep their words, too large or not.
        for (running, word) in [(("0.25.0-phase2", "bbb"), "same_build"), (("0.25.0-phase2", "ccc"), "same_version_other_build"), (("0.26.0-phase2", "ddd"), "older")] {
            let mut c = checked(running, ("0.25.0-phase2", "bbb"), base);
            c.room = Some(Room { slot: Slot::A, bytes: 1 });
            assert_eq!(check_json(&c)["verdict"], word, "{running:?}");
            assert!(matches!(json_outcome(&c), Outcome::Nothing(_)), "{running:?}");
        }
    }

    /// An apply refuses a release larger than the slot it would write with
    /// the check's own sentence, read from the partition it writes.
    #[test]
    fn an_apply_refuses_a_release_larger_than_its_slot_with_the_checks_sentence() {
        let source = include_str!("update.rs");
        let apply = &source[source.find("pub fn apply_command(").unwrap()..];
        let apply = &apply[..apply.find("\n}\n").unwrap()];
        assert!(apply.contains("partitions::size_bytes(&target.dev)"), "{apply}");
        assert!(apply.contains("too_large_for_slot(checked.manifest.rootfs.size, target.other, slot_bytes)"), "{apply}");
    }

    /// A trial boot stages nothing until it confirms; once it has, in the same
    /// boot, the next release is staged as from any boot (what refuses then
    /// is the next check, here the partition this test host lacks).
    #[test]
    fn a_trial_blocks_an_apply_until_it_confirms_in_this_boot() {
        let refusal = "this boot is a trial of a staged slot; let it confirm (every service healthy) before staging another release";
        for confirmed in ["pending", "failed: no partition named esp"] {
            let status = BootStatus::parse(&format!("slot=b\ntrial=1\nmode=normal\nconfirmed={confirmed}\n"));
            assert!(trial_unconfirmed(&status), "{confirmed}");
            assert_eq!(target(&status).err().as_deref(), Some(refusal), "{confirmed}");
        }
        let confirmed = BootStatus::parse("slot=b\ntrial=1\nmode=normal\nconfirmed=yes\nactive=b\nslot_a_status=ok\nslot_b_status=ok\n");
        assert!(!trial_unconfirmed(&confirmed));
        let why = target(&confirmed).err().unwrap_or_default();
        assert!(why.starts_with("no partition named"), "{why}");
        // A boot that was no trial never was blocked by this.
        assert!(!trial_unconfirmed(&BootStatus::parse("slot=a\ntrial=0\nmode=normal\nconfirmed=not-needed\n")));
    }

    /// The object goes to the model through the brain's status and its tool:
    /// an operator's own source may carry credentials before its host, and
    /// none of them is in it.
    #[test]
    fn the_object_shows_the_source_without_its_credentials() {
        let object = check_json(&checked(("0.24.0-phase2", "aaa"), ("0.25.0-phase2", "bbb"), "https://deploy:s3cret@mirror.example:8443/embraos/latest"));
        assert_eq!(object["source"], "https://mirror.example:8443/embraos/latest");
        assert!(!object.to_string().contains("s3cret"), "{object}");
    }
}
