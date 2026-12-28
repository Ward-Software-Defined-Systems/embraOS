//! The boot status embrad publishes at `/run/embra/boot-status`, where the
//! status surfaces take the A/B state from (`embra-update status`, the
//! brain's `system_status`): the brain never mounts the ESP, and the updater
//! reads GRUB's block itself before it writes over a slot or makes one the
//! default. Its A/B lines say what the block holds now: embrad writes them
//! from the block once every service is healthy, with what it wrote into
//! the block then (a trial confirmed, a slot marked), and the updater
//! rewrites them ([`record_state`]) when it changes the block in a running
//! boot (a slot about to be written over, a slot staged, the other slot made
//! the default); the boot's own lines (the slot booted, the trial, the mode,
//! the confirmation, the release) stay as embrad wrote them.
//!
//! Beside it, what became of a snapshot or a restore a session scheduled
//! for this boot when it did not run ([`FailedJob`]). `/backup create` and
//! `/backup restore` leave a marker on STATE ([`crate::next_boot`]), and the
//! boot that finds it does the job before the services start. A refusal
//! (DATA without the room, most often) or a failure is said on the boot
//! consoles, which a web console never shows: embrad puts it on record on
//! the boot's own tmpfs as well, and the brain reads it for `/backup status`
//! and tells the first console of it. No record means that nothing was
//! scheduled or that it ran.
//! One writer (embrad, once a boot, before the services) and one parser,
//! this one.
//!
//! And the display console of this boot ([`DisplayConsole`]): the card it
//! is shown on and how it is drawn there. embrad says both while its output
//! is still the boot consoles', before its log file exists, and the display
//! console then covers the banner that repeats them: on a machine without a
//! serial line nothing could be asked afterwards. The record is where the
//! brain reads them for `/status` and `system_status`. One writer (embrad,
//! when it registers the display console, and again when a console on the
//! GPU stopped within its trial) and one parser, this one. No record on a
//! boot without a display console.

use std::io;
use std::path::Path;

use crate::slot::Slot;
use crate::state::{BootState, SlotStatus};

pub const STATUS_PATH: &str = "/run/embra/boot-status";

/// The keys of the status file's A/B lines, in the order they are written.
const STATE_KEYS: [&str; 5] = ["active", "try", "tries_left", "slot_a_status", "slot_b_status"];

/// The status file's A/B lines for `st`: the one renderer of them, for
/// embrad's writes and the updater's.
pub fn state_lines(st: &BootState) -> String {
    format!(
        "active={}\ntry={}\ntries_left={}\nslot_a_status={}\nslot_b_status={}\n",
        st.slot_active,
        st.slot_try.map(|s| s.to_string()).unwrap_or_else(|| "-".into()),
        st.tries_left,
        st.slot_a_status.as_str(),
        st.slot_b_status.as_str(),
    )
}

/// A status file's text with its A/B lines taken from `st`: every other
/// line kept, in its order, and the A/B lines after them, where embrad
/// writes them.
pub fn with_state(text: &str, st: &BootState) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.split_once('=').is_some_and(|(k, _)| STATE_KEYS.contains(&k.trim())) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&state_lines(st));
    out
}

/// `text` written beside `path` and renamed over it, so a reader finds the
/// file before or after the write and never a part of it. The name beside
/// it carries the writer's process id: embrad and the updater each have
/// their own ([`crate::whole`]).
pub fn write_whole(path: &Path, text: &str) -> io::Result<()> {
    crate::whole::write(path, text.as_bytes())
}

/// The A/B state the updater has just written to GRUB's block, put into the
/// status file of the running boot (`path`): what `/update status`,
/// `/status` and `system_status` read. `Ok(false)` when there is no status
/// file (a host that is not embraOS): nothing is written.
pub fn record_state_in(path: &Path, st: &BootState) -> io::Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    write_whole(path, &with_state(&text, st))?;
    Ok(true)
}

