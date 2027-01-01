//! A file written whole, in a file that is new.
//!
//! The records of a boot (the boot's status, the clock's, the network's,
//! the swarm's, a native model's) and the files the network's settings
//! become are read by other programs while they are rewritten. Each is
//! written into a file beside it and renamed over, so a reader finds the
//! old file or the new one and never a part of either.
//!
//! The file beside it is made new: one left over is removed, and the file
//! is opened with `O_EXCL`, which opens nothing that is there and follows
//! no link. Written with a plain create, a name another program had left
//! at that place was written through: a link there, and root's bytes went
//! into the file it named.

use std::io;
use std::path::{Path, PathBuf};

/// The file a write of `path` is made in: its whole name, hidden, with the
/// writer's process id. The whole name, since a record named after a model
/// has a dot in its name and two models would share a name cut at one; the
/// process id, since two programs write the boot's status.
pub fn beside(path: &Path) -> PathBuf {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.tmp", std::process::id()))
}

/// `bytes` as the whole of `path`: a new file beside it (0644, a record
/// every program of the OS may read), synced, renamed over it. The
/// directory is made when it is missing.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = beside(path);
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o644);
    }
    let mut file = options.open(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    match written.and_then(|()| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// [`write`], and the new file's name on the disk behind it: a power cut
/// right after it finds the new file and not the old one. For what an
/// operator was told is stored, and what the next boot goes by.
pub fn write_through(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write(path, bytes)?;
    sync_name(path)
}

/// What became of `path` as a name (made, replaced, removed), on the disk.
pub fn sync_name(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) => std::fs::File::open(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })?.sync_all(),
        None => Ok(()),
    }
}

/// The file at `path` kept under a second name beside it (`<name>.unread`),
/// in the place of one kept earlier: for a writer that could not read it, or
/// not all of it, and is about to write a new one. It is a second name for
/// the same file, so nothing of it is read, and `path` is there all the time.
pub fn set_aside(path: &Path) -> io::Result<PathBuf> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".unread");
    let aside = path.with_file_name(name);
    match std::fs::remove_file(&aside) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => std::fs::hard_link(path, &aside)?,
    }
    Ok(aside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-boot-whole-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The file is the bytes and nothing else, its directory is made, the
    /// file beside it is gone, and the one before is replaced.
    #[test]
    fn a_file_is_written_whole_and_the_file_beside_it_is_gone() {
        let dir = dir("whole");
        let path = dir.join("records/qwen3.8-27b");
        write(&path, b"first\n").unwrap();
        write(&path, b"second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
        let names: Vec<String> = std::fs::read_dir(dir.join("records")).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["qwen3.8-27b"], "nothing is left beside it");
        assert_eq!(beside(&path).file_name().unwrap().to_string_lossy(), format!(".qwen3.8-27b.{}.tmp", std::process::id()), "the whole name, and the writer's id");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A link left at the place of the file beside it is not written
    /// through: the file the link names keeps its bytes, and the record is
    /// written. So is a file left there, whoever made it. A link at the
    /// record's own place is replaced, not followed.
    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_a_name_that_was_left_there() {
        let dir = dir("planted");
        let (victim, path) = (dir.join("victim"), dir.join("hostname"));
        std::fs::write(&victim, "the seal\n").unwrap();
        std::os::unix::fs::symlink(&victim, beside(&path)).unwrap();
        write(&path, b"orrery\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "the seal\n", "the file the link named is untouched");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "orrery\n");
        assert!(!std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink(), "the record is a file of its own");

        std::fs::write(beside(&path), "left over").unwrap();
        write(&path, b"almanac\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "almanac\n");

        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        write(&path, b"sextant\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "the seal\n", "a link at the record's place is replaced");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sextant\n");
        assert!(!std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file that is about to be replaced is kept under a second name: its
    /// bytes stand under it once the new file is there, and one kept earlier
    /// makes room. A file that cannot be read is kept as well (here a link
    /// that leads to itself).
    #[cfg(unix)]
    #[test]
    fn a_file_that_is_replaced_is_kept_beside_the_new_one() {
        let dir = dir("aside");
        let (path, kept) = (dir.join("settings"), dir.join("settings.unread"));
        assert!(set_aside(&path).is_err(), "there is nothing to keep");
        for was in ["first", "second"] {
            std::fs::write(&path, was).unwrap();
            assert_eq!(set_aside(&path).unwrap(), kept);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), was, "it is in its place until the new one is");
            write(&path, b"new").unwrap();
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), was);
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("settings", &path).unwrap();
        set_aside(&path).unwrap();
        write(&path, b"new").unwrap();
        assert!(std::fs::symlink_metadata(&kept).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
