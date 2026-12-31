//! The seal's place on STATE.
//!
//! A seal is two things on two partitions: the soul in the database on DATA,
//! and its hash on STATE. The brain makes it (`embra-brain`,
//! `learning/soul.rs`) and embra-trustd checks it at every boot. A boot halts
//! on a hash without its soul, and on a soul without a hash.
//!
//! The two cannot be written at once, so the hash is written first, as a line
//! of the mark beside its file ([`marked`]), and gets the file once the soul
//! is on the disk. The mark goes behind that and never before it: a soul that
//! was handed to the database can come to stand at any time later, and its
//! hash is there when it does. A seal that is cut short anywhere, by the
//! power, a database that died or a restart, then reads as what it is:
//!
//! - a mark alone: no soul was sealed, and Learning Mode goes on;
//! - a soul whose hash is a line of the mark: a seal that is whole but for
//!   the file. trustd takes it, and the brain writes the file at its next
//!   look;
//! - a soul and its hash: sealed, whatever mark stands beside them.

use std::path::{Path, PathBuf};

/// Where the seal's hash lives on STATE.
pub const SOUL_HASH_PATH: &str = "/embra/state/soul.sha256";

/// The mark of the seals that are being made, beside the file their hash
/// gets.
pub fn mark_of(hash_path: &Path) -> PathBuf {
    hash_path.with_extension("sealing")
}

/// The hashes on the mark, a line each: of the souls that were handed to the
/// database since the last whole seal. None without a mark.
pub fn marked(hash_path: &Path) -> std::io::Result<Vec<String>> {
    match std::fs::read_to_string(mark_of(hash_path)) {
        Ok(lines) => Ok(lines.split_whitespace().map(str::to_string).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The brain writes the mark and trustd reads it, each by its own path
    /// to the hash: both end at one file.
    #[test]
    fn the_mark_stands_beside_the_hash() {
        assert_eq!(mark_of(Path::new(SOUL_HASH_PATH)), Path::new("/embra/state/soul.sealing"));
        assert_eq!(mark_of(Path::new(SOUL_HASH_PATH)).parent(), Path::new(SOUL_HASH_PATH).parent());
    }

    /// Two consoles can each have handed over a soul before one stands: each
    /// line is one of them. No mark is none, and one that cannot be read is
    /// an error and not none.
    #[test]
    fn every_line_of_the_mark_is_a_soul_that_was_handed_over() {
        let dir = std::env::temp_dir().join(format!("embra-boot-seal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hash = dir.join("soul.sha256");
        assert!(marked(&hash).unwrap().is_empty());
        std::fs::write(mark_of(&hash), "aa\nbb\n").unwrap();
        assert_eq!(marked(&hash).unwrap(), ["aa", "bb"]);
        std::fs::remove_file(mark_of(&hash)).unwrap();
        std::fs::create_dir(mark_of(&hash)).unwrap();
        assert!(marked(&hash).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