/// [`record_state_in`] on the running boot's file.
pub fn record_state(st: &BootState) -> io::Result<bool> {
    record_state_in(Path::new(STATUS_PATH), st)
}

/// The file's fields; the grubenv ones are `None` until embrad read the block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootStatus {
    /// The slot booted (`None` on a boot without `embra.slot=`).
    pub slot: Option<Slot>,
    pub trial: bool,
    pub mode: String,
    pub confirmed: String,
    pub version: Option<String>,
    pub build_id: Option<String>,
    pub engine: Option<String>,
    pub active: Option<Slot>,
    pub pending: Option<Slot>,
    pub tries_left: Option<u8>,
    pub slot_a_status: Option<SlotStatus>,
    pub slot_b_status: Option<SlotStatus>,
}

impl BootStatus {
    pub fn parse(text: &str) -> BootStatus {
        let mut s = BootStatus::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "slot" => s.slot = Slot::parse(v),
                "trial" => s.trial = v == "1",
                "mode" => s.mode = v.to_string(),
                "confirmed" => s.confirmed = v.to_string(),
                "version" => s.version = Some(v.to_string()),
                "build_id" => s.build_id = Some(v.to_string()),
                "engine" => s.engine = Some(v.to_string()),
                "active" => s.active = Slot::parse(v),
                "try" => s.pending = Slot::parse(v),
                "tries_left" => s.tries_left = v.parse().ok(),
                "slot_a_status" => s.slot_a_status = Some(SlotStatus::parse(v)),
                "slot_b_status" => s.slot_b_status = Some(SlotStatus::parse(v)),
                _ => {}
            }
        }
        s
    }

    /// `None` when the file is absent (a development host, or embrad
    /// before `prepare`).
    pub fn read() -> Option<BootStatus> {
        std::fs::read_to_string(STATUS_PATH).ok().map(|t| BootStatus::parse(&t))
    }

    pub fn status_of(&self, slot: Slot) -> Option<SlotStatus> {
        match slot {
            Slot::A => self.slot_a_status,
            Slot::B => self.slot_b_status,
        }
    }

    /// One line for a status surface: `a` / `a (trial)`, the active slot
    /// and a pending one with its tries.
    pub fn summary(&self) -> String {
        let booted = self.slot.map(|s| s.to_string()).unwrap_or_else(|| "-".into());
        let mut out = format!("booted {booted}");
        if self.trial {
            out.push_str(" (trial)");
        }
        if let Some(a) = self.active {
            out.push_str(&format!(", active {a}"));
        }
        if let Some(p) = self.pending {
            out.push_str(&format!(", {p} pending"));
            if let Some(t) = self.tries_left {
                out.push_str(&format!(" ({t} tries left)"));
            }
        }
        out
    }
}

/// The record, on the boot's tmpfs: gone with the boot it speaks of.
pub const FAILED_JOB_PATH: &str = "/run/embra/scheduled-job-failed";

/// The longest reason that is kept, in characters.
pub const REASON_MAX: usize = 600;

/// What was scheduled for a boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Snapshot,
    Restore,
}

impl Job {
    fn word(self) -> &'static str {
        match self {
            Job::Snapshot => "snapshot",
            Job::Restore => "restore",
        }
    }
}

/// A snapshot that was scheduled for this boot and was not taken, or a
/// restore that was not begun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedJob {
    pub job: Job,
    /// The label the snapshot was scheduled with (`manual` for `/backup
    /// create`), or the backup's name.
    pub name: String,
    /// Why, in the updater's words (its last line).
    pub reason: String,
}

impl FailedJob {
    /// The record of a `job` for `name` that ended with `reason`: one line
    /// of printable characters, never empty.
    pub fn new(job: Job, name: &str, reason: &str) -> FailedJob {
        let reason: String = reason.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let reason = if reason.is_empty() { "no reason given".to_string() } else { reason.chars().take(REASON_MAX).collect() };
        FailedJob { job, name: one_word(name, job), reason }
    }

