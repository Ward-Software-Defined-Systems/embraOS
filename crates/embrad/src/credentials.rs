//! The services' tokens for the trust service, and the machine's CA
//! certificate where every service reads it (`embra_common::tls`).
//!
//! At every boot, before the first service, embrad makes one token a
//! service (`tls::token_holders`) and writes each to
//! `/run/embra/trust/<service>.token`, readable by the user that service
//! runs as and by nobody else (0400, owned by it: root for every service but
//! the swarm service, whose own user holds its token). The trust service
//! mints a certificate for the holder of its service's token alone. Once the
//! trust service answers, embrad copies its CA certificate beside the tokens
//! (`tls::CA_PATH`), before any of its clients starts.

use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use embra_common::tls;

/// The user and group a service runs as where embrad is root: the swarm
/// service's own, root for every other.
pub(crate) fn owner_of(service: &str) -> u32 {
    if service == embra_boot::swarm::SERVICE_NAME { embra_boot::swarm::SERVICE_ID } else { 0 }
}

/// The tokens' directory: root's, and every user may enter it, so that each
/// service's user reaches its own file and reads no other. A link or
/// anything else in its place is refused, and nothing is written.
fn make_dir(dir: &Path, as_root: bool) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o755).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("it is no directory: a link in its place is refused"));
    }
    if as_root {
        std::os::unix::fs::chown(dir, Some(0), Some(0))?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
}

/// One file written whole: `<path>.new` made with `mode` and given to
/// `owner` (where embrad is root) before a byte of it can be read, then
/// renamed over `path`, so that a reader finds the old file or the new one,
/// never a part of either.
fn write_whole(path: &Path, bytes: &[u8], mode: u32, owner: Option<u32>) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| io::Error::other("a file's path has no name"))?;
    let new = path.with_file_name(format!("{}.new", name.to_string_lossy()));
    let _ = std::fs::remove_file(&new);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&new)?;
    if let Some(id) = owner {
        std::os::unix::fs::fchown(&file, Some(id), Some(id))?;
    }
    file.write_all(bytes)?;
    drop(file);
    std::fs::rename(&new, path)
}

/// Every service's token for this boot, made new and written where that
/// service's user alone reads it. `as_root` gives each file to its user
/// ([`owner_of`]); an embrad that is not root (a test's) keeps them.
pub(crate) fn make_tokens(dir: &Path, as_root: bool) -> io::Result<()> {
    make_dir(dir, as_root)?;
    for service in tls::token_holders() {
        let token = embra_boot::web_token::mint()?;
        write_whole(&tls::token_path(dir, service), format!("{token}\n").as_bytes(), 0o400, as_root.then(|| owner_of(service)))?;
    }
    Ok(())
}

/// The trust service's CA certificate (`from`, on STATE) copied beside the
/// tokens, readable by every service's user: what each client of a service
/// verifies that service's name under. What is not a certificate is not
/// copied.
pub(crate) fn copy_authority(from: &Path, dir: &Path, as_root: bool) -> io::Result<()> {
    let pem = std::fs::read(from)?;
    tls::Authority::from_pem(&pem).map_err(|e| io::Error::other(e.to_string()))?;
    write_whole(&dir.join(tls::CA_FILE), &pem, 0o644, as_root.then_some(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embrad-credentials-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Every service but the trust service gets a token of its own, new at
    /// every boot, in a file its user alone reads: 0400 in a directory every
    /// user may enter and only root writes. The swarm service's file is its
    /// own user's where embrad is root, every other root's.
    #[test]
    fn every_service_gets_a_token_of_its_own_that_its_user_alone_reads() {
        let root = scratch("tokens");
        let dir = root.join("trust");
        make_tokens(&dir, false).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o755);
        let mut seen = Vec::new();
        for service in tls::token_holders() {
            let path = tls::token_path(&dir, service);
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o400, "{service}");
            let token = tls::read_token(&path).unwrap_or_else(|| panic!("{service}'s token reads back"));
            assert!(!seen.contains(&token), "{service}'s token is its own");
            seen.push(token);
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["embra-apid.token", "embra-brain.token", "embra-console.token", "embra-swarmd.token", "embra-web.token", "wardsondb.token"], "nothing else, the trust service's least");
        // The next boot's are new.
        let first = tls::read_token(&tls::token_path(&dir, "embra-web")).unwrap();
        make_tokens(&dir, false).unwrap();
        assert_ne!(tls::read_token(&tls::token_path(&dir, "embra-web")).unwrap(), first);
        assert_eq!((owner_of("embra-swarmd"), owner_of("embra-web"), owner_of("wardsondb")), (embra_boot::swarm::SERVICE_ID, 0, 0));
        assert_eq!(embra_boot::swarm::SERVICE_NAME, "embra-swarmd", "the table's name for the swarm service");
        // The code before its tests, which name the same words.
        let code = include_str!("credentials.rs").split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("write_whole(&tls::token_path(dir, service), format!(\"{token}\\n\").as_bytes(), 0o400, as_root.then(|| owner_of(service)))?;"), "root's embrad gives each file to its user");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The directory is embrad's to make: a link in its place, or a file,
    /// is refused, and nothing is written through it.
    #[test]
    fn the_tokens_directory_is_made_by_embrad_and_a_link_in_its_place_is_refused() {
        let root = scratch("link");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let dir = root.join("trust");
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        let refused = make_tokens(&dir, false).expect_err("a link in its place");
        assert!(refused.to_string().contains("a link in its place is refused"), "{refused}");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing written through the link");
        std::fs::remove_file(&dir).unwrap();
        std::fs::write(&dir, "").unwrap();
        assert!(make_tokens(&dir, false).is_err(), "a file in its place");
        std::fs::remove_file(&dir).unwrap();
        // A directory that is there already is narrowed to 0755.
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        make_tokens(&dir, false).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o755);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The CA's certificate is copied beside the tokens for every user to
    /// read, whole; what is not a certificate is not copied.
    #[test]
    fn the_cas_certificate_is_copied_beside_the_tokens_for_every_service_to_read() {
        let root = scratch("ca");
        let dir = root.join("trust");
        make_tokens(&dir, false).unwrap();
        let ca = embra_common::tls::test_support::TestCa::new();
        std::fs::write(root.join("ca.crt"), &ca.pem).unwrap();
        copy_authority(&root.join("ca.crt"), &dir, false).unwrap();
        let copy = dir.join(tls::CA_FILE);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), ca.pem);
        assert_eq!(std::fs::metadata(&copy).unwrap().mode() & 0o7777, 0o644);
        assert!(tls::Authority::from_file(&copy).is_ok());
        std::fs::write(root.join("ca.crt"), "not a certificate").unwrap();
        assert!(copy_authority(&root.join("ca.crt"), &dir, false).is_err());
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), ca.pem, "the copy before stays");
        assert!(copy_authority(&root.join("none.crt"), &dir, false).is_err(), "no certificate at all");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
