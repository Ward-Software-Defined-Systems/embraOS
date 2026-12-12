//! The encryption and the passphrase change on a machine of the test's
//! own: each volume's state and sizes, the passphrases each opens, the
//! leftovers on the ESP. Every step that changes something is recorded.

use std::collections::HashMap;

use super::*;

const MIB: u64 = 1024 * 1024;
const PASS: &str = "open sesame now";

/// A leftover header on the ESP: its name, whether the move had ended, the
/// passphrase its keyslot takes.
#[derive(Clone)]
struct Leftover {
    name: String,
    moved: bool,
    pass: String,
}

struct Machine {
    states: HashMap<&'static str, State>,
    part: u64,
    fs: HashMap<&'static str, u64>,
    min: HashMap<&'static str, u64>,
    /// What dumpe2fs's listing says of a forced shrink; none fits unless set.
    fits: HashMap<&'static str, Result<bool, String>>,
    /// The volumes dumpe2fs was asked about, in order.
    listed: Vec<&'static str>,
    keys: HashMap<&'static str, Vec<String>>,
    leftovers: HashMap<&'static str, Leftover>,
    fsck_codes: Vec<i32>,
    resume_refused_once: Vec<&'static str>,
    other: Option<(String, bool)>,
    log: Vec<String>,
}

fn text(s: &Secret) -> String {
    String::from_utf8(s.as_bytes().to_vec()).unwrap()
}

impl Machine {
    fn new(state: State, data: State) -> Machine {
        Machine {
            states: HashMap::from([("STATE", state), ("DATA", data)]),
            part: 512 * MIB,
            fs: HashMap::from([("STATE", 512 * MIB), ("DATA", 512 * MIB)]),
            min: HashMap::from([("STATE", 100 * MIB), ("DATA", 100 * MIB)]),
            fits: HashMap::new(),
            listed: Vec::new(),
            keys: HashMap::new(),
            leftovers: HashMap::new(),
            fsck_codes: Vec::new(),
            resume_refused_once: Vec::new(),
            other: None,
            log: Vec::new(),
        }
    }
}

