//! The console passphrase (the `login` feature): the rules a new one is held
//! to, its hash, its check, and the wait after wrong ones. One module for the
//! three programs that guard a console (embra-web, embra-console and
//! embra-brain), so that all three trim, hash and check alike. The record
//! that keeps the hash is `embra_boot::console_login`.
//!
//! The hash is Argon2id at OWASP's second configuration ([`Cost::STANDARD`]:
//! 19 MiB, two passes, one lane), with a salt of sixteen bytes of
//! `/dev/urandom`, written as a PHC string, which names its own cost: a check
//! reads the cost from the hash, so a hash made at another cost is checked
//! as it was made.

use std::time::Duration;

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};

/// The fewest characters a new passphrase has (a proposal of the plan of
/// 2026-12-05, William's to change).
pub const MIN_CHARS: usize = 8;
/// The most bytes a passphrase is taken with: more is refused unread, so
/// that a check never costs more than its hash.
pub const MAX_BYTES: usize = 1024;
/// Wrong answers in a row that are checked at once.
pub const FREE_TRIES: u32 = 3;
/// The wait before the answer after the free ones, doubled at each wrong
/// answer after it ...
pub const FIRST_WAIT: Duration = Duration::from_secs(1);
/// ... up to this. There is no lockout: a lockout would let anyone with the
/// console's URL lock its operator out.
pub const MAX_WAIT: Duration = Duration::from_secs(30);

/// What a hash costs: Argon2's memory in KiB, its passes and its lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    pub kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

impl Cost {
    /// OWASP's second configuration for Argon2id: a check takes a fraction
    /// of a second and 19 MiB on the smallest machine the OS runs on.
    pub const STANDARD: Cost = Cost { kib: 19_456, passes: 2, lanes: 1 };
}

/// The passphrase as it is hashed and checked: the text without the white
/// space around it. The consoles send a secret line as it was typed, and a
/// space at either end is no part of what the operator meant.
pub fn trimmed(input: &str) -> &str {
    input.trim()
}

/// Why a new passphrase is refused, or none. A passphrase that begins with
/// `/` would be read as a command by every console; a control character
/// cannot be typed back on every console.
pub fn refusal(input: &str) -> Option<String> {
    let passphrase = trimmed(input);
    if passphrase.starts_with('/') {
        return Some("a passphrase cannot begin with /, which a console reads as a command".to_string());
    }
    if passphrase.chars().any(char::is_control) {
        return Some("a passphrase cannot hold a control character".to_string());
    }
    if passphrase.len() > MAX_BYTES {
        return Some(format!("a passphrase is at most {MAX_BYTES} bytes"));
    }
    if passphrase.chars().count() < MIN_CHARS {
        return Some(format!("a passphrase has at least {MIN_CHARS} characters"));
    }
    None
}

/// The hash of a new passphrase at the standard cost, with a salt of
/// sixteen bytes of `/dev/urandom` (a failed read is an error, never a
/// weaker salt). The caller has held the passphrase to [`refusal`].
pub fn hash(passphrase: &str) -> Result<String, String> {
    use std::io::Read;
    let mut salt = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut salt))
        .map_err(|e| format!("no salt could be read: {e}"))?;
    hash_with(passphrase, &salt, Cost::STANDARD)
}

/// The hash at a cost and with a salt of the caller's: the tests', at a
/// small cost.
pub fn hash_with(passphrase: &str, salt: &[u8], cost: Cost) -> Result<String, String> {
    let params = Params::new(cost.kib, cost.passes, cost.lanes, None).map_err(|e| format!("not a cost Argon2 takes: {e}"))?;
    let salt = SaltString::encode_b64(salt).map_err(|e| format!("not a salt: {e}"))?;
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(trimmed(passphrase).as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| format!("the passphrase could not be hashed: {e}"))
}

/// Whether a passphrase is the one the hash was made of, at the hash's own
/// cost. A hash that does not parse, and a passphrase longer than any that
/// is set, open nothing.
pub fn verify(passphrase: &str, hash: &str) -> bool {
    let passphrase = trimmed(passphrase);
    if passphrase.len() > MAX_BYTES {
        return false;
    }
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    if parsed.algorithm.as_str() != "argon2id" {
        return false;
    }
    Argon2::default().verify_password(passphrase.as_bytes(), &parsed).is_ok()
}

/// Wrong answers in a row, and the wait they earn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tries {
    pub wrong_in_a_row: u32,
}

impl Tries {
    pub fn failed(&mut self) {
        self.wrong_in_a_row = self.wrong_in_a_row.saturating_add(1);
    }

