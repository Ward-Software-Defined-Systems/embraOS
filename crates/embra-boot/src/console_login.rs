//! The console login: the operator's console passphrase, which guards every
//! console of the OS beside the web console's access token, and the signal
//! that locks the consoles at once.
//!
//! The record is the passphrase's hash and the idle time after which a
//! console locks itself, in a directory of STATE that is root's alone
//! ([`crate::private_file`]). The brain writes it: the first boot's
//! question, `/login` and `/lock after`. embra-web reads it at each request
//! and the serial console at each look; embrad removes it at a boot whose
//! kernel line says `embra.loginreset=1`, the way back for a forgotten
//! passphrase. The hash is made and checked by `embra_tools_core::login`;
//! this module only keeps it. No tool reads the record: the brain's read
//! jail refuses STATE.
//!
//! The record is the instance's, unlike the web console's token, which is
//! the machine's: a snapshot carries it and a restore brings it back.
//!
//! The lock signal is a stamp on the boot's `/run`, sixteen fresh hex
//! characters a lock. A console that sees the stamp change locks: `/lock`
//! and the web page's Lock control write one. A passphrase set, changed or
//! turned off locks the consoles by itself: each reads the record.

use std::io;
use std::path::Path;
use std::time::Duration;

/// The directory's name under STATE.
pub const DIR_NAME: &str = "console-login";
/// The directory.
pub const DIR: &str = "/embra/state/console-login";
/// The record's file in it.
pub const RECORD_NAME: &str = "record";
/// The lock signal: a stamp a console compares with the one it saw last.
pub const LOCK_PATH: &str = "/run/embra/console-lock";
/// The idle time a passphrase is set with, unless the operator names
/// another (William, 2026-12-05).
pub const DEFAULT_IDLE_MINUTES: u32 = 30;
/// The record's form, written as `v=`.
pub const VERSION: u32 = 1;

/// After how long without the operator's input a console locks itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Idle {
    /// After this many minutes, one or more.
    After(u32),
    /// Never by itself: only `/lock`, the page's Lock control and a restart
    /// lock it.
    Never,
}

impl Idle {
    /// The record's number: the minutes, `0` for never.
    pub fn from_minutes(minutes: u32) -> Idle {
        if minutes == 0 { Idle::Never } else { Idle::After(minutes) }
    }

    pub fn minutes(self) -> u32 {
        match self {
            Idle::After(minutes) => minutes,
            Idle::Never => 0,
        }
    }

    /// Whether a console stays open for longer under this one than under
    /// the other. Never is longer than any time.
    pub fn longer_than(self, other: Idle) -> bool {
        match (self, other) {
            (Idle::After(this), Idle::After(other)) => this > other,
            (Idle::Never, Idle::After(_)) => true,
            (_, Idle::Never) => false,
        }
    }

    /// The time, or none for never.
    pub fn duration(self) -> Option<Duration> {
        match self {
            Idle::After(minutes) => Some(Duration::from_secs(u64::from(minutes) * 60)),
            Idle::Never => None,
        }
    }
}

/// How the console login stands on a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// No record: no passphrase was ever set on this machine, or it was
    /// reset. The consoles are as they were before the login existed, and
    /// the brain asks the operator once a boot to set one.
    Unset,
    /// The operator turned the login off (when, in seconds since the epoch).
    Off { at: u64 },
    /// A passphrase is set: its hash (a PHC string), the idle time, and when
    /// it was set.
    Set { hash: String, idle: Idle, at: u64 },
    /// A record that cannot be read, with why. The consoles stay locked: a
    /// record that was set must not open them by being damaged. The way out
    /// is the reset from the boot menu.
    Unreadable(String),
}

impl Standing {
    /// Whether a console needs the passphrase: set, or a record that cannot
    /// be read.
    pub fn guards(&self) -> bool {
        matches!(self, Standing::Set { .. } | Standing::Unreadable(_))
    }