impl Steps for Machine {
    fn state(&mut self, v: &Volume) -> Result<State, String> {
        Ok(self.states[v.name])
    }
    fn partition_bytes(&mut self, _v: &Volume) -> Result<u64, String> {
        Ok(self.part)
    }
    fn fs_bytes(&mut self, v: &Volume) -> Result<u64, String> {
        Ok(self.fs[v.name])
    }
    /// As resize2fs: a filesystem is measured once it is checked (a cut
    /// shrink and a lost power leave one it will not measure).
    fn min_fs_bytes(&mut self, v: &Volume) -> Result<u64, String> {
        if !self.log.contains(&format!("fsck {} -p", v.dev.display())) {
            return Err(format!("Please run 'e2fsck -f {}' first.", v.dev.display()));
        }
        Ok(self.min[v.name])
    }
    /// As the listing's free runs: read once the volume is checked.
    fn forced_fits(&mut self, v: &Volume, bytes: u64) -> Result<bool, String> {
        assert!(self.log.contains(&format!("fsck {} -p", v.dev.display())), "a volume is listed once it is checked");
        assert_eq!(bytes, self.part - ROOM, "the room is counted for the cut the shrink makes");
        self.listed.push(v.name);
        self.fits.get(v.name).cloned().unwrap_or(Ok(false))
    }
    fn fsck(&mut self, dev: &Path, fix_all: bool) -> Result<i32, String> {
        self.log.push(format!("fsck {} {}", dev.display(), if fix_all { "-y" } else { "-p" }));
        Ok(if self.fsck_codes.is_empty() { 0 } else { self.fsck_codes.remove(0) })
    }
    fn shrink(&mut self, v: &Volume, bytes: u64, how: Shrink) -> Result<(), String> {
        let forced = if how == Shrink::Forced { " forced" } else { "" };
        self.log.push(format!("shrink {} {}{forced}", v.name, bytes / MIB));
        self.fs.insert(v.name, bytes);
        Ok(())
    }
    fn set_label(&mut self, dev: &Path, label: &str) -> Result<(), String> {
        self.log.push(format!("label {} {label}", dev.display()));
        Ok(())
    }
    fn leftover(&mut self, v: &Volume) -> Result<Option<String>, String> {
        Ok(self.leftovers.get(v.name).map(|l| l.name.clone()))
    }
    fn leftover_moved(&mut self, v: &Volume, _name: &str) -> Result<bool, String> {
        Ok(self.leftovers.get(v.name).is_some_and(|l| l.moved))
    }
    fn test_leftover(&mut self, v: &Volume, _name: &str, s: &Secret) -> Result<Opened, String> {
        Ok(if self.leftovers.get(v.name).is_some_and(|l| l.pass == text(s)) { Opened::Ok } else { Opened::WrongPassphrase })
    }
    fn restore(&mut self, v: &Volume, name: &str) -> Result<(), String> {
        self.log.push(format!("restore {} {name}", v.name));
        let pass = self.leftovers[v.name].pass.clone();
        self.keys.insert(v.name, vec![pass]);
        self.states.insert(v.name, State::Unfinished);
        Ok(())
    }
    fn clear_leftovers(&mut self, v: &Volume) -> Result<(), String> {
        self.log.push(format!("clear {}", v.name));
        self.leftovers.remove(v.name);
        Ok(())
    }
    fn init(&mut self, v: &Volume, s: &Secret) -> Result<(), String> {
        self.log.push(format!("init {}", v.name));
        self.keys.insert(v.name, vec![text(s)]);
        self.states.insert(v.name, State::Unfinished);
        Ok(())
    }
    fn resume(&mut self, v: &Volume, s: &Secret, _op: &mut Operator) -> Result<(), String> {
        self.log.push(format!("resume {}", v.name));
        assert!(self.keys[v.name].contains(&text(s)), "resumed with a passphrase the volume takes");
        if let Some(i) = self.resume_refused_once.iter().position(|n| *n == v.name) {
            self.resume_refused_once.remove(i);
            return Err("Device requires reencryption recovery. Run repair first.".into());
        }
        self.states.insert(v.name, State::Finished);
        Ok(())
    }
    fn repair(&mut self, v: &Volume, _s: &Secret) -> Result<(), String> {
        self.log.push(format!("repair {}", v.name));
        Ok(())
    }
    fn test(&mut self, v: &Volume, s: &Secret) -> Result<Opened, String> {
        Ok(if self.keys.get(v.name).is_some_and(|k| k.contains(&text(s))) { Opened::Ok } else { Opened::WrongPassphrase })
    }
    fn open(&mut self, v: &Volume, s: &Secret) -> Result<PathBuf, String> {
        self.log.push(format!("open {}", v.name));
        assert!(self.keys[v.name].contains(&text(s)));
        Ok(Path::new("/dev/mapper").join(v.mapping))
    }
    fn fill(&mut self, mapped: &Path) -> Result<(), String> {
        self.log.push(format!("fill {}", mapped.display()));
        Ok(())
    }
    fn close(&mut self, v: &Volume) -> Result<(), String> {
        self.log.push(format!("close {}", v.name));
        Ok(())
    }
    fn add_key(&mut self, v: &Volume, current: &Secret, new: &Secret) -> Result<(), String> {
        self.log.push(format!("add {}", v.name));
        let keys = self.keys.get_mut(v.name).unwrap();
        assert!(keys.contains(&text(current)), "the current one authorises it");
        keys.push(text(new));
        Ok(())
    }
    fn remove_key(&mut self, v: &Volume, s: &Secret) -> Result<(), String> {
        self.log.push(format!("remove {}", v.name));
        self.keys.get_mut(v.name).unwrap().retain(|k| *k != text(s));
        Ok(())
    }
    fn other_slot(&mut self) -> Option<(String, bool)> {
        self.other.clone()
    }
}

