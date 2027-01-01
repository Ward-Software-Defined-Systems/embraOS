//! The console login as the brain keeps it: the record on STATE
//! (`embra_boot::console_login`), written by the first boot's question,
//! `/login` and `/lock after`, and the lock signal `/lock` writes. The hash
//! and its check are `embra_tools_core::login`'s; what a console is asked
//! and told is `grpc_service::login`'s.
//!
//! The brain is the record's one writer. embra-web reads it at each request
//! and the serial console at each look, so a passphrase set, changed or
//! turned off reaches every console without a word from here; `/lock`
//! writes the lock stamp. No tool reads the record: the read jail refuses
//! STATE (`tools/jail.rs`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use embra_boot::console_login::{self, Idle, Standing};
use embra_tools_core::login as passphrase;

/// Where the record and the lock stamp are, and what a new hash costs: the
/// machine's, or a test's (a small cost).
#[derive(Clone, Debug)]
pub(crate) struct Login {
    dir: PathBuf,
    lock_path: PathBuf,
    cost: passphrase::Cost,
    /// The wrong answers counted: the machine's one count, a test's own.
    tries: &'static Tries,
}

type Tries = Mutex<Option<(passphrase::Tries, std::time::Instant)>>;

/// What a passphrase typed to change or turn off the login was found to be.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Checked {
    Right,
    Wrong,
    /// No passphrase is set, or the record cannot be read.
    NoneSet,
}

/// Wrong answers in a row to the brain's own question for the current
/// passphrase, whichever console typed them, and when the last came: the
/// same wait as embra-web's after three (`passphrase::wait_after`).
static TRIES: Tries = Mutex::new(None);

impl Login {
    /// The machine's: the record on STATE, the stamp on `/run`.
    pub(crate) fn machine() -> Login {
        Login::at(console_login::DIR, console_login::LOCK_PATH)
    }

    pub(crate) fn at(dir: impl Into<PathBuf>, lock_path: impl Into<PathBuf>) -> Login {
        Login { dir: dir.into(), lock_path: lock_path.into(), cost: passphrase::Cost::STANDARD, tries: &TRIES }
    }

    /// Where STATE is not, nothing is asked: the host's own paths in a test
    /// of the production entry, a development stack.
    pub(crate) fn state_present(&self) -> bool {
        self.dir.parent().is_some_and(Path::is_dir)
    }

    pub(crate) fn standing(&self) -> Standing {
        console_login::read(&self.dir)
    }