    /// A right answer clears the count.
    pub fn succeeded(&mut self) {
        self.wrong_in_a_row = 0;
    }

    /// How long the next answer waits before it is checked.
    pub fn wait(&self) -> Duration {
        wait_after(self.wrong_in_a_row)
    }
}

/// The wait before an answer is checked, after so many wrong ones in a row:
/// none for the first [`FREE_TRIES`], then [`FIRST_WAIT`] doubling at each
/// wrong one, at most [`MAX_WAIT`].
pub fn wait_after(wrong_in_a_row: u32) -> Duration {
    if wrong_in_a_row < FREE_TRIES {
        return Duration::ZERO;
    }
    let doublings = (wrong_in_a_row - FREE_TRIES).min(16);
    FIRST_WAIT.saturating_mul(1u32 << doublings).min(MAX_WAIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Cost = Cost { kib: 64, passes: 1, lanes: 1 };
    const SALT: [u8; 16] = *b"sixteen salt b's";

    #[test]
    fn a_passphrase_verifies_against_its_own_hash_and_no_other() {
        let hash = hash_with("correct horse battery", &SALT, SMALL).unwrap();
        assert!(hash.starts_with("$argon2id$v=19$m=64,t=1,p=1$"), "{hash}");
        assert!(verify("correct horse battery", &hash));
        for wrong in ["correct horse batter", "Correct horse battery", "", "correct horse battery!"] {
            assert!(!verify(wrong, &hash), "{wrong:?}");
        }
        let other = hash_with("another passphrase", &SALT, SMALL).unwrap();
        assert!(!verify("correct horse battery", &other));
        for broken in ["", "plain text", "$argon2id$v=19$m=64,t=1,p=1$", "$2b$12$abcdefghijklmnopqrstuv"] {
            assert!(!verify("correct horse battery", broken), "{broken:?}");
        }
        assert!(!verify(&"x".repeat(MAX_BYTES + 1), &hash), "a passphrase longer than any set is not hashed");
        // The standard cost is the one a hash names, and a check reads it.
        let standard = hash_with("correct horse battery", &SALT, Cost::STANDARD).unwrap();
        assert!(standard.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{standard}");
        assert!(verify("correct horse battery", &standard));
        // A salt of its own each time.
        let (a, b) = (super::hash("correct horse battery").unwrap(), super::hash("correct horse battery").unwrap());
        assert_ne!(a, b);
        assert!(verify("correct horse battery", &a) && verify("correct horse battery", &b));
    }

    #[test]
    fn a_passphrase_is_trimmed_before_it_is_hashed_and_before_it_is_checked() {
        let hash = hash_with("  open sesame now \n", &SALT, SMALL).unwrap();
        assert_eq!(hash, hash_with("open sesame now", &SALT, SMALL).unwrap(), "the same text is hashed");
        assert!(verify("open sesame now", &hash));
        assert!(verify("\topen sesame now  ", &hash));
        assert!(!verify("open  sesame now", &hash), "white space inside is the passphrase's own");
    }

    #[test]
    fn a_passphrase_that_is_short_or_begins_with_a_slash_is_refused_with_the_reason() {
        assert_eq!(refusal("eight ch"), None);
        assert_eq!(refusal("  a long enough one  "), None);
        assert!(refusal("seven c").unwrap().contains("at least 8 characters"));
        assert!(refusal("   seven c   ").unwrap().contains("at least 8"), "counted after the trim");
        assert!(refusal("/login secret").unwrap().contains("begin with /"));
        assert!(refusal("tab\tinside here").unwrap().contains("control character"));
        assert!(refusal(&"y".repeat(MAX_BYTES + 1)).unwrap().contains("at most 1024 bytes"));
        assert_eq!(refusal("пароль-восемь"), None, "letters of any script count as characters");
    }

    #[test]
    fn the_wait_after_a_failure_doubles_to_its_cap_and_a_success_clears_it() {
        let waits: Vec<u64> = (0..12).map(|n| wait_after(n).as_secs()).collect();
        assert_eq!(waits, [0, 0, 0, 1, 2, 4, 8, 16, 30, 30, 30, 30]);
        assert_eq!(wait_after(u32::MAX), MAX_WAIT, "no overflow and no lockout");
        let mut tries = Tries::default();
        for _ in 0..5 {
            tries.failed();
        }
        assert_eq!(tries.wait(), Duration::from_secs(4));
        tries.succeeded();
        assert_eq!(tries.wait(), Duration::ZERO);
    }
}