fn volumes() -> [Volume; 2] {
    [Volume::state(PathBuf::from("/dev/vda4")), Volume::data(PathBuf::from("/dev/vda5"))]
}

const PLAIN: State = State::Plain { errors: false, encrypting: false };
const LABELLED: State = State::Plain { errors: false, encrypting: true };

/// The steps of one volume's end, in order.
fn end_of(name: &str) -> Vec<String> {
    let lower = name.to_lowercase();
    vec![
        format!("open {name}"),
        format!("fsck /dev/mapper/embra-{lower} -p"),
        format!("fill /dev/mapper/embra-{lower}"),
        format!("label /dev/mapper/embra-{lower} {name}"),
        format!("close {name}"),
        format!("clear {name}"),
    ]
}

/// A plain volume's steps once it is checked.
fn converted(name: &str, dev: &str) -> Vec<String> {
    let mut steps = vec![
        format!("label {dev} embra-encrypting"),
        format!("shrink {name} 480"),
        format!("init {name}"),
        format!("resume {name}"),
    ];
    steps.extend(end_of(name));
    steps
}

#[test]
fn a_plain_volume_is_checked_shrunk_encrypted_and_filled_in_that_order() {
    let mut m = Machine::new(PLAIN, PLAIN);
    let mut op = Operator::scripted(&["yes", PASS, PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    let mut want = vec!["fsck /dev/vda4 -p".to_string(), "fsck /dev/vda5 -p".to_string()];
    want.extend(converted("STATE", "/dev/vda4"));
    want.extend(converted("DATA", "/dev/vda5"));
    assert_eq!(m.log, want, "both checked first, then STATE whole, then DATA whole");
    assert_eq!(m.keys["STATE"], [PASS]);
    assert_eq!(m.keys["DATA"], [PASS], "one passphrase for both");
    let said = op.transcript();
    assert!(said.contains(FIRST_SCREEN[0]) && said.contains(CONFIRM), "a fresh start says what it means first");
    // A volume shrunk already (by a run a cut stopped before its label) is not shrunk again.
    let mut m = Machine::new(PLAIN, PLAIN);
    m.fs.insert("STATE", 480 * MIB);
    let mut op = Operator::scripted(&["yes", PASS, PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    assert!(!m.log.contains(&"shrink STATE 480".to_string()) && m.log.contains(&"shrink DATA 480".to_string()));
}

#[test]
fn a_volume_without_32_mib_to_give_is_refused_and_nothing_is_changed() {
    let mut m = Machine::new(PLAIN, PLAIN);
    m.min.insert("DATA", 490 * MIB);
    let mut op = Operator::scripted(&["yes", PASS, PASS]);
    let Outcome::Refused(why) = encrypt_with(&mut m, &volumes(), &mut op) else { panic!("refused") };
    for said in [
        "DATA cannot give the 32 MiB its LUKS2 header takes: resize2fs estimates that DATA cannot be smaller than 490 MiB of its 512 MiB",
        "too little free room to move what lies in its last 32 MiB",
        "Free room on DATA (a native model: /native remove; older snapshots: /backup delete) or give it a larger disk",
        "choose Encrypt STATE and DATA in the boot menu again; nothing of the encryption was done",
    ] {
        assert!(why.contains(said), "{why}");
    }
    assert!(!why.contains("its files need"), "the estimate is resize2fs's, not what the files take: {why}");
    assert_eq!(m.log, ["fsck /dev/vda4 -p", "fsck /dev/vda5 -p"], "the checks alone: not even STATE, which had room, is shrunk");
    assert_eq!(m.listed, ["DATA"], "the free room counted where the estimate refused, and only there");
    assert!(!op.transcript().contains(NEW_PROMPT), "refused before the passphrase is asked");
    // Exactly the room is enough, and nothing is counted then.
    let mut m = Machine::new(PLAIN, PLAIN);
    m.min.insert("DATA", 480 * MIB);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&["yes", PASS, PASS])), Outcome::Done));
    assert!(m.listed.is_empty() && m.log.contains(&"shrink DATA 480".to_string()));
    // STATE is told what makes room on STATE.
    let mut m = Machine::new(PLAIN, PLAIN);
    m.min.insert("STATE", 500 * MIB);
    let Outcome::Refused(why) = encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&["yes", PASS, PASS])) else { panic!("refused") };
    assert!(why.contains("STATE cannot be smaller than 500 MiB of its 512 MiB") && why.contains("Free room on STATE, then") && !why.contains("native"), "{why}");
}

