//! A file of STATE that holds a secret or what guards one, written whole
//! and private: the web console's access token and the console login's
//! record. The directory is root's alone from its creation and the file is
//! 0600 from its first byte, so no process of another user reads either at
//! any moment, the children `tools::confined` starts as `nobody` among them.

use std::io;
use std::path::Path;

/// The directory, private to root from its creation.
pub(crate) fn make_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// A file in the directory, written whole and private: a temporary file
/// beside it, created 0600, synced and renamed over, and the directory
/// synced, so a power cut leaves the old file or the new one.
pub(crate) fn write(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    use io::Write;
    make_dir(dir)?;
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    // The rename is in the directory: synced too, where the platform lets a
    // directory be opened and synced.
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