    /// The file's text: three `key=value` lines.
    pub fn text(&self) -> String {
        format!("job={}\nname={}\nreason={}\n", self.job.word(), self.name, self.reason)
    }

    /// The record a file's text holds: the three keys, each once, and no
    /// other line. Anything else is no record.
    pub fn parse(text: &str) -> Option<FailedJob> {
        let (mut job, mut name, mut reason) = (None, None, None);
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            let slot = match key {
                "job" => &mut job,
                "name" => &mut name,
                "reason" => &mut reason,
                _ => return None,
            };
            if slot.replace(value.to_string()).is_some() {
                return None;
            }
        }
        let job = job?;
        let record = FailedJob { job: [Job::Snapshot, Job::Restore].into_iter().find(|known| known.word() == job)?, name: name?, reason: reason? };
        let whole = !record.name.is_empty() && !record.reason.is_empty();
        (whole && FailedJob::new(record.job, &record.name, &record.reason) == record).then_some(record)
    }

    /// Write the record whole: beside its place, then a rename.
    pub fn write_to(&self, path: &Path) -> io::Result<()> {
        crate::whole::write(path, self.text().as_bytes())
    }

    /// The record at `path`; none when the file is absent or is no record.
    pub fn read_from(path: &Path) -> Option<FailedJob> {
        std::fs::read_to_string(path).ok().and_then(|text| FailedJob::parse(&text))
    }

    /// The record of this boot, if what was scheduled for it did not run.
    pub fn read() -> Option<FailedJob> {
        FailedJob::read_from(Path::new(FAILED_JOB_PATH))
    }
}

/// The record of the display console, on the boot's tmpfs.
pub const DISPLAY_CONSOLE_PATH: &str = "/run/embra/display-console";

/// The longest value of that record that is kept, in characters.
pub const DISPLAY_WORDS_MAX: usize = 200;

/// The display console of this boot, in the words embrad's log and banner
/// use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayConsole {
    /// The card it is shown on: `card1 (amdgpu, 0000:c5:00.0)`.
    pub card: String,
    /// How it is drawn there: `drawn on the GPU by Mesa's radeonsi`,
    /// `drawn in software (embra.kioskgpu=off)`.
    pub drawn: String,
    /// What a virtual machine's own card offers its guest, when the card
    /// was asked (`virtual_gpu`): `OpenGL through virgl and no Vulkan`.
    /// None for a machine's own card, which is not asked.
    pub offers: Option<String>,
    /// The GL a console on the GPU draws with, as its renderer named it
    /// once it had started: `virgl (LLVMPIPE …) (Mesa; OpenGL ES 3.2 …)`.
    /// None for a console in software, and until the renderer has said it.
    pub renderer: Option<String>,
}

impl DisplayConsole {
    /// The record of a console on `card`, `drawn` so: each one line of
    /// printable characters, cut, never empty.
    pub fn new(card: &str, drawn: &str) -> DisplayConsole {
        DisplayConsole { card: display_words(card), drawn: display_words(drawn), offers: None, renderer: None }
    }

    /// The same record with what the card offers, a line of the same kind.
    pub fn offering(mut self, offers: &str) -> DisplayConsole {
        self.offers = Some(display_words(offers));
        self
    }

    /// The same record with the GL the console's renderer named, a line of
    /// the same kind.
    pub fn drawing_with(mut self, renderer: &str) -> DisplayConsole {
        self.renderer = Some(display_words(renderer));
        self
    }

    /// The file's text: `key=value` lines, `card` and `drawn`, `offers`
    /// when the card was asked, and `renderer` once the renderer has named
    /// its GL.
    pub fn text(&self) -> String {
        let offers = self.offers.as_ref().map(|o| format!("offers={o}\n")).unwrap_or_default();
        let renderer = self.renderer.as_ref().map(|r| format!("renderer={r}\n")).unwrap_or_default();
        format!("card={}\ndrawn={}\n{offers}{renderer}", self.card, self.drawn)
    }