/// resize2fs's estimate runs high on a filesystem with `flex_bg` (a DATA
/// holding a native model was refused with more than a gibibyte free):
/// where the listing shows the room, the shrink is forced, and said so.
#[test]
fn a_volume_whose_estimate_refuses_is_shrunk_forced_where_its_free_room_was_counted() {
    let mut m = Machine::new(PLAIN, PLAIN);
    m.min.insert("DATA", 512 * MIB);
    m.fits.insert("DATA", Ok(true));
    let mut op = Operator::scripted(&["yes", PASS, PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    let mut want = vec!["fsck /dev/vda4 -p".to_string(), "fsck /dev/vda5 -p".to_string()];
    want.extend(converted("STATE", "/dev/vda4"));
    let mut data = converted("DATA", "/dev/vda5");
    data[1] = "shrink DATA 480 forced".to_string();
    want.extend(data);
    assert_eq!(m.log, want, "STATE shrunk as resize2fs judges, DATA forced");
    assert_eq!(m.listed, ["DATA"]);
    let said = op.transcript();
    assert!(said.contains("DATA: shrinking its filesystem by 32 MiB, forced: resize2fs's estimate runs high, and its free room was counted"), "{said}");
    assert!(said.contains("STATE: shrinking its filesystem by 32 MiB\n"), "{said}");
    // A listing that could not be read refuses, and says why.
    let mut m = Machine::new(PLAIN, PLAIN);
    m.min.insert("DATA", 512 * MIB);
    m.fits.insert("DATA", Err("dumpe2fs: Bad magic number in super-block".into()));
    let Outcome::Refused(why) = encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&["yes", PASS, PASS])) else { panic!("refused") };
    assert!(why.contains("(its free room could not be counted: dumpe2fs: Bad magic number in super-block)") && why.contains("nothing of the encryption was done"), "{why}");
    assert_eq!(m.log, ["fsck /dev/vda4 -p", "fsck /dev/vda5 -p"]);
}

#[test]
fn resize2fs_is_forced_only_where_the_room_was_counted() {
    let dev = Path::new("/dev/vda5");
    assert_eq!(shrink_args(dev, 480 * MIB, Shrink::Checked), ["/dev/vda5", "491520K"]);
    assert_eq!(shrink_args(dev, 480 * MIB, Shrink::Forced), ["-f", "/dev/vda5", "491520K"]);
}

/// C12: a cut just after STATE was encrypted fell into DATA's shrink, which
/// left DATA plain and saying it has errors. The boot after it checks DATA
/// before it measures it, and DATA is encrypted with STATE's passphrase.
/// A cut after the new header landed and before its keyslot did: the
/// volume reads as unfinished, its own keyslot refuses the passphrase, and
/// the leftover on the ESP opens with it. The header is put back from the
/// leftover, then resumed; with the volume's keyslot whole it is resumed
/// alone, and the stale leftover goes at its end.
#[test]
fn a_header_placed_without_its_keyslot_is_put_back_from_the_leftover() {
    let leftover = Leftover { name: "LUKS2-temp-77aa.new".into(), moved: true, pass: PASS.into() };
    let mut m = Machine::new(State::Unfinished, PLAIN);
    m.keys.insert("STATE", Vec::new());
    m.leftovers.insert("STATE", leftover.clone());
    let mut op = Operator::scripted(&[PASS]);
    let out = encrypt_with(&mut m, &volumes(), &mut op);
    assert!(matches!(out, Outcome::Done), "{out:?}");
    assert_eq!(&m.log[1..3], ["restore STATE LUKS2-temp-77aa.new", "resume STATE"], "{:?}", m.log);
    // The keyslot whole: resumed, no restore, the leftover cleared at the end.
    let mut m = Machine::new(State::Unfinished, PLAIN);
    m.keys.insert("STATE", vec![PASS.into()]);
    m.leftovers.insert("STATE", leftover);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&[PASS])), Outcome::Done));
    assert!(!m.log.iter().any(|l| l.starts_with("restore")), "{:?}", m.log);
    assert!(m.log.contains(&"clear STATE".to_string()));
}

