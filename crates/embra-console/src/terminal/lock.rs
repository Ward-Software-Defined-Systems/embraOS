//! The serial console's lock: the console passphrase at the serial line.
//!
//! The serial TUI (a boot with `embra.tui=1`) reads the console login's
//! record itself (`embra_boot::console_login`). Where a passphrase is set,
//! the screen comes up first and asks for it, and only then is the
//! conversation opened (`terminal::run_tui`); with no record, or the login
//! off, the console starts as it always did. While it runs, a look on the
//! loop's 200 ms tick locks it after the idle time without a key, when the
//! lock stamp changes (`/lock` at any console, the web page's Lock control),
//! or when the passphrase is changed; a lock is never an exit. While it is
//! locked every key goes here and none to the conversation (Esc is no
//! `/stop`), and the lock alone is drawn.
//!
//! The console that embra-web runs on its PTY (`EMBRA_WEB_PTY=1`) never
//! locks itself: the browser in front of it is the one that logs in, and the
//! web console's session layer holds it (`embra-web/src/login.rs`).
//!
//! Pure over instants: the loop passes the time, the record and the stamp.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use embra_boot::console_login::{Idle, Standing};
use embra_tools_core::login as passphrase;

/// What a key did while the console is locked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockKey {
    /// The passphrase being typed changed, or nothing happened.
    Typed,
    /// Enter: the typed passphrase is ready to be checked
    /// ([`Lock::submit`]).
    Submit,
}

#[derive(Debug)]
pub(crate) struct Lock {
    /// Whether this console guards itself: not on the web console's PTY.
    guards: bool,
    locked: bool,
    typed: String,
    said: Option<String>,
    last_input: Instant,
    idle: Option<Duration>,
    seen_hash: Option<String>,
    seen_stamp: Option<String>,
    tries: passphrase::Tries,
    last_answer: Instant,
    unreadable: bool,
}

fn hash_of(standing: &Standing) -> Option<String> {
    match standing {
        Standing::Set { hash, .. } => Some(hash.clone()),
        _ => None,
    }
}

impl Lock {
    /// The lock at the console's start: locked where a passphrase is set or
    /// the record cannot be read, on a console that guards itself.
    pub(crate) fn new(now: Instant, web_pty: bool, standing: &Standing, stamp: Option<String>) -> Lock {
        let guards = !web_pty;
        Lock {
            guards,
            locked: guards && standing.guards(),
            typed: String::new(),
            said: None,
            last_input: now,
            idle: standing.idle().and_then(Idle::duration),
            seen_hash: hash_of(standing),
            seen_stamp: stamp,
            tries: passphrase::Tries::default(),
            last_answer: now,
            unreadable: matches!(standing, Standing::Unreadable(_)),
        }
    }

    pub(crate) fn locked(&self) -> bool {
        self.locked
    }

    /// The masked passphrase as typed so far: one mark a character.
    pub(crate) fn shown(&self) -> String {
        "\u{2022}".repeat(self.typed.chars().count())
    }

    /// The last line the lock has to say: a wrong answer, a wait.
    pub(crate) fn said(&self) -> Option<&str> {
        self.said.as_deref()
    }

    /// Whether the record cannot be read: no passphrase opens the console,
    /// and the boot menu's reset is the way back.
    pub(crate) fn unreadable(&self) -> bool {
        self.unreadable
    }

    fn lock(&mut self) {
        self.locked = true;
        self.typed.clear();
        self.said = None;
    }

    /// The operator's key while the console is open: the idle time starts
    /// again.
    pub(crate) fn input(&mut self, now: Instant) {
        self.last_input = now;
    }