    /// The record a file's text holds: `card` and `drawn`, each once,
    /// `offers` and `renderer` each once or not at all, and no other line.
    /// A value may hold a `=` of its own (`embra.kioskgpu=off`). Anything
    /// else is no record.
    pub fn parse(text: &str) -> Option<DisplayConsole> {
        let (mut card, mut drawn, mut offers, mut renderer) = (None, None, None, None);
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            let slot = match key {
                "card" => &mut card,
                "drawn" => &mut drawn,
                "offers" => &mut offers,
                "renderer" => &mut renderer,
                _ => return None,
            };
            if slot.replace(value.to_string()).is_some() {
                return None;
            }
        }
        let record = DisplayConsole { card: card?, drawn: drawn?, offers, renderer };
        let whole = |value: &String| !value.is_empty() && display_words(value) == *value;
        let both = whole(&record.card) && whole(&record.drawn);
        (both && record.offers.as_ref().is_none_or(whole) && record.renderer.as_ref().is_none_or(whole)).then_some(record)
    }

    /// Write the record whole: beside its place, then a rename.
    pub fn write_to(&self, path: &Path) -> io::Result<()> {
        crate::whole::write(path, self.text().as_bytes())
    }

    /// The record at `path`; none when the file is absent or is no record.
    pub fn read_from(path: &Path) -> Option<DisplayConsole> {
        std::fs::read_to_string(path).ok().and_then(|text| DisplayConsole::parse(&text))
    }

    /// The record of this boot; none on a boot without a display console.
    pub fn read() -> Option<DisplayConsole> {
        DisplayConsole::read_from(Path::new(DISPLAY_CONSOLE_PATH))
    }
}

/// One value of the display console's record: a line of printable
/// characters, its runs of blanks one space each, cut at
/// [`DISPLAY_WORDS_MAX`], and `unknown` for a text that has none.
fn display_words(text: &str) -> String {
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() { "unknown".to_string() } else { text.chars().take(DISPLAY_WORDS_MAX).collect() }
}