/// The label comes before the shrink: a cut in the shrink leaves a volume
/// that embra-init sends to an encryption boot, never one a normal boot
/// mounts half shrunk.
#[test]
fn a_volume_is_labelled_before_it_is_shrunk() {
    let mut m = Machine::new(PLAIN, PLAIN);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&["yes", PASS, PASS])), Outcome::Done));
    for (dev, name) in [("/dev/vda4", "STATE"), ("/dev/vda5", "DATA")] {
        let label = m.log.iter().position(|l| *l == format!("label {dev} embra-encrypting")).expect("labelled");
        let shrink = m.log.iter().position(|l| *l == format!("shrink {name} 480")).expect("shrunk");
        assert!(label < shrink, "{name}: {:?}", m.log);
    }
}

#[test]
fn a_volume_a_cut_left_with_errors_is_checked_before_it_is_measured() {
    let mut m = Machine::new(State::Finished, State::Plain { errors: true, encrypting: false });
    m.keys.insert("STATE", vec![PASS.into()]);
    let mut op = Operator::scripted(&[PASS]);
    let out = encrypt_with(&mut m, &volumes(), &mut op);
    assert!(matches!(out, Outcome::Done), "{out:?}");
    assert_eq!(m.log[0], "fsck /dev/vda5 -p", "checked first");
    assert!(m.log.contains(&"shrink DATA 480".to_string()));
    assert_eq!(m.keys["DATA"], [PASS]);
}