    /// The idle time while a passphrase is set.
    pub fn idle(&self) -> Option<Idle> {
        match self {
            Standing::Set { idle, .. } => Some(*idle),
            Standing::Unset | Standing::Off { .. } | Standing::Unreadable(_) => None,
        }
    }
}

/// A hash as the record keeps it: an Argon2 PHC string on one line.
fn hash_ok(hash: &str) -> bool {
    hash.starts_with("$argon2") && hash.len() <= 512 && hash.bytes().all(|b| b.is_ascii_graphic())
}

/// Parses a record: `key=value` a line, split at the first `=` (a PHC
/// string holds `=`). The known fields each once and of their form; a key
/// this release does not know is passed over, so that a rollback from a
/// later release that wrote one leaves the login as it was. Anything else is
/// [`Standing::Unreadable`].
pub fn parse(text: &str) -> Standing {
    let (mut version, mut state, mut hash, mut idle, mut at) = (None, None, None, None, None);
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
        let shown: String = line.chars().take(60).collect();
        let Some((key, value)) = line.split_once('=') else {
            return Standing::Unreadable(format!("{shown}: not a line of the record"));
        };
        let (key, value) = (key.trim(), value.trim());
        let slot = match key {
            "v" => &mut version,
            "state" => &mut state,
            "hash" => &mut hash,
            "idle_minutes" => &mut idle,
            "at" => &mut at,
            _ => continue,
        };
        if slot.replace(value.to_string()).is_some() {
            return Standing::Unreadable(format!("{key}: named twice"));
        }
    }
    match version.as_deref().map(str::parse::<u32>) {
        Some(Ok(v)) if v >= 1 => {}
        _ => return Standing::Unreadable("the record names no form (v)".to_string()),
    }
    let Some(Ok(at)) = at.as_deref().map(str::parse::<u64>) else {
        return Standing::Unreadable("the record names no time (at)".to_string());
    };
    match state.as_deref() {
        Some("off") => Standing::Off { at },
        Some("set") => {
            let Some(hash) = hash.filter(|hash| hash_ok(hash)) else {
                return Standing::Unreadable("the record holds no hash of a passphrase".to_string());
            };
            let Some(Ok(minutes)) = idle.as_deref().map(str::parse::<u32>) else {
                return Standing::Unreadable("the record names no idle time".to_string());
            };
            Standing::Set { hash, idle: Idle::from_minutes(minutes), at }
        }
        _ => Standing::Unreadable("the record says neither set nor off".to_string()),
    }
}

/// The record's text for a standing that is written: set or off.
pub fn render(standing: &Standing) -> Option<String> {
    match standing {
        Standing::Set { hash, idle, at } if hash_ok(hash) => {
            Some(format!("v={VERSION}\nstate=set\nhash={hash}\nidle_minutes={}\nat={at}\n", idle.minutes()))
        }
        Standing::Off { at } => Some(format!("v={VERSION}\nstate=off\nat={at}\n")),
        Standing::Set { .. } | Standing::Unset | Standing::Unreadable(_) => None,
    }
}

/// How the login stands in this directory. No record is [`Standing::Unset`];
/// a record that cannot be read, for any reason but its absence, is
/// [`Standing::Unreadable`].
pub fn read(dir: &Path) -> Standing {
    ask(dir).unwrap_or_else(cannot_be_read)
}

/// [`read`], for a program that asks over and over and knows how the login
/// stood: an error is one that says nothing of the record, since this
/// process or the machine had no descriptor or no memory left to open it.
pub fn ask(dir: &Path) -> io::Result<Standing> {
    match std::fs::read_to_string(dir.join(RECORD_NAME)) {
        Ok(text) => Ok(parse(&text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Standing::Unset),
        Err(e) if says_nothing(&e) => Err(e),
        Err(e) => Ok(cannot_be_read(e)),
    }
}

fn cannot_be_read(e: io::Error) -> Standing {
    Standing::Unreadable(format!("the record cannot be read: {e}"))
}

/// Whether an error is the want of a descriptor or of memory, and so no word
/// on the file that was to be opened.
fn says_nothing(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM))
}

