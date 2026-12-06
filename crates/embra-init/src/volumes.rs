//! What a boot does with STATE and DATA (stage C of the plan of 2026-12-05).
//!
//! Each volume is told by its first bytes (`embra_boot::luks::classify`) and,
//! when it is LUKS2, by cryptsetup's own dump: unfinished when its header
//! carries the `online-reencrypt` requirement. [`decide`] turns the two into
//! a boot: mounted as before, unlocked with the disk passphrase, an
//! encryption boot (neither mounted, embrad runs the updater's encryption),
//! or refused. [`unlock`] is the passphrase's loop. Both are pure; main.rs
//! mounts and runs cryptsetup.

use embra_boot::console::Secret;
use embra_boot::luks::Outcome;

/// One volume, as the boot sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Volume {
    /// Plain ext4. `errors`: checked (e2fsck) before it is mounted.
    /// `encrypting`: its label says an encryption was under way
    /// (`luks::ENCRYPTING_LABEL`), and it is not mounted.
    Plain { errors: bool, encrypting: bool },
    /// LUKS2 whose header cryptsetup reads; `unfinished` while its header
    /// carries the requirement an encryption leaves until its end.
    Luks2 { unfinished: bool },
    /// The LUKS magic, and a header cryptsetup cannot read: a placement of
    /// a new header that was cut.
    Luks2Unreadable,
    Luks1,
    Other,
}

/// What the boot does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Boot {
    /// Both plain: mounted as they always were.
    Plain,
    /// Both LUKS2 and finished: the disk passphrase, then each opened.
    Unlock,
    /// An encryption boot: STATE and DATA are tmpfs, the volumes are not
    /// mounted, and the mark tells embrad to run the encryption.
    Encrypting(Asked),
    /// The boot stops with the reason.
    Refused(String),
}

/// Who asked for the encryption boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// `embra.mode=encrypt` on the kernel line: a boot-menu entry.
    Menu,
    /// The volumes: an encryption under way. The reason is said on both
    /// consoles and kept in the mark.
    Volumes(String),
}

/// The text of `luks::RESUME_MARK`: its first line says who asked, the
/// second why. embrad runs the encryption whatever the kernel line says,
/// and a boot the volumes asked for is not left from the menu: every entry
/// comes through here again.
pub fn mark_text(asked: &Asked) -> String {
    match asked {
        Asked::Menu => "menu\nembra.mode=encrypt on the kernel line\n".to_string(),
        Asked::Volumes(why) => format!("volumes\n{why}\n"),
    }
}

fn refusal(name: &str, v: Volume) -> Option<String> {
    match v {
        Volume::Luks1 => Some(format!("{name} is a LUKS1 volume, which embraOS never makes; it is not opened")),
        Volume::Other => Some(format!(
            "{name} holds neither an ext4 filesystem nor a LUKS2 volume. If its encryption was cut, choose \"Encrypt STATE and DATA\" in the boot menu to finish it"
        )),
        _ => None,
    }
}

/// The boot for STATE and DATA as they are. `encrypt_line`: the kernel line
/// says `embra.mode=encrypt`.
pub fn decide(state: Volume, data: Volume, encrypt_line: bool) -> Boot {
    use Volume::*;
    if encrypt_line {
        return Boot::Encrypting(Asked::Menu);
    }
    for (name, v) in [("STATE", state), ("DATA", data)] {
        if let Some(why) = refusal(name, v) {
            return Boot::Refused(why);
        }
    }
    for (name, v) in [("STATE", state), ("DATA", data)] {
        let why = match v {
            Plain { encrypting: true, .. } => Some(format!("{name} carries the label of an encryption under way")),
            Luks2Unreadable => Some(format!("{name}'s LUKS2 header cannot be read: the placement of its new header was cut")),
            Luks2 { unfinished: true } => Some(format!("{name}'s encryption is unfinished")),
            _ => None,
        };
        if let Some(why) = why {
            return Boot::Encrypting(Asked::Volumes(why));
        }
    }
    match (state, data) {
        (Plain { .. }, Plain { .. }) => Boot::Plain,
        (Luks2 { .. }, Luks2 { .. }) => Boot::Unlock,
        (Luks2 { .. }, Plain { .. }) => Boot::Encrypting(Asked::Volumes("STATE is encrypted and DATA is not yet".to_string())),
        (Plain { .. }, Luks2 { .. }) => Boot::Encrypting(Asked::Volumes("DATA is encrypted and STATE is not".to_string())),
        _ => Boot::Refused("STATE and DATA are in no state a boot knows".to_string()),
    }
}