#[test]
fn a_finished_volume_is_only_filled_and_an_unfinished_one_is_repaired_and_resumed() {
    let mut m = Machine::new(State::Finished, State::Unfinished);
    m.keys.insert("STATE", vec![PASS.into()]);
    m.keys.insert("DATA", vec![PASS.into()]);
    m.resume_refused_once.push("DATA");
    let mut op = Operator::scripted(&[PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    let mut want = end_of("STATE");
    want.extend(["resume DATA".to_string(), "repair DATA".to_string(), "resume DATA".to_string()]);
    assert!(!m.log.iter().any(|l| l.starts_with("fsck /dev/vda")), "nothing plain to check");
    want.extend(end_of("DATA"));
    assert_eq!(m.log, want);
    let said = op.transcript();
    assert!(!said.contains(CONFIRM) && !said.contains(NEW_PROMPT), "taken up, not started: no first screen, no new passphrase");
    assert!(said.contains(EXISTING_PROMPT));
    assert!(said.contains(UNDER_WAY) && said.contains(ENCRYPTED) && !said.contains(ALREADY), "{said}");
}

/// C12: the entry chosen on a machine whose volumes are both encrypted (the
/// scratch VM kept its knob over the conversion's restart) said an
/// encryption was under way. It says they are encrypted already, takes the
/// passphrase once, and does each volume's end and nothing else.
#[test]
fn on_an_encrypted_machine_the_entry_says_so_and_does_each_volumes_end_alone() {
    let mut m = Machine::new(State::Finished, State::Finished);
    m.keys.insert("STATE", vec![PASS.into()]);
    m.keys.insert("DATA", vec![PASS.into()]);
    let mut op = Operator::scripted(&["not the passphrase", PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    let mut want = end_of("STATE");
    want.extend(end_of("DATA"));
    assert_eq!(m.log, want, "each volume's end alone");
    assert_eq!((&m.keys["STATE"], &m.keys["DATA"]), (&vec![PASS.to_string()], &vec![PASS.to_string()]), "no key changed");
    let said = op.transcript();
    assert!(said.contains(ALREADY) && said.contains(CHECKED), "{said}");
    assert!(!said.contains(UNDER_WAY) && !said.contains(ENCRYPTED) && !said.contains(CONFIRM) && !said.contains(NEW_PROMPT), "{said}");
    assert!(said.contains("That passphrase does not open it."), "a wrong one is asked again");
}

#[test]
fn data_is_encrypted_with_the_passphrase_state_already_takes() {
    let mut m = Machine::new(State::Finished, PLAIN);
    m.keys.insert("STATE", vec![PASS.into()]);
    // A wrong one first: asked again, nothing done with it.
    let mut op = Operator::scripted(&["not the passphrase", PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    assert_eq!(m.keys["DATA"], [PASS]);
    let mut want = vec!["fsck /dev/vda5 -p".to_string()];
    want.extend(end_of("STATE"));
    want.extend(converted("DATA", "/dev/vda5"));
    assert_eq!(m.log, want);
    assert!(op.transcript().contains("That passphrase does not open it."));
}

#[test]
fn the_new_passphrase_is_asked_twice_and_two_that_differ_change_nothing() {
    let mut m = Machine::new(PLAIN, PLAIN);
    let mut op = Operator::scripted(&["yes", "first passphrase", "other passphrase", "short", "good passphrase", "good passphrase"]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    assert_eq!(m.keys["STATE"], ["good passphrase"]);
    let said = op.transcript();
    assert!(said.contains(DIFFER) && said.contains("at least 8 characters"), "{said}");
    // The answers end after a pair that differs: nothing of the encryption
    // is done (the checks before the passphrase alone).
    let mut m = Machine::new(PLAIN, PLAIN);
    let mut op = Operator::scripted(&["yes", "first passphrase", "other passphrase"]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Refused(_)));
    assert_eq!(m.log, ["fsck /dev/vda4 -p", "fsck /dev/vda5 -p"]);
    // Not confirmed: nothing either.
    let mut m = Machine::new(PLAIN, PLAIN);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&["y", PASS, PASS])), Outcome::Refused(_)), "the word yes, not y");
    assert!(m.log.is_empty());
}

#[test]
fn the_transcript_never_holds_the_passphrase() {
    let mut m = Machine::new(PLAIN, PLAIN);
    let mut op = Operator::scripted(&["yes", "xq-first-passphrase", "xq-other-passphrase", "xq-good-passphrase", "xq-good-passphrase"]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    let mut said = op.transcript();
    let mut op = Operator::scripted(&["xq-good-passphrase", "xq-newer-passphrase", "xq-newer-passphrase"]);
    m.states = HashMap::from([("STATE", State::Finished), ("DATA", State::Finished)]);
    assert!(matches!(passphrase_with(&mut m, &volumes(), &mut op), Outcome::Done));
    said.push_str(&op.transcript());
    assert!(!said.contains("xq-"), "{said}");
}

#[test]
fn outside_an_encryption_boot_the_command_is_refused() {
    let Outcome::Refused(why) = encrypt_command(&mut Operator::scripted(&[])) else { panic!("refused") };
    assert!(why.contains("not an encryption boot"), "{why}");
    let Outcome::Refused(why) = passphrase_command(&mut Operator::scripted(&[])) else { panic!("refused") };
    assert!(why.contains("not a passphrase boot"), "{why}");
}

#[test]
fn a_fallback_slot_that_cannot_unlock_must_be_confirmed() {
    let mut m = Machine::new(PLAIN, PLAIN);
    m.other = Some(("0.30.0 (abc)".into(), false));
    let mut op = Operator::scripted(&["yes", "no"]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Refused(_)));
    assert!(m.log.is_empty());
    let said = op.transcript();
    assert!(said.contains("The other slot holds embraOS 0.30.0 (abc), which cannot open encrypted volumes"), "{said}");
    // What the operator is told is what happens: GRUB's own fallback goes back
    // to the running slot, never to this one (the ladder of grub.cfg.in); the
    // slot starts only when it is chosen by hand, and halts in its embra-init.
    assert!(said.contains("GRUB does not start it on its own"), "{said}");
    assert!(said.contains("chosen by hand in the boot menu it halts at its start"), "{said}");
    assert!(said.contains("a rollback to it is refused"), "{said}");
    let mut op = Operator::scripted(&["yes", "yes", PASS, PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    // A slot that can open them is not asked about.
    let mut m = Machine::new(PLAIN, PLAIN);
    m.other = Some(("0.31.0 (def)".into(), true));
    let mut op = Operator::scripted(&["yes", PASS, PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    assert!(!op.transcript().contains("other slot"));
}

#[test]
fn cryptsetup_is_started_in_a_directory_it_can_write() {
    // Its temporary header goes into its working directory (C0, item 1):
    // the volume's directory on the ESP, mounted read-write for the call.
    assert_eq!(volumes()[0].esp_dir(), Path::new("embraos-encrypt/state"));
    assert_eq!(volumes()[1].esp_dir(), Path::new("embraos-encrypt/data"));
    let src = include_str!("../encrypt.rs");
    let init = &src[src.find("    fn init(&mut self, v: &Volume, s: &Secret) -> Result<(), String> {").expect("Real::init")..];
    let init = &init[..init.find("\n    }\n").expect("its end")];
    assert!(init.contains("self.on_esp(v, false, |dir| {"), "the ESP read-write");
    assert!(init.contains("std::fs::create_dir_all(dir)"));
    assert!(init.contains("Some(s),\n                    dir,\n"), "the directory is cryptsetup's working directory");
}

#[test]
fn a_cut_placement_is_put_back_from_the_leftover_on_the_esp() {
    let leftover = Leftover { name: "LUKS2-temp-0bc2.new".into(), moved: true, pass: PASS.into() };
    // C0: the volume still looks like ext4, its label says an encryption was under way.
    for state in [LABELLED, State::Unreadable] {
        let mut m = Machine::new(state, PLAIN);
        m.leftovers.insert("STATE", leftover.clone());
        let mut op = Operator::scripted(&[PASS]);
        assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done), "{state:?}");
        let mut want = vec!["fsck /dev/vda5 -p".to_string(), "restore STATE LUKS2-temp-0bc2.new".to_string(), "resume STATE".to_string()];
        want.extend(end_of("STATE"));
        want.extend(converted("DATA", "/dev/vda5"));
        assert_eq!(m.log, want, "{state:?}");
        assert!(op.transcript().contains("putting it back from the copy on the ESP"));
    }
    // A leftover from before the move ended: the volume's head is
    // untouched; the leftover goes, and the conversion starts again.
    let mut m = Machine::new(LABELLED, PLAIN);
    m.leftovers.insert("STATE", Leftover { moved: false, ..leftover.clone() });
    m.fs.insert("STATE", 480 * MIB);
    let mut op = Operator::scripted(&[PASS, PASS]);
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut op), Outcome::Done));
    assert_eq!(&m.log[..3], ["fsck /dev/vda4 -p", "fsck /dev/vda5 -p", "clear STATE"]);
    assert!(!op.transcript().contains(CONFIRM), "a run already confirmed is taken up");
    // An unreadable header without a copy: refused, nothing changed.
    let mut m = Machine::new(State::Unreadable, PLAIN);
    let Outcome::Refused(why) = encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&[PASS])) else { panic!() };
    assert!(why.contains("cannot be read, and the ESP holds no copy") && m.log.is_empty(), "{why}");
    // LUKS1 and anything else: refused before a question.
    for state in [State::Luks1, State::Other] {
        let mut m = Machine::new(PLAIN, state);
        assert!(matches!(encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&[])), Outcome::Refused(_)));
        assert!(m.log.is_empty());
    }
}