/// A label or a backup's name as the record keeps it: the characters either
/// has (letters, digits, `_`, `.`, `-`; 80 at most), and the job's own word
/// for a text that has none.
fn one_word(name: &str, job: Job) -> String {
    let word: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')).take(80).collect();
    if word.is_empty() { job.word().to_string() } else { word }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_file_reads_back_into_its_fields() {
        let text = "slot=b\ntrial=1\nmode=normal\nconfirmed=yes\nversion=0.24.0-phase2\nbuild_id=abc\narch=x86_64\nengine=fjall\nbuilt=now\nactive=b\ntry=-\ntries_left=0\nslot_a_status=\nslot_b_status=ok\n";
        let s = BootStatus::parse(text);
        assert_eq!(s.slot, Some(Slot::B));
        assert!(s.trial);
        assert_eq!(s.confirmed, "yes");
        assert_eq!(s.version.as_deref(), Some("0.24.0-phase2"));
        assert_eq!(s.engine.as_deref(), Some("fjall"));
        assert_eq!(s.active, Some(Slot::B));
        assert_eq!(s.pending, None);
        assert_eq!(s.tries_left, Some(0));
        assert_eq!(s.status_of(Slot::B), Some(SlotStatus::Ok));
        assert_eq!(s.status_of(Slot::A), Some(SlotStatus::Unknown));
        assert_eq!(s.summary(), "booted b (trial), active b");
        let s = BootStatus::parse("slot=a\ntrial=0\nactive=a\ntry=b\ntries_left=2\nslot_b_status=pending\n");
        assert_eq!(s.summary(), "booted a, active a, b pending (2 tries left)");
        assert_eq!(BootStatus::parse("").summary(), "booted -");
    }

    /// The updater's rewrite after it staged slot b: the A/B lines say the
    /// block, every line of the boot stays as embrad wrote it, and a file
    /// written before the block was read gains the lines.
    #[test]
    fn the_ab_lines_are_taken_from_the_state_and_every_other_line_is_kept() {
        let boot = "slot=a\ntrial=0\nmode=normal\nconfirmed=not-needed\nversion=0.31.0-phase2\nbuild_id=abc\narch=x86_64\nengine=fjall\nbuilt=now\n";
        let found = format!("{boot}active=a\ntry=-\ntries_left=0\nslot_a_status=ok\nslot_b_status=\n");
        let mut st = BootState::from_env(&crate::grubenv::GrubEnv::new());
        st.set_status(Slot::A, SlotStatus::Ok);
        assert_eq!(state_lines(&st), "active=a\ntry=-\ntries_left=0\nslot_a_status=ok\nslot_b_status=\n", "the lines embrad writes");
        assert_eq!(with_state(&found, &st), found, "the same state rewrites nothing");
        st.stage(Slot::B, "0123456789abcdef".into());
        let staged = with_state(&found, &st);
        assert_eq!(staged, format!("{boot}active=a\ntry=b\ntries_left=3\nslot_a_status=ok\nslot_b_status=pending\n"));
        let s = BootStatus::parse(&staged);
        assert_eq!((s.slot, s.trial, s.confirmed.as_str(), s.build_id.as_deref()), (Some(Slot::A), false, "not-needed", Some("abc")));
        assert_eq!((s.pending, s.status_of(Slot::B)), (Some(Slot::B), Some(SlotStatus::Pending)));
        assert_eq!(s.summary(), "booted a, active a, b pending (3 tries left)");
        st.activate(Slot::B);
        assert_eq!(BootStatus::parse(&with_state(&staged, &st)).summary(), "booted a, active b");
        let early = "slot=-\ntrial=0\nmode=update\nconfirmed=failed: no esp\n";
        assert_eq!(with_state(early, &st), format!("{early}{}", state_lines(&st)));
    }

    /// The running boot's file takes the state whole, by a rename; where
    /// there is none, none is made.
    #[test]
    fn the_state_is_recorded_whole_and_no_file_is_made_where_there_is_none() {
        let dir = std::env::temp_dir().join(format!("embra-boot-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("boot-status");
        let mut st = BootState::from_env(&crate::grubenv::GrubEnv::new());
        st.stage(Slot::B, "0123456789abcdef".into());
        assert!(!record_state_in(&path, &st).unwrap());
        assert!(!path.exists());
        std::fs::write(&path, "slot=a\ntrial=0\nactive=a\ntry=-\n").unwrap();
        assert!(record_state_in(&path, &st).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), with_state("slot=a\ntrial=0\n", &st));
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("boot-status")], "no file beside it is left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What embrad writes is what the brain reads, and a file that is not a
    /// record of this shape is no record.
    #[test]
    fn a_record_is_written_whole_and_read_back_and_anything_else_is_no_record() {
        let refused = "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Deleting a backup (/backup delete <name>) makes room";
        let record = FailedJob::new(Job::Snapshot, "manual", refused);
        assert_eq!(record.text(), format!("job=snapshot\nname=manual\nreason={refused}\n"));
        assert_eq!(FailedJob::parse(&record.text()), Some(record.clone()));
        let restore = FailedJob::new(Job::Restore, "2026-11-05_101200_manual", "restore: why");
        assert_eq!(restore.text(), "job=restore\nname=2026-11-05_101200_manual\nreason=restore: why\n");
        assert_eq!(FailedJob::parse(&restore.text()), Some(restore));

        let dir = std::env::temp_dir().join(format!("embra-boot-scheduled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run/scheduled-job-failed");
        assert_eq!(FailedJob::read_from(&path), None, "no file: nothing was scheduled, or it ran");
        record.write_to(&path).unwrap();
        assert_eq!(FailedJob::read_from(&path), Some(record));
        assert!(!path.with_extension("tmp").exists(), "written beside its place and renamed");
        let _ = std::fs::remove_dir_all(&dir);

        for no_record in [
            "",
            "job=snapshot\nname=manual\n",
            "name=manual\nreason=why\n",
            "job=dance\nname=manual\nreason=why\n",
            "job=snapshot\nname=manual\nreason=\n",
            "job=snapshot\nname=\nreason=why\n",
            "job=snapshot\nname=manual\nreason=why\nreason=again\n",
            "job=snapshot\nname=manual\nreason=why\nmode=snapshot\n",
            "job=snapshot\nname=manual\nwhy\n",
            "job=snapshot\nname=two words\nreason=why\n",
        ] {
            assert_eq!(FailedJob::parse(no_record), None, "{no_record:?}");
        }
    }

    /// What embrad writes of the display console is what the brain reads,
    /// with the `=` a value has of its own, and a file of another shape is
    /// no record.
    #[test]
    fn the_display_consoles_record_is_written_whole_and_read_back_and_anything_else_is_no_record() {
        let gpu = DisplayConsole::new("card0 (amdgpu, 0000:03:00.0)", "drawn on the GPU by Mesa's radeonsi");
        assert_eq!(gpu.text(), "card=card0 (amdgpu, 0000:03:00.0)\ndrawn=drawn on the GPU by Mesa's radeonsi\n");
        let gpu_text = gpu.text();
        assert_eq!(DisplayConsole::parse(&gpu.text()), Some(gpu.clone()));
        let asked = DisplayConsole::new("card0 (amdgpu, 0000:03:00.0)", "drawn in software (embra.kioskgpu=off)");
        assert_eq!(DisplayConsole::parse(&asked.text()).map(|r| r.drawn), Some("drawn in software (embra.kioskgpu=off)".to_string()));

        let dir = std::env::temp_dir().join(format!("embra-boot-display-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("run/display-console");
        assert_eq!(DisplayConsole::read_from(&path), None, "no file: a boot without a display console");
        gpu.write_to(&path).unwrap();
        assert_eq!(DisplayConsole::read_from(&path), Some(gpu));
        asked.write_to(&path).unwrap();
        assert_eq!(DisplayConsole::read_from(&path), Some(asked), "written again, the later record stands");
        assert!(!path.with_extension("tmp").exists(), "written beside its place and renamed");
        let _ = std::fs::remove_dir_all(&dir);

        // One printable line each, cut, never empty.
        let odd = DisplayConsole::new("card1\n(nvidia,\t0000:01:00.0)\u{1b}[0m", "");
        assert_eq!((odd.card.as_str(), odd.drawn.as_str()), ("card1 (nvidia, 0000:01:00.0) [0m", "unknown"));
        assert_eq!(DisplayConsole::new(&"x".repeat(DISPLAY_WORDS_MAX + 50), "drawn").card.chars().count(), DISPLAY_WORDS_MAX);

        for no_record in ["", "card=card0\n", "drawn=in software\n", "card=\ndrawn=x\n", "card=card0\ndrawn=x\ndrawn=y\n", "card=card0\ndrawn=x\nmode=1920x1080\n", "card=card0\nx\n", "card=two  spaces\ndrawn=x\n"] {
            assert_eq!(DisplayConsole::parse(no_record), None, "{no_record:?}");
        }

        // A virtual machine's own card, asked what it offers: a third line,
        // there or not, never twice and never empty.
        let virtual_card = DisplayConsole::new("card0 (virtio-pci, 0000:01:00.0)", "drawn in software (no GPU driver for this card in the image)")
            .offering("OpenGL through virgl\tand no Vulkan\n");
        assert_eq!(virtual_card.offers.as_deref(), Some("OpenGL through virgl and no Vulkan"));
        assert!(virtual_card.text().ends_with("\noffers=OpenGL through virgl and no Vulkan\n"), "{}", virtual_card.text());
        assert_eq!(DisplayConsole::parse(&virtual_card.text()), Some(virtual_card.clone()));
        assert_eq!(DisplayConsole::parse(&gpu_text).and_then(|r| r.offers), None, "a machine's own card is not asked");
        for no_record in ["card=card0\ndrawn=x\noffers=\n", "card=card0\ndrawn=x\noffers=a\noffers=b\n", "offers=OpenGL\n", "card=card0\ndrawn=x\noffers=two  spaces\n"] {
            assert_eq!(DisplayConsole::parse(no_record), None, "{no_record:?}");
        }

        // The GL a console on the GPU draws with, once its renderer has
        // named it: one more line, there or not, never twice, never empty,
        // with the card's offer or without it.
        let named = virtual_card.clone().drawing_with("virgl (LLVMPIPE (LLVM 17.0.6, 256 bits))\t(Mesa; OpenGL ES 3.2 Mesa 26.3.1)\n");
        assert_eq!(named.renderer.as_deref(), Some("virgl (LLVMPIPE (LLVM 17.0.6, 256 bits)) (Mesa; OpenGL ES 3.2 Mesa 26.3.1)"));
        assert!(named.text().ends_with("\noffers=OpenGL through virgl and no Vulkan\nrenderer=virgl (LLVMPIPE (LLVM 17.0.6, 256 bits)) (Mesa; OpenGL ES 3.2 Mesa 26.3.1)\n"), "{}", named.text());
        assert_eq!(DisplayConsole::parse(&named.text()), Some(named));
        let own = DisplayConsole::new("card0 (amdgpu, 0000:03:00.0)", "drawn on the GPU by Mesa's radeonsi").drawing_with("AMD Radeon Graphics (radeonsi)");
        assert_eq!(own.text(), "card=card0 (amdgpu, 0000:03:00.0)\ndrawn=drawn on the GPU by Mesa's radeonsi\nrenderer=AMD Radeon Graphics (radeonsi)\n");
        assert_eq!(DisplayConsole::parse(&own.text()), Some(own));
        assert_eq!(DisplayConsole::parse(&gpu_text).and_then(|r| r.renderer), None, "not said yet");
        assert_eq!(DisplayConsole::new("card0", "drawn").drawing_with("").renderer.as_deref(), Some("unknown"));
        for no_record in ["card=card0\ndrawn=x\nrenderer=\n", "card=card0\ndrawn=x\nrenderer=a\nrenderer=b\n", "renderer=virgl\n", "card=card0\ndrawn=x\nrenderer=two  spaces\n"] {
            assert_eq!(DisplayConsole::parse(no_record), None, "{no_record:?}");
        }
    }

    /// A reason is the updater's last line, whatever it holds: it is kept as
    /// one line, without control characters, and cut.
    #[test]
    fn a_reason_is_kept_as_one_printable_line_and_cut() {
        let record = FailedJob::new(Job::Snapshot, "pre-v0.31.0", "first line\nsecond\tline\u{1b}[31m red\r\n");
        assert_eq!(record.reason, "first line second line [31m red");
        assert_eq!(FailedJob::parse(&record.text()), Some(record));
        assert_eq!(FailedJob::new(Job::Snapshot, "manual", " \n").reason, "no reason given");
        assert_eq!(FailedJob::new(Job::Snapshot, "a label/with:more", "why").name, "alabelwithmore");
        assert_eq!(FailedJob::new(Job::Snapshot, "///", "why").name, "snapshot");
        assert_eq!(FailedJob::new(Job::Restore, "", "why").name, "restore");
        let long = FailedJob::new(Job::Snapshot, "manual", &"x".repeat(REASON_MAX + 50));
        assert_eq!(long.reason.chars().count(), REASON_MAX);
        assert_eq!(FailedJob::parse(&long.text()), Some(long));
    }
}