    /// The look on the loop's tick: the record and the lock stamp as they
    /// are now. A console that guards itself locks after the idle time
    /// without a key, at a new stamp, at another passphrase, and while the
    /// record cannot be read; it opens when the login is turned off or the
    /// record is gone.
    pub(crate) fn look(&mut self, now: Instant, standing: &Standing, stamp: Option<String>) {
        if !self.guards {
            return;
        }
        self.idle = standing.idle().and_then(Idle::duration);
        self.unreadable = matches!(standing, Standing::Unreadable(_));
        let hash = hash_of(standing);
        match standing {
            Standing::Unset | Standing::Off { .. } => {
                self.locked = false;
                self.typed.clear();
                self.said = None;
            }
            Standing::Unreadable(_) => self.lock(),
            Standing::Set { .. } => {
                let idled = self.idle.is_some_and(|d| now.duration_since(self.last_input) >= d);
                if !self.locked && (hash != self.seen_hash || stamp != self.seen_stamp || idled) {
                    self.lock();
                }
            }
        }
        self.seen_hash = hash;
        self.seen_stamp = stamp;
    }

    /// A key while the console is locked. Esc empties what was typed; it is
    /// no `/stop` here. No other key reaches the conversation.
    pub(crate) fn key(&mut self, key: KeyEvent) -> LockKey {
        match key.code {
            KeyCode::Enter => return LockKey::Submit,
            KeyCode::Backspace => {
                self.typed.pop();
            }
            KeyCode::Esc => self.typed.clear(),
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.typed.len() < passphrase::MAX_BYTES =>
            {
                self.typed.push(c);
            }
            _ => {}
        }
        LockKey::Typed
    }

    /// A paste while the console is locked: typed into the passphrase, its
    /// line breaks dropped.
    pub(crate) fn paste(&mut self, text: &str) {
        for c in text.chars().filter(|c| *c != '\r' && *c != '\n') {
            if self.typed.len() >= passphrase::MAX_BYTES {
                break;
            }
            self.typed.push(c);
        }
    }

    /// The typed passphrase to check, when it may be checked now: after
    /// three wrong answers in a row each further one waits
    /// (`passphrase::wait_after`), and the wait is said instead.
    pub(crate) fn submit(&mut self, now: Instant) -> Option<String> {
        let ready = self.last_answer + self.tries.wait();
        if now < ready {
            let seconds = ready.duration_since(now).as_secs().max(1);
            self.said = Some(format!("Wait {seconds} s before the next try."));
            return None;
        }
        Some(std::mem::take(&mut self.typed))
    }

    /// The check's answer.
    pub(crate) fn answered(&mut self, now: Instant, right: bool) {
        self.last_answer = now;
        if right {
            self.tries.succeeded();
            self.locked = false;
            self.said = None;
            self.last_input = now;
        } else {
            self.tries.failed();
            self.said = Some("That is not the console passphrase.".to_string());
        }
    }
}

