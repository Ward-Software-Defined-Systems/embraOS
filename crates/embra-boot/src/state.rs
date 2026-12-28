//! The A/B variables of `grubenv`, as GRUB's `grub.cfg` reads them: the
//! slot booted by default, a staged slot and the tries it has left (a
//! 3-2-1-0 ladder; GRUB has no arithmetic), and what each slot's last boot
//! came to. Beside them one GRUB never reads, the staging: which staging of
//! a slot its tries belong to (see [`BootState::staging`]).

use crate::grubenv::{GrubEnv, GrubEnvError};
use crate::slot::Slot;

pub const SLOT_ACTIVE: &str = "slot_active";
pub const SLOT_TRY: &str = "slot_try";
pub const TRIES_LEFT: &str = "tries_left";
pub const SLOT_A_STATUS: &str = "slot_a_status";
pub const SLOT_B_STATUS: &str = "slot_b_status";
/// The staging the pending slot's tries belong to; GRUB's menu does not read it.
pub const STAGING: &str = "staging";
pub const MENU_TIMEOUT: &str = "menu_timeout";
/// The most tries GRUB counts for a staged slot.
pub const MAX_TRIES: u8 = 3;

/// What `grubenv` records about a slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SlotStatus {
    /// Nothing recorded (the empty string).
    #[default]
    Unknown,
    /// A boot of it came up whole once: embrad confirmed its trial, or
    /// found every service healthy in a boot that was no trial. A rollback
    /// makes no other slot the default. The slot an image or an installer
    /// writes first has the mark from the start.
    Ok,
    /// embra-update staged it; GRUB tries it next.
    Pending,
    /// GRUB ran out of tries before embrad confirmed it, or found no
    /// release in it.
    Failed,
}