    fn now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }

    /// A new passphrase, held to the rules (`passphrase::refusal`) and
    /// hashed on the blocking pool, with the idle time that `over` gives for
    /// what stands as it is written: none where that is no longer what the
    /// passphrase was asked for over. The hash takes its time, and another
    /// console can settle the login in it. `Ok(false)`: not written.
    pub(crate) async fn set_over(&self, typed: &str, over: impl FnOnce(&Standing) -> Option<Idle>) -> Result<bool, String> {
        if let Some(why) = passphrase::refusal(typed) {
            return Err(why);
        }
        // A salt of sixteen bytes of /dev/urandom; a failed read is an
        // error, never a weaker salt.
        let mut salt = [0u8; 16];
        {
            use std::io::Read;
            std::fs::File::open("/dev/urandom")
                .and_then(|mut f| f.read_exact(&mut salt))
                .map_err(|e| format!("no salt could be read: {e}"))?;
        }
        let (typed, cost) = (typed.to_string(), self.cost);
        let hash = tokio::task::spawn_blocking(move || passphrase::hash_with(&typed, &salt, cost))
            .await
            .map_err(|e| format!("the hash did not finish: {e}"))??;
        let Some(idle) = over(&self.standing()) else { return Ok(false) };
        console_login::write(&self.dir, &Standing::Set { hash, idle, at: Login::now() })
            .map_err(|e| format!("the record could not be written: {e}"))?;
        Ok(true)
    }

    /// The same whatever stands.
    #[cfg(test)]
    pub(crate) async fn set(&self, typed: &str, idle: Idle) -> Result<(), String> {
        self.set_over(typed, |_| Some(idle)).await.map(drop)
    }

    /// No login on this machine.
    pub(crate) fn turn_off(&self) -> Result<(), String> {
        console_login::write(&self.dir, &Standing::Off { at: Login::now() }).map_err(|e| format!("the record could not be written: {e}"))
    }

    /// Another idle time for the passphrase that is set, which is the one
    /// it was: the day it was set stays.
    pub(crate) fn set_idle(&self, idle: Idle) -> Result<(), String> {
        match self.standing() {
            Standing::Set { hash, at, .. } => console_login::write(&self.dir, &Standing::Set { hash, idle, at })
                .map_err(|e| format!("the record could not be written: {e}")),
            _ => Err("no console passphrase is set".to_string()),
        }
    }

    /// Every console locks.
    pub(crate) fn lock(&self) -> Result<(), String> {
        console_login::lock_now(&self.lock_path).map(|_| ()).map_err(|e| format!("the lock could not be written: {e}"))
    }

    /// The current passphrase, typed to change or turn off the login: after
    /// three wrong answers in a row each further one waits, as at the web
    /// console's login, and the check runs on the blocking pool.
    pub(crate) async fn check(&self, typed: &str) -> Checked {
        let Standing::Set { hash, .. } = self.standing() else { return Checked::NoneSet };
        let wait = self
            .tries
            .lock()
            .ok()
            .and_then(|t| *t)
            .map(|(tries, last)| (last + tries.wait()).saturating_duration_since(std::time::Instant::now()))
            .unwrap_or(Duration::ZERO);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let typed = typed.to_string();
        let right = tokio::task::spawn_blocking(move || passphrase::verify(&typed, &hash)).await.unwrap_or(false);
        if let Ok(mut t) = self.tries.lock() {
            let mut tries = t.map(|(tries, _)| tries).unwrap_or_default();
            if right {
                tries.succeeded();
            } else {
                tries.failed();
            }
            *t = Some((tries, std::time::Instant::now()));
        }
        if right { Checked::Right } else { Checked::Wrong }
    }
}

/// When a record was written, for a sentence.
fn when(at: u64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "a time that cannot be shown".to_string())
}

/// The idle time in words.
pub(crate) fn idle_words(idle: Idle) -> String {
    match idle {
        Idle::After(1) => "after 1 minute without input".to_string(),
        Idle::After(minutes) => format!("after {minutes} minutes without input"),
        Idle::Never => "only when asked (/lock, the page's Lock control, a restart)".to_string(),
    }
}

/// How the login stands, in one sentence: `/login`, `/status`,
/// `system_status` and `security_check` say it.
pub(crate) fn summary(standing: &Standing) -> String {
    match standing {
        Standing::Unset => "no console passphrase is set: the consoles ask for the URL's token alone".to_string(),
        Standing::Off { at } => format!("the console login is off (since {}): the consoles ask for the URL's token alone", when(*at)),
        Standing::Set { idle, at, .. } => {
            format!("a console passphrase is set (since {}); the consoles lock {}", when(*at), idle_words(*idle))
        }
        Standing::Unreadable(why) => format!(
            "the console login's record cannot be read ({why}): every console stays locked until a boot with \"Forget the console passphrase at this boot\" from the boot menu's Diagnostics"
        ),
    }
}

/// The short form for a status's JSON: `none`, `off`, `set` or `unreadable`.
pub(crate) fn state_word(standing: &Standing) -> &'static str {
    match standing {
        Standing::Unset => "none",
        Standing::Off { .. } => "off",
        Standing::Set { .. } => "set",
        Standing::Unreadable(_) => "unreadable",
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::Login;

    /// A login in a directory of the test's own, STATE present.
    pub(crate) fn scratch(name: &str) -> (Login, std::path::PathBuf) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("embra-brain-login-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::create_dir_all(root.join("run")).unwrap();
        let mut login = Login::at(root.join("state/console-login"), root.join("run/console-lock"));
        login.cost = embra_tools_core::login::Cost { kib: 64, passes: 1, lanes: 1 };
        login.tries = Box::leak(Box::new(std::sync::Mutex::new(None)));
        (login, root)
    }
}