/// Whether the passphrase typed opens the console: checked against the
/// record as it is now, on the caller's blocking pool.
pub(crate) fn check(typed: &str, standing: &Standing) -> bool {
    match standing {
        Standing::Set { hash, .. } => passphrase::verify(typed, hash),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH_A: &str = "$argon2id$v=19$m=64,t=1,p=1$c2l4dGVlbiBzYWx0IGIncw$AAAA";
    const HASH_B: &str = "$argon2id$v=19$m=64,t=1,p=1$c2l4dGVlbiBzYWx0IGIncw$BBBB";

    fn set(hash: &str, minutes: u32) -> Standing {
        Standing::Set { hash: hash.to_string(), idle: Idle::from_minutes(minutes), at: 1 }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_web_pty_console_never_locks_itself() {
        let t0 = Instant::now();
        let mut lock = Lock::new(t0, true, &set(HASH_A, 1), None);
        assert!(!lock.locked(), "the browser logs in, not the PTY's console");
        lock.look(t0 + Duration::from_secs(3600), &set(HASH_B, 1), Some("0123456789abcdef".into()));
        lock.look(t0 + Duration::from_secs(7200), &Standing::Unreadable("x".into()), None);
        assert!(!lock.locked());
        // The serial console with the same record starts locked.
        assert!(Lock::new(t0, false, &set(HASH_A, 1), None).locked());
        assert!(Lock::new(t0, false, &Standing::Unreadable("x".into()), None).locked());
        assert!(!Lock::new(t0, false, &Standing::Unset, None).locked(), "no record: as it always was");
        assert!(!Lock::new(t0, false, &Standing::Off { at: 1 }, None).locked());
    }

    #[test]
    fn the_console_locks_after_the_idle_time_and_a_key_starts_the_wait_again() {
        let t0 = Instant::now();
        let mut lock = Lock::new(t0, false, &Standing::Unset, None);
        let record = set(HASH_A, 30);
        lock.look(t0, &record, None);
        assert!(lock.locked(), "a passphrase set at another console: the hash is new");
        lock.answered(t0, true);
        assert!(!lock.locked());
        lock.look(t0 + Duration::from_secs(29 * 60), &record, None);
        assert!(!lock.locked());
        lock.input(t0 + Duration::from_secs(29 * 60));
        lock.look(t0 + Duration::from_secs(58 * 60), &record, None);
        assert!(!lock.locked(), "a key started the time again");
        lock.look(t0 + Duration::from_secs(59 * 60), &record, None);
        assert!(lock.locked(), "thirty minutes since the last key");
        // A new stamp locks at once; never, by itself, only by a stamp.
        lock.answered(t0 + Duration::from_secs(3600), true);
        let never = set(HASH_A, 0);
        lock.look(t0 + Duration::from_secs(3600 * 24 * 400), &never, None);
        assert!(!lock.locked());
        lock.look(t0 + Duration::from_secs(3600 * 24 * 400), &never, Some("0123456789abcdef".into()));
        assert!(lock.locked(), "/lock at another console");
        // The login turned off opens it.
        lock.look(t0 + Duration::from_secs(3600 * 24 * 401), &Standing::Off { at: 2 }, None);
        assert!(!lock.locked());
    }

    #[test]
    fn while_locked_every_key_goes_to_the_passphrase_and_none_to_the_conversation() {
        let t0 = Instant::now();
        let mut lock = Lock::new(t0, false, &set(HASH_A, 30), None);
        for c in "open sesame".chars() {
            assert_eq!(lock.key(key(KeyCode::Char(c))), LockKey::Typed);
        }
        assert_eq!(lock.shown(), "\u{2022}".repeat(11), "masked");
        assert_eq!(lock.key(key(KeyCode::Esc)), LockKey::Typed, "Esc is no /stop");
        assert_eq!(lock.shown(), "", "it empties what was typed");
        lock.paste("open sesame now\r\n");
        assert_eq!(lock.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), LockKey::Typed, "a chord types nothing");
        assert_eq!(lock.key(key(KeyCode::Enter)), LockKey::Submit);
        assert_eq!(lock.submit(t0).as_deref(), Some("open sesame now"));
        // Wrong three times: answered at once; the fourth waits.
        for _ in 0..3 {
            lock.answered(t0, false);
        }
        assert_eq!(lock.said(), Some("That is not the console passphrase."));
        assert_eq!(lock.submit(t0), None);
        assert_eq!(lock.said(), Some("Wait 1 s before the next try."));
        assert!(lock.submit(t0 + Duration::from_secs(1)).is_some());
        assert!(lock.locked(), "no wrong answer opens it");
    }

    #[test]
    fn the_check_is_against_the_record_as_it_is_now() {
        let hash = passphrase::hash_with("open sesame now", b"sixteen salt b's", passphrase::Cost { kib: 64, passes: 1, lanes: 1 }).unwrap();
        assert!(check("open sesame now", &set(&hash, 30)));
        assert!(!check("open sesame", &set(&hash, 30)));
        assert!(!check("open sesame now", &Standing::Unreadable("x".into())), "nothing opens an unreadable record");
        assert!(!check("open sesame now", &Standing::Unset));
    }
}