/// Writes the record whole and private. Only set and off are written.
pub fn write(dir: &Path, standing: &Standing) -> io::Result<()> {
    let text = render(standing).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a standing a record holds"))?;
    crate::private_file::write(dir, RECORD_NAME, &text)
}

/// Removes the record: the login is unset. Whether there was one.
pub fn remove(dir: &Path) -> io::Result<bool> {
    match std::fs::remove_file(dir.join(RECORD_NAME)) {
        Ok(()) => {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Writes a new lock stamp: every console locks. The stamp is written
/// beside the file and renamed over it, so a reader sees an old stamp or a
/// new one. The stamp written.
pub fn lock_now(path: &Path) -> io::Result<String> {
    use io::Read;
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let stamp: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    crate::whole::write(path, format!("{stamp}\n").as_bytes())?;
    Ok(stamp)
}

/// The lock stamp, or none when no lock was asked for in this boot.
pub fn lock_stamp(path: &Path) -> Option<String> {
    ask_lock_stamp(path).unwrap_or(None)
}

/// [`lock_stamp`], with an error as [`ask`] has it.
pub fn ask_lock_stamp(path: &Path) -> io::Result<Option<String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if says_nothing(&e) => return Err(e),
        Err(_) => return Ok(None),
    };
    let stamp = text.trim();
    Ok((stamp.len() == 16 && stamp.bytes().all(|b| b.is_ascii_hexdigit())).then(|| stamp.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhhc2g";

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-console-login-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A record is set with its hash and idle time, or off, or there is
    /// none; every other text is unreadable and keeps the consoles locked.
    #[test]
    fn a_record_is_set_off_or_absent_and_anything_else_is_unreadable() {
        assert_eq!(
            parse(&format!("v=1\nstate=set\nhash={HASH}\nidle_minutes=30\nat=1764970000\n")),
            Standing::Set { hash: HASH.to_string(), idle: Idle::After(30), at: 1_764_970_000 }
        );
        assert_eq!(parse(&format!("v=1\nstate=set\nhash={HASH}\nidle_minutes=0\nat=1\n")).idle(), Some(Idle::Never));
        assert_eq!(parse("v=1\nstate=off\nat=1764970000\n"), Standing::Off { at: 1_764_970_000 });
        for bad in [
            "",
            "garbage",
            "v=1\nstate=set\nidle_minutes=30\nat=1\n",
            &format!("v=1\nstate=set\nhash={HASH}\nat=1\n"),
            &format!("v=1\nstate=set\nhash={HASH}\nidle_minutes=thirty\nat=1\n"),
            &format!("v=1\nstate=set\nhash={HASH}\nidle_minutes=-5\nat=1\n"),
            "v=1\nstate=set\nhash=plaintext\nidle_minutes=30\nat=1\n",
            &format!("v=1\nstate=set\nhash={HASH} x\nidle_minutes=30\nat=1\n"),
            &format!("state=set\nhash={HASH}\nidle_minutes=30\nat=1\n"),
            &format!("v=0\nstate=set\nhash={HASH}\nidle_minutes=30\nat=1\n"),
            &format!("v=1\nstate=set\nhash={HASH}\nidle_minutes=30\n"),
            "v=1\nstate=open\nat=1\n",
            "v=1\nat=1\n",
            &format!("v=1\nstate=set\nstate=off\nhash={HASH}\nidle_minutes=30\nat=1\n"),
            &format!("v=1\nstate=set\nhash={HASH}\nhash={HASH}\nidle_minutes=30\nat=1\n"),
            "v=1\nstate=off\nat=1\nthis line has no equals sign\n",
        ] {
            assert!(matches!(parse(bad), Standing::Unreadable(_)), "{bad:?}");
            assert!(parse(bad).guards(), "an unreadable record keeps the consoles locked: {bad:?}");
        }
        assert!(!Standing::Unset.guards() && !Standing::Off { at: 1 }.guards());
        assert!(Standing::Set { hash: HASH.to_string(), idle: Idle::After(30), at: 1 }.guards());
    }

    /// A key this release does not know is passed over, and the record is
    /// read as before; a known key keeps its form.
    #[test]
    fn a_line_of_a_later_release_is_passed_over_and_the_known_fields_stay_strict() {
        let later = format!("v=2\nstate=set\nhash={HASH}\nidle_minutes=15\nat=7\nfactor=totp\n# a comment\n");
        assert_eq!(parse(&later), Standing::Set { hash: HASH.to_string(), idle: Idle::After(15), at: 7 });
        let later_off = "v=3\nstate=off\nat=7\nreason=operator\n";
        assert_eq!(parse(later_off), Standing::Off { at: 7 });
        assert!(matches!(parse(&format!("{later}idle_minutes=20\n")), Standing::Unreadable(_)), "a known key twice");
    }

    /// The record round-trips through its text, in a directory root's alone
    /// and a file 0600 from its first byte; it is removed whole, and an
    /// absent record is unset.
    #[test]
    fn the_record_is_written_private_and_whole_and_read_back() {
        let state = scratch("record");
        let dir = state.join(DIR_NAME);
        assert_eq!(read(&dir), Standing::Unset);
        let set = Standing::Set { hash: HASH.to_string(), idle: Idle::After(DEFAULT_IDLE_MINUTES), at: 1_764_970_000 };
        write(&dir, &set).unwrap();
        assert_eq!(read(&dir), set);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "the directory is root's alone");
            assert_eq!(std::fs::metadata(dir.join(RECORD_NAME)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!dir.join(format!("{RECORD_NAME}.tmp")).exists(), "no temporary file is left");
        let off = Standing::Off { at: 1_764_970_100 };
        write(&dir, &off).unwrap();
        assert_eq!(read(&dir), off);
        for not_written in [Standing::Unset, Standing::Unreadable("x".to_string()), Standing::Set { hash: "plain".to_string(), idle: Idle::Never, at: 1 }] {
            assert!(write(&dir, &not_written).is_err(), "{not_written:?}");
        }
        assert_eq!(read(&dir), off, "a refused write leaves the record");
        assert!(remove(&dir).unwrap());
        assert_eq!(read(&dir), Standing::Unset);
        assert!(!remove(&dir).unwrap(), "no record to remove is no error");
        std::fs::remove_dir_all(&state).unwrap();
        assert!(DIR.ends_with(DIR_NAME) && DIR.starts_with("/embra/state/"));
        assert_eq!(Idle::After(30).duration(), Some(Duration::from_secs(1800)));
        assert_eq!(Idle::Never.duration(), None);
    }

    /// Every lock is a stamp of its own, so a console that saw the last one
    /// sees the next; a missing or damaged stamp is no lock.
    #[test]
    fn a_lock_stamp_differs_each_time_it_is_written() {
        let run = scratch("lock");
        let path = run.join("embra").join("console-lock");
        assert_eq!(lock_stamp(&path), None);
        let first = lock_now(&path).unwrap();
        assert_eq!(lock_stamp(&path).as_deref(), Some(first.as_str()));
        let second = lock_now(&path).unwrap();
        assert_ne!(first, second);
        assert_eq!(lock_stamp(&path).as_deref(), Some(second.as_str()));
        std::fs::write(&path, "not a stamp\n").unwrap();
        assert_eq!(lock_stamp(&path), None);
        std::fs::remove_dir_all(&run).unwrap();
        assert!(LOCK_PATH.starts_with("/run/embra/"));
    }
}