/// What the passphrase's loop says and asks.
pub const ENCRYPTED: &str = "STATE and DATA are encrypted. Type the disk passphrase at this console (the display or the serial line).";
pub const PROMPT: &str = "Disk passphrase: ";
pub const EMPTY: &str = "Nothing was typed.";
pub const NO_CONSOLE: &str = "No console answered: the disk passphrase is typed at the machine's display or its serial line, and neither can be read";

fn wrong(name: &str, other_opened: bool) -> String {
    if other_opened {
        format!("That passphrase opens STATE but not {name}. Type {name}'s.")
    } else {
        format!("That passphrase does not open {name}. Type it again.")
    }
}

/// The passphrase's loop: asked once, tried on each volume in turn (STATE,
/// then DATA); a passphrase a volume refuses is asked again for that volume
/// alone. `ask` reads one (`None`: no console can answer), `open` tries
/// one on volume `i`, `say` writes a line on both consoles. No limit on
/// the tries: each costs the key derivation's seconds, and a halt would
/// cost a trial boot one of its tries. Not enough memory for the key
/// derivation, or any other failure, stops the boot with its reason.
pub fn unlock(
    names: &[&str],
    ask: &mut dyn FnMut() -> Option<Secret>,
    open: &mut dyn FnMut(usize, &Secret) -> (Outcome, String),
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    say(ENCRYPTED);
    let mut typed: Option<Secret> = None;
    for (i, name) in names.iter().enumerate() {
        loop {
            let secret = match typed.take() {
                Some(s) => s,
                None => ask().ok_or_else(|| NO_CONSOLE.to_string())?,
            };
            if secret.is_empty() {
                say(EMPTY);
                continue;
            }
            match open(i, &secret) {
                (Outcome::Ok, _) => {
                    typed = Some(secret);
                    break;
                }
                (Outcome::WrongPassphrase, _) => say(&wrong(name, i > 0)),
                (Outcome::OutOfMemory, _) => {
                    return Err(format!(
                        "{name} cannot be opened on this machine: the passphrase's key derivation asks for more memory than it has (it was set up on a machine with more)"
                    ));
                }
                (Outcome::Busy, why) => return Err(format!("{name} is open already or its device is busy: {why}")),
                (Outcome::Failed(code), why) => {
                    let code = code.map(|c| c.to_string()).unwrap_or_else(|| "no exit code".to_string());
                    return Err(format!("cryptsetup could not open {name} (exit {code}): {why}"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: Volume = Volume::Plain { errors: false, encrypting: false };
    const DONE: Volume = Volume::Luks2 { unfinished: false };
    const UNFINISHED: Volume = Volume::Luks2 { unfinished: true };

    #[test]
    fn two_plain_volumes_are_mounted_as_before_and_nothing_is_asked() {
        assert_eq!(decide(PLAIN, PLAIN, false), Boot::Plain);
        let errors = Volume::Plain { errors: true, encrypting: false };
        assert_eq!(decide(errors, PLAIN, false), Boot::Plain, "a volume with errors is checked, then mounted");
        assert_eq!(decide(PLAIN, errors, false), Boot::Plain);
    }

    #[test]
    fn an_unfinished_encryption_or_one_plain_volume_beside_an_encrypted_one_is_an_encryption_boot() {
        let by_volumes = |b: Boot| matches!(b, Boot::Encrypting(Asked::Volumes(_)));
        assert!(by_volumes(decide(UNFINISHED, PLAIN, false)), "a cut during STATE's encryption");
        assert!(by_volumes(decide(DONE, UNFINISHED, false)), "a cut during DATA's");
        assert!(by_volumes(decide(DONE, PLAIN, false)), "a cut between the two volumes");
        assert!(by_volumes(decide(PLAIN, DONE, false)));
        assert!(by_volumes(decide(UNFINISHED, UNFINISHED, false)));
        // C0: a cut while the new header is placed can leave ext4's first
        // blocks in place; the label, or a header cryptsetup cannot read,
        // says so.
        let labelled = Volume::Plain { errors: false, encrypting: true };
        assert!(by_volumes(decide(labelled, PLAIN, false)), "STATE's label");
        assert!(by_volumes(decide(DONE, labelled, false)), "DATA's label");
        assert!(by_volumes(decide(Volume::Luks2Unreadable, PLAIN, false)));
        assert!(by_volumes(decide(DONE, Volume::Luks2Unreadable, false)));
        // Both finished: the passphrase, not an encryption.
        assert_eq!(decide(DONE, DONE, false), Boot::Unlock);
        // The menu's entry, whatever the volumes are.
        for (s, d) in [(PLAIN, PLAIN), (DONE, DONE), (Volume::Other, PLAIN), (Volume::Luks1, DONE)] {
            assert_eq!(decide(s, d, true), Boot::Encrypting(Asked::Menu));
        }
        // The reason names the volume.
        let Boot::Encrypting(Asked::Volumes(why)) = decide(DONE, UNFINISHED, false) else { panic!() };
        assert!(why.starts_with("DATA"), "{why}");
    }

    #[test]
    fn a_volume_that_is_neither_ext4_nor_luks2_stops_the_boot_with_the_way_out() {
        for v in [Volume::Other, Volume::Luks1] {
            for (s, d, name) in [(v, PLAIN, "STATE"), (PLAIN, v, "DATA"), (v, DONE, "STATE"), (DONE, v, "DATA")] {
                let Boot::Refused(why) = decide(s, d, false) else { panic!("{s:?} {d:?}") };
                assert!(why.starts_with(name), "{why}");
            }
        }
        let Boot::Refused(why) = decide(Volume::Other, PLAIN, false) else { panic!() };
        assert!(why.contains("Encrypt STATE and DATA"), "the menu's entry finishes a cut encryption: {why}");
    }

    #[test]
    fn the_mark_says_who_asked_on_its_first_line() {
        assert!(mark_text(&Asked::Menu).starts_with("menu\n"));
        let mark = mark_text(&Asked::Volumes("STATE's encryption is unfinished".into()));
        assert_eq!(mark, "volumes\nSTATE's encryption is unfinished\n");
    }

    fn secret(s: &str) -> Secret {
        Secret::from_line(s.as_bytes()).unwrap()
    }

    /// The loop's result, what it said, and each try (volume, passphrase).
    type Ran = (Result<(), String>, Vec<String>, Vec<(usize, String)>);

    /// Runs the loop over typed answers and a table of which passphrase
    /// opens which volume.
    fn run(answers: &[&str], opens: &[(&str, &str)], special: Option<(usize, Outcome)>) -> Ran {
        let mut answers: std::collections::VecDeque<Secret> = answers.iter().map(|a| secret(a)).collect();
        let mut said = Vec::new();
        let mut tries = Vec::new();
        let names = ["STATE", "DATA"];
        let result = unlock(
            &names,
            &mut || answers.pop_front(),
            &mut |i, s| {
                let typed = String::from_utf8(s.as_bytes().to_vec()).unwrap();
                tries.push((i, typed.clone()));
                if let Some((at, outcome)) = special
                    && at == i
                {
                    return (outcome, "the reason cryptsetup gave".to_string());
                }
                let opens = opens.iter().any(|(v, p)| *v == names[i] && *p == typed);
                (if opens { Outcome::Ok } else { Outcome::WrongPassphrase }, String::new())
            },
            &mut |l| said.push(l.to_string()),
        );
        (result, said, tries)
    }

    #[test]
    fn two_encrypted_volumes_take_one_passphrase_and_a_refusal_asks_again_for_that_volume() {
        // One passphrase for both: asked once.
        let (r, said, tries) = run(&["open sesame now"], &[("STATE", "open sesame now"), ("DATA", "open sesame now")], None);
        assert_eq!(r, Ok(()));
        assert_eq!(said, [ENCRYPTED]);
        assert_eq!(tries, [(0, "open sesame now".to_string()), (1, "open sesame now".to_string())]);
        // A wrong one: asked again for STATE; the right one then opens DATA too.
        let (r, said, tries) = run(&["wrong one", "open sesame now"], &[("STATE", "open sesame now"), ("DATA", "open sesame now")], None);
        assert_eq!(r, Ok(()));
        assert_eq!(said, [ENCRYPTED.to_string(), wrong("STATE", false)]);
        assert_eq!(tries.len(), 3);
        // DATA refuses STATE's: asked for DATA alone, STATE is not tried again.
        let (r, said, tries) = run(&["first", "second"], &[("STATE", "first"), ("DATA", "second")], None);
        assert_eq!(r, Ok(()));
        assert_eq!(said.last().unwrap(), &wrong("DATA", true));
        assert_eq!(tries, [(0, "first".to_string()), (1, "first".to_string()), (1, "second".to_string())]);
        // Nothing typed is said and asked again, never tried.
        let (r, said, tries) = run(&["", "open sesame now"], &[("STATE", "open sesame now"), ("DATA", "open sesame now")], None);
        assert_eq!(r, Ok(()));
        assert!(said.contains(&EMPTY.to_string()));
        assert!(tries.iter().all(|(_, t)| !t.is_empty()));
    }

    #[test]
    fn no_console_memory_and_any_other_failure_stop_the_boot_with_their_reason() {
        let both = [("STATE", "p4ssphrase"), ("DATA", "p4ssphrase")];
        let (r, _, _) = run(&[], &both, None);
        assert_eq!(r, Err(NO_CONSOLE.to_string()));
        let (r, _, _) = run(&["wrong", "still wrong"], &both, None);
        assert_eq!(r, Err(NO_CONSOLE.to_string()), "the answers ran out: no console left");
        let (r, _, _) = run(&["p4ssphrase"], &both, Some((0, Outcome::OutOfMemory)));
        assert!(r.as_ref().unwrap_err().contains("more memory"), "{r:?}");
        let (r, _, _) = run(&["p4ssphrase"], &both, Some((1, Outcome::Failed(Some(1)))));
        assert!(r.as_ref().unwrap_err().contains("could not open DATA (exit 1): the reason cryptsetup gave"), "{r:?}");
        let (r, _, _) = run(&["p4ssphrase"], &both, Some((0, Outcome::Busy)));
        assert!(r.as_ref().unwrap_err().starts_with("STATE is open already"), "{r:?}");
    }

    #[test]
    fn no_line_said_holds_the_passphrase() {
        let typed = ["xq-wrong-7", "xq-first-7", "xq-second-7"];
        let (r, said, _) = run(&typed, &[("STATE", "xq-first-7"), ("DATA", "xq-second-7")], None);
        assert_eq!(r, Ok(()));
        assert_eq!(said.len(), 3, "the opening line and two refusals: {said:?}");
        for line in &said {
            assert!(!line.contains("xq-"), "{line}");
        }
    }
}