impl SlotStatus {
    pub fn parse(s: &str) -> SlotStatus {
        match s {
            "ok" => SlotStatus::Ok,
            "pending" => SlotStatus::Pending,
            "failed" => SlotStatus::Failed,
            _ => SlotStatus::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SlotStatus::Unknown => "",
            SlotStatus::Ok => "ok",
            SlotStatus::Pending => "pending",
            SlotStatus::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootState {
    pub slot_active: Slot,
    pub slot_try: Option<Slot>,
    pub tries_left: u8,
    pub slot_a_status: SlotStatus,
    pub slot_b_status: SlotStatus,
    /// The staging of the slot GRUB tries: a fresh value each time a slot
    /// is staged ([`new_staging`]), none once the trial is confirmed or the
    /// other slot is made the default. The trial's snapshot is taken once
    /// for it: a try GRUB repeats finds the snapshot its first try took,
    /// and a later staging of the same release, after a rollback or as
    /// another build, takes its own. A block written before it reads none.
    pub staging: Option<String>,
}

impl Default for BootState {
    /// GRUB's own defaults for a missing or garbled block: slot A, no trial.
    fn default() -> Self {
        BootState {
            slot_active: Slot::A,
            slot_try: None,
            tries_left: 0,
            slot_a_status: SlotStatus::Unknown,
            slot_b_status: SlotStatus::Unknown,
            staging: None,
        }
    }
}

/// A fresh staging: 16 hex characters from the kernel's random source.
pub fn new_staging() -> std::io::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether `value` has a staging's shape (16 lowercase hex characters).
pub fn is_staging(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl BootState {
    /// The state a block holds; a missing or garbled variable reads as GRUB
    /// reads it, the default.
    pub fn from_env(env: &GrubEnv) -> BootState {
        let d = BootState::default();
        BootState {
            slot_active: env.get(SLOT_ACTIVE).and_then(Slot::parse).unwrap_or(d.slot_active),
            slot_try: env.get(SLOT_TRY).and_then(Slot::parse),
            tries_left: env.get(TRIES_LEFT).and_then(|v| v.parse().ok()).unwrap_or(d.tries_left).min(MAX_TRIES),
            slot_a_status: env.get(SLOT_A_STATUS).map(SlotStatus::parse).unwrap_or_default(),
            slot_b_status: env.get(SLOT_B_STATUS).map(SlotStatus::parse).unwrap_or_default(),
            staging: env.get(STAGING).filter(|v| is_staging(v)).map(str::to_string),
        }
    }

    /// Write the five variables and the staging into a block (no staging,
    /// no variable); anything else in it stays.
    pub fn apply(&self, env: &mut GrubEnv) -> Result<(), GrubEnvError> {
        env.set(SLOT_ACTIVE, &self.slot_active.to_string())?;
        env.set(SLOT_TRY, &self.slot_try.map(|s| s.to_string()).unwrap_or_default())?;
        env.set(TRIES_LEFT, &self.tries_left.to_string())?;
        env.set(SLOT_A_STATUS, self.slot_a_status.as_str())?;
        env.set(SLOT_B_STATUS, self.slot_b_status.as_str())?;
        match &self.staging {
            Some(staging) => env.set(STAGING, staging),
            None => {
                env.unset(STAGING);
                Ok(())
            }
        }
    }

    pub fn status_of(&self, slot: Slot) -> SlotStatus {
        match slot {
            Slot::A => self.slot_a_status,
            Slot::B => self.slot_b_status,
        }
    }

    pub fn set_status(&mut self, slot: Slot, status: SlotStatus) {
        match slot {
            Slot::A => self.slot_a_status = status,
            Slot::B => self.slot_b_status = status,
        }
    }

    /// GRUB booted `booted` as the staged slot.
    pub fn is_trial(&self, booted: Slot) -> bool {
        self.slot_try == Some(booted)
    }

    /// The booted slot came up whole: it is the default from now on, the
    /// trial is over. `false`, and nothing changes, when the block no longer
    /// tries it: the operator rolled back while it came up.
    pub fn confirm(&mut self, booted: Slot) -> bool {
        if self.slot_try != Some(booted) {
            return false;
        }
        self.slot_active = booted;
        self.slot_try = None;
        self.tries_left = 0;
        self.set_status(booted, SlotStatus::Ok);
        self.staging = None;
        true
    }

    /// A boot of `booted` that was no trial came up whole: its mark says so
    /// from now on, whatever it said (GRUB had marked the slot failed, or an
    /// operator took its staging back or cleared its mark at the boot menu).
    /// `false`, and nothing changes, for a slot that is marked so, which is
    /// every ordinary boot's, and for one GRUB still tries: its trial says it.
    pub fn came_up(&mut self, booted: Slot) -> bool {
        if self.slot_try == Some(booted) || self.status_of(booted) == SlotStatus::Ok {
            return false;
        }
        self.set_status(booted, SlotStatus::Ok);
        true
    }

    /// A slot was written and verified: GRUB tries it at the next boots,
    /// as the staging `staging` ([`new_staging`]).
    pub fn stage(&mut self, slot: Slot, staging: String) {
        self.slot_try = Some(slot);
        self.tries_left = MAX_TRIES;
        self.set_status(slot, SlotStatus::Pending);
        self.staging = Some(staging);
    }

    /// The other slot becomes the default again (a rollback by hand). A slot
    /// that was staged is staged no longer, and is not marked so.
    pub fn activate(&mut self, slot: Slot) {
        self.slot_active = slot;
        self.slot_try = None;
        self.tries_left = 0;
        self.staging = None;
        for slot in [Slot::A, Slot::B] {
            if self.status_of(slot) == SlotStatus::Pending {
                self.set_status(slot, SlotStatus::Unknown);
            }
        }
    }

    /// `other` is written over next, in a boot of the slot beside it or of
    /// the installer's medium: what the block says of it is of the release
    /// that goes, and the slot beside it is the one GRUB starts. An operator
    /// may have started that one by hand (the menu lists both), and the
    /// default is then the slot that is written.
    pub fn before_writing(&mut self, other: Slot) {
        self.activate(other.other());
        self.set_status(other, SlotStatus::Unknown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_booted_slot_is_confirmed_by_making_it_active_and_clearing_the_trial() {
        let mut env = GrubEnv::new();
        env.set(SLOT_ACTIVE, "a").unwrap();
        env.set(SLOT_TRY, "b").unwrap();
        env.set(TRIES_LEFT, "2").unwrap();
        env.set(SLOT_B_STATUS, "pending").unwrap();
        env.set(MENU_TIMEOUT, "5").unwrap();
        let mut state = BootState::from_env(&env);
        assert!(state.is_trial(Slot::B));
        assert!(!state.is_trial(Slot::A));
        assert_eq!(state.tries_left, 2);
        assert_eq!(state.status_of(Slot::B), SlotStatus::Pending);
        state.confirm(Slot::B);
        assert_eq!(state.slot_active, Slot::B);
        assert_eq!(state.slot_try, None);
        assert_eq!(state.tries_left, 0);
        assert_eq!(state.status_of(Slot::B), SlotStatus::Ok);
        state.apply(&mut env).unwrap();
        assert_eq!(env.get(SLOT_ACTIVE), Some("b"));
        assert_eq!(env.get(SLOT_TRY), Some(""));
        assert_eq!(env.get(TRIES_LEFT), Some("0"));
        assert_eq!(env.get(SLOT_B_STATUS), Some("ok"));
        assert_eq!(env.get(SLOT_A_STATUS), Some(""));
        assert_eq!(env.get(MENU_TIMEOUT), Some("5"), "what is not the A/B state stays");
        assert_eq!(BootState::from_env(&env), state);
    }

    #[test]
    fn a_missing_or_garbled_block_reads_as_slot_a_with_no_trial() {
        assert_eq!(BootState::from_env(&GrubEnv::new()), BootState::default());
        let mut env = GrubEnv::new();
        env.set(SLOT_ACTIVE, "z").unwrap();
        env.set(SLOT_TRY, "q").unwrap();
        env.set(TRIES_LEFT, "many").unwrap();
        env.set(SLOT_A_STATUS, "fine").unwrap();
        assert_eq!(BootState::from_env(&env), BootState::default());
        env.set(TRIES_LEFT, "9").unwrap();
        assert_eq!(BootState::from_env(&env).tries_left, MAX_TRIES, "capped at the ladder's top");
    }

    #[test]
    fn staging_marks_a_slot_pending_with_the_full_ladder_and_a_rollback_clears_it() {
        let mut state = BootState::default();
        state.stage(Slot::B, "0123456789abcdef".into());
        assert_eq!(state.slot_try, Some(Slot::B));
        assert_eq!(state.tries_left, MAX_TRIES);
        assert_eq!(state.status_of(Slot::B), SlotStatus::Pending);
        assert_eq!(state.slot_active, Slot::A);
        state.activate(Slot::B);
        assert_eq!(state.slot_active, Slot::B);
        assert_eq!(state.slot_try, None);
        assert_eq!(state.tries_left, 0);
        assert_eq!(SlotStatus::parse("failed"), SlotStatus::Failed);
        assert_eq!(SlotStatus::parse(""), SlotStatus::Unknown);
        assert_eq!(SlotStatus::Failed.as_str(), "failed");
    }

    /// A slot that is written over is nothing to GRUB from the first byte
    /// on: no trial, no try, no word of what a boot of its old release came
    /// to. The slot that runs is the default, also where an operator had
    /// started it by hand and the default was the one that is written.
    #[test]
    fn a_slot_that_is_written_over_is_nothing_to_grub_and_the_slot_that_runs_is_the_default() {
        for (active, a, b) in [(Slot::A, SlotStatus::Ok, SlotStatus::Failed), (Slot::B, SlotStatus::Ok, SlotStatus::Ok), (Slot::A, SlotStatus::Unknown, SlotStatus::Pending)] {
            let mut state = BootState { slot_active: active, slot_try: Some(Slot::B), tries_left: 2, slot_a_status: a, slot_b_status: b, staging: Some("0123456789abcdef".into()) };
            state.before_writing(Slot::B);
            assert_eq!(state, BootState { slot_active: Slot::A, slot_a_status: a, ..BootState::default() }, "{active} {b:?}");
        }
    }

    /// Making a slot the default ends the staging of any other: no slot
    /// keeps a mark that says GRUB tries it next.
    #[test]
    fn a_default_made_by_hand_leaves_no_slot_marked_as_staged() {
        let mut state = BootState::default();
        state.stage(Slot::B, "0123456789abcdef".into());
        state.activate(Slot::A);
        assert_eq!((state.status_of(Slot::B), state.slot_try), (SlotStatus::Unknown, None));
        state.set_status(Slot::B, SlotStatus::Failed);
        state.activate(Slot::A);
        assert_eq!(state.status_of(Slot::B), SlotStatus::Failed, "what a boot came to stays");
    }

    /// A rollback typed while a trial comes up ends the trial: the
    /// confirmation that follows it a moment later finds no try of its slot
    /// in the block, and the operator's word stands.
    #[test]
    fn a_trial_that_was_rolled_back_is_not_confirmed_after_it() {
        let mut state = BootState::default();
        state.stage(Slot::B, "0123456789abcdef".into());
        state.tries_left = 0;
        let mut kept = state.clone();
        assert!(kept.confirm(Slot::B), "the last try's boot is still a trial");
        assert_eq!((kept.slot_active, kept.slot_try, kept.status_of(Slot::B)), (Slot::B, None, SlotStatus::Ok));
        state.activate(Slot::A);
        let rolled_back = state.clone();
        assert!(!state.confirm(Slot::B));
        assert_eq!(state, rolled_back);
    }

    /// A slot an operator started by hand, without a trial, is marked as one
    /// that came up whole once every service is healthy: a rollback returns
    /// to it. An ordinary boot changes nothing, and a staged slot that was
    /// started without its trial is confirmed by none.
    #[test]
    fn a_slot_started_by_hand_that_came_up_whole_is_marked_so() {
        for mark in [SlotStatus::Unknown, SlotStatus::Failed, SlotStatus::Pending] {
            let mut state = BootState::default();
            state.set_status(Slot::A, SlotStatus::Ok);
            state.set_status(Slot::B, mark);
            let before = state.clone();
            assert!(!state.came_up(Slot::A), "an ordinary boot");
            assert_eq!(state, before);
            assert!(state.came_up(Slot::B), "{mark:?}");
            assert_eq!(state, BootState { slot_b_status: SlotStatus::Ok, ..before }, "{mark:?}: the default stays");
            assert!(!state.came_up(Slot::B), "once");
        }
        let mut state = BootState::default();
        state.stage(Slot::B, "0123456789abcdef".into());
        let staged = state.clone();
        assert!(!state.came_up(Slot::B));
        assert_eq!(state, staged);
    }

    /// GRUB's menu spends a try where it starts the staged slot, before the
    /// slot is started, and nowhere else: the file is read each time the menu
    /// opens, whichever entry is started then, and a try spent while it is
    /// read would be spent by looking at the menu. A staged slot is started
    /// by its own entry alone, as a trial: Diagnostics lists it neither to
    /// start once nor to make the default, either of which would run it on
    /// data no snapshot was taken of. A default made there leaves no slot
    /// marked as staged.
    #[test]
    fn the_menu_spends_a_try_where_it_starts_the_staged_slot_and_starts_it_as_a_trial_alone() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let lines: Vec<&str> = menu.lines().map(str::trim).filter(|l| !l.starts_with('#') && !l.is_empty()).collect();
        let menu = lines.join("\n");
        let block = |start: &str, end: &str| {
            let from = &menu[menu.find(start).unwrap_or_else(|| panic!("{start} in the menu"))..];
            from[..from.find(end).unwrap_or_else(|| panic!("{end} after {start}"))].to_string()
        };
        // One place counts the ladder down, and one place writes it.
        assert_eq!((menu.matches("set tries_left=2").count(), menu.matches("save_env tries_left").count()), (1, 1));
        let spend = block("function spend_try {", "\n}");
        assert!(spend.contains("set tries_left=2") && spend.ends_with("save_env tries_left"), "{spend}");
        assert_eq!(menu.matches("spend_try").count(), 3, "the function and the two slots' entries");
        for (slot, at) in [("a", "A"), ("b", "B")] {
            let entry = block(&format!("--id slot_{slot} {{"), "\n}");
            let (spent, started) = (format!("if [ -n \"$trial_{slot}\" ]; then spend_try; fi"), format!("boot_slot {slot} \"$slot_{slot}_dev\" \"$trial_{slot} $*\""));
            assert!(entry.find(&spent).expect("spent") < entry.find(&started).expect("started"), "{entry}");
            let gate = format!("if [ \"$slot_{slot}_present\" = \"1\" -a \"$slot_try\" != \"{slot}\" ]; then\nmenuentry \"Make slot {at} the default\" {{\nmake_default {slot}\nconfigfile \"$prefix/grub.cfg\"\n}}\nmenuentry \"Boot slot {at} once");
            assert_eq!(menu.matches(&gate).count(), 1, "{gate}");
        }
        assert_eq!(menu.matches("the default\" {").count(), 2, "no third way to make a slot the default");
        let default = block("function make_default {", "\n}");
        for line in ["set slot_active=\"$1\"", "set slot_try=", "set tries_left=0", "if [ \"$slot_a_status\" = \"pending\" ]; then set slot_a_status=; fi", "if [ \"$slot_b_status\" = \"pending\" ]; then set slot_b_status=; fi", "save_env slot_active slot_try tries_left slot_a_status slot_b_status"] {
            assert!(default.lines().any(|l| l == line), "{line}: {default}");
        }
    }

    /// While the staged slot holds a release and has a try left, the menu
    /// starts it by itself, as a trial. Without either it is marked failed,
    /// staged no longer, and the default starts. Line for line: without the
    /// look at the tries a release that never comes up is tried at every boot
    /// for good, and without the trial's mark it runs as if it were the
    /// default, with no snapshot, no try spent and no confirmation.
    #[test]
    fn the_menu_starts_a_staged_slot_as_a_trial_while_it_has_a_release_and_a_try_left() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let lines: Vec<&str> = menu.lines().map(str::trim).filter(|l| !l.starts_with('#') && !l.is_empty()).collect();
        let from = lines.iter().position(|l| *l == "set boot_slot=\"$slot_active\"").expect("the default is what boots");
        let expected = r#"
            set boot_slot="$slot_active"
            if [ -n "$slot_try" ]; then
            set try_over=0
            if [ "$tries_left" = "0" ]; then set try_over=1; fi
            if [ "$slot_try" = "a" -a "$slot_a_present" = "0" ]; then set try_over=1; fi
            if [ "$slot_try" = "b" -a "$slot_b_present" = "0" ]; then set try_over=1; fi
            if [ "$try_over" = "1" ]; then
            if [ "$slot_try" = "a" ]; then set slot_a_status=failed; fi
            if [ "$slot_try" = "b" ]; then set slot_b_status=failed; fi
            set slot_try=
            save_env slot_try slot_a_status slot_b_status
            else
            set boot_slot="$slot_try"
            if [ "$boot_slot" = "a" ]; then set trial_a="embra.trial=1"; fi
            if [ "$boot_slot" = "b" ]; then set trial_b="embra.trial=1"; fi
            fi
            fi"#;
        let expected: Vec<&str> = expected.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        assert_eq!(lines[from..from + expected.len()], expected);
        // What it came to is the entry that starts by itself, and nothing
        // sets it again.
        assert!(lines.contains(&"set default=\"slot_${boot_slot}\""));
        assert_eq!((menu.matches("set boot_slot=").count(), menu.matches("set default=").count()), (2, 1));
    }

    /// The menu's file defines its functions, and GRUB refuses to define
    /// one again while it runs ("attempt to redefine a function being
    /// executed"): an error on the screen, and a key to press for it. So no
    /// function has the file read again; the entry that called it does.
    #[test]
    fn no_function_of_the_menu_has_the_file_read_again() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let functions: Vec<&str> = menu.split("\nfunction ").skip(1).map(|f| &f[..f.find("\n}\n").unwrap()]).collect();
        assert!(functions.len() >= 3, "boot_slot, spend_try, make_default: {}", functions.len());
        for body in functions {
            let code: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.starts_with('#')).collect();
            assert!(!code.iter().any(|l| l.starts_with("configfile ") || l.starts_with("source ")), "{}", code.join("\n"));
        }
    }

    /// Each staging is its own: written with the slot it stages, read back,
    /// gone once the trial confirms or the other slot is made the default;
    /// a block without it, or with a value of another shape, reads none and
    /// is written back without it.
    #[test]
    fn a_staging_is_written_with_its_slot_and_gone_once_the_trial_ends() {
        let first = new_staging().unwrap();
        let second = new_staging().unwrap();
        assert!(is_staging(&first) && is_staging(&second) && first != second, "two stagings differ");
        let mut env = GrubEnv::new();
        let mut state = BootState::from_env(&env);
        assert_eq!(state.staging, None, "a block written before it");
        state.stage(Slot::B, first.clone());
        state.apply(&mut env).unwrap();
        assert_eq!(env.get(STAGING), Some(first.as_str()));
        assert_eq!(BootState::from_env(&env).staging.as_deref(), Some(first.as_str()));
        state.stage(Slot::B, second.clone());
        state.apply(&mut env).unwrap();
        assert_eq!(BootState::from_env(&env).staging.as_deref(), Some(second.as_str()), "a new staging of the same slot");
        let mut confirmed = BootState::from_env(&env);
        confirmed.confirm(Slot::B);
        confirmed.apply(&mut env).unwrap();
        assert_eq!(env.get(STAGING), None, "the confirmation ends it");
        state.activate(Slot::A);
        assert_eq!(state.staging, None, "a rollback ends it");
        env.set(STAGING, "not a staging").unwrap();
        assert_eq!(BootState::from_env(&env).staging, None);
    }
}