#[test]
fn an_e2fsck_that_leaves_errors_asks_before_it_fixes_them_all() {
    let mut m = Machine::new(PLAIN, PLAIN);
    m.fsck_codes = vec![4];
    let mut op = Operator::scripted(&["yes", "no"]);
    let Outcome::Refused(why) = encrypt_with(&mut m, &volumes(), &mut op) else { panic!("refused") };
    assert!(why.contains("exit 4") && why.contains("nothing of the encryption was done"), "{why}");
    assert_eq!(m.log, ["fsck /dev/vda4 -p"], "no shrink, no label, no encryption, and DATA not checked");
    assert!(!op.transcript().contains(NEW_PROMPT), "no passphrase asked");
    let mut m = Machine::new(PLAIN, PLAIN);
    m.fsck_codes = vec![4, 1];
    assert!(matches!(encrypt_with(&mut m, &volumes(), &mut Operator::scripted(&["yes", "yes", PASS, PASS])), Outcome::Done));
    assert_eq!(&m.log[..5], ["fsck /dev/vda4 -p", "fsck /dev/vda4 -y", "fsck /dev/vda5 -p", "label /dev/vda4 embra-encrypting", "shrink STATE 480"]);
}

#[test]
fn the_new_passphrase_is_on_both_volumes_before_the_old_one_leaves_either() {
    let old = "the old passphrase";
    let new = "the new passphrase";
    let mut m = Machine::new(State::Finished, State::Finished);
    m.keys.insert("STATE", vec![old.into()]);
    m.keys.insert("DATA", vec![old.into()]);
    let mut op = Operator::scripted(&[old, new, new]);
    assert!(matches!(passphrase_with(&mut m, &volumes(), &mut op), Outcome::Done));
    assert_eq!(m.log, ["add STATE", "add DATA", "remove STATE", "remove DATA"]);
    assert_eq!(m.keys["STATE"], [new]);
    assert_eq!(m.keys["DATA"], [new]);
    // A run a cut stopped after STATE: the second adds to DATA alone, then removes the old from both.
    let mut m = Machine::new(State::Finished, State::Finished);
    m.keys.insert("STATE", vec![old.into(), new.into()]);
    m.keys.insert("DATA", vec![old.into()]);
    assert!(matches!(passphrase_with(&mut m, &volumes(), &mut Operator::scripted(&[old, new, new])), Outcome::Done));
    assert_eq!(m.log, ["add DATA", "remove STATE", "remove DATA"]);
    // A wrong current one is asked again; the new one equal to it changes nothing.
    let mut m = Machine::new(State::Finished, State::Finished);
    m.keys.insert("STATE", vec![old.into()]);
    m.keys.insert("DATA", vec![old.into()]);
    let mut op = Operator::scripted(&["not it at all", old, old, old]);
    assert!(matches!(passphrase_with(&mut m, &volumes(), &mut op), Outcome::Nothing(_)));
    assert!(m.log.is_empty() && op.transcript().contains("opens neither STATE nor DATA"));
    // A machine that is not encrypted: refused.
    let mut m = Machine::new(PLAIN, PLAIN);
    assert!(matches!(passphrase_with(&mut m, &volumes(), &mut Operator::scripted(&[])), Outcome::Refused(_)));
}

#[test]
fn a_progress_line_of_cryptsetups_is_said_as_a_share() {
    let line = r#"{"device":"/dev/vdc","device_bytes":"335544320","device_size":"1056965120","speed":"311986086","eta_ms":"2366","time_ms":"1021"}"#;
    assert_eq!(progress_line("DATA", line).as_deref(), Some("DATA: 31% encrypted (0.3 of 1.0 GiB)"));
    assert_eq!(progress_line("DATA", "not json"), None);
    assert_eq!(progress_line("DATA", r#"{"device_bytes":"1","device_size":"0"}"#), None);
}
