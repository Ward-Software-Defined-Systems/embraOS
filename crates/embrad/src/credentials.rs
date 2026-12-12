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
//! (`tls::CA_PATH`), before any of its clients starts, and makes what the
//! database is started with: its API key, and its certificate with that
//! certificate's key, which the trust service mints for the database's
//! token. The model server's key is made here too, before each of its
//! starts.

use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use embra_common::proto::trust::CertRole;
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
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

/// A new key in a file under a directory that is root's alone (made 0700,
/// a link in its place refused), written whole (a file beside it, 0600,
/// renamed over the one before): the model server's and the database's.
pub(crate) fn make_key(path: &Path) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("the key's path names no directory"))?;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other(format!("{} is no directory", dir.display())));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let key = embra_boot::web_token::mint()?;
    let fresh = path.with_extension("new");
    let _ = std::fs::remove_file(&fresh);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&fresh)?;
    file.write_all(key.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&fresh, path)
}

/// Where the database's files are made: its API key, its certificate and
/// that certificate's key.
#[derive(Clone, Debug)]
pub(crate) struct DatabaseFiles {
    pub api_key: PathBuf,
    pub cert: PathBuf,
    pub cert_key: PathBuf,
}

impl DatabaseFiles {
    /// The contract's (`tls::DATABASE_*`), in the keys' directory.
    pub(crate) fn os() -> DatabaseFiles {
        DatabaseFiles { api_key: PathBuf::from(tls::DATABASE_API_KEY), cert: PathBuf::from(tls::DATABASE_CERT), cert_key: PathBuf::from(tls::DATABASE_CERT_KEY) }
    }

    /// The same names in another directory: a test's.
    #[cfg(test)]
    pub(crate) fn under(dir: &Path) -> DatabaseFiles {
        let name = |path: &str| dir.join(Path::new(path).file_name().expect("a file's name"));
        DatabaseFiles { api_key: name(tls::DATABASE_API_KEY), cert: name(tls::DATABASE_CERT), cert_key: name(tls::DATABASE_CERT_KEY) }
    }
}

/// What the database is started with, made before it starts: a new API key
/// (`--api-key-file`), and its certificate with that certificate's key
/// (`--tls-cert`, `--tls-key`), which the trust service at `trust` mints for
/// its name under `localhost` with the database's token; all three root's
/// alone, under the keys' directory. The database reads each by its path:
/// no secret is an argument. Its certificate holds at any clock, so it is
/// made once a boot and serves every start of the database.
pub(crate) async fn prepare_database(trust_dir: &Path, trust: std::net::SocketAddr, files: &DatabaseFiles) -> anyhow::Result<()> {
    use anyhow::Context as _;
    make_key(&files.api_key).with_context(|| format!("its key could not be written at {}", files.api_key.display()))?;
    let token = tls::read_token(&tls::token_path(trust_dir, tls::DATABASE_SERVICE)).context("its token for embra-trustd could not be read")?;
    let channel = tls::trust_channel(&trust_dir.join(tls::CA_FILE), trust, Some(std::time::Duration::from_secs(30)))?;
    let minted = TrustServiceClient::new(channel)
        .generate_certificate(tls::with_token(tls::loopback_request(tls::DATABASE_SERVICE, CertRole::Server), &token))
        .await
        .context("embra-trustd minted no certificate for it")?
        .into_inner();
    write_whole(&files.cert, &minted.cert_pem, 0o600, None)?;
    write_whole(&files.cert_key, &minted.key_pem, 0o600, None)?;
    Ok(())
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
        let code = include_str!("credentials.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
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

    /// The database's files are made before it starts: its API key, and the
    /// certificate the trust service mints for its name under `localhost`
    /// with the database's token, with that certificate's key, each root's
    /// alone under a directory that is root's alone. Without its token
    /// nothing is asked, and nothing is made.
    #[tokio::test]
    async fn the_databases_files_are_made_from_the_trust_service_with_its_token() {
        use embra_common::tls::test_support::{StandInTrust, TestCa, TrustAsked};
        let root = scratch("database");
        let trust_dir = root.join("trust");
        std::fs::create_dir(&trust_dir).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        let trust = StandInTrust::start(TestCa::new(), &trust_dir, &[("wardsondb", token)]).await;
        std::fs::write(tls::token_path(&trust_dir, "wardsondb"), format!("{token}\n")).unwrap();
        let files = DatabaseFiles::under(&root.join("keys"));
        prepare_database(&trust_dir, trust.address, &files).await.expect("made");
        assert_eq!(trust.asked(), [TrustAsked { service: "wardsondb".into(), role: CertRole::Server, dns: vec!["wardsondb.localhost".into()], ips: vec![], token: Some(token.into()) }]);
        assert_eq!(std::fs::metadata(root.join("keys")).unwrap().mode() & 0o7777, 0o700);
        for file in [&files.api_key, &files.cert, &files.cert_key] {
            assert_eq!(std::fs::metadata(file).unwrap().mode() & 0o7777, 0o600, "{}", file.display());
        }
        assert!(tls::read_token(&files.api_key).is_some(), "a key the database and its clients read");
        let identity = tls::Identity::from_pem(&std::fs::read(&files.cert).unwrap(), &std::fs::read(&files.cert_key).unwrap());
        assert!(identity.is_ok(), "the certificate with its key");
        assert_eq!((files.cert.file_name().unwrap(), files.cert_key.file_name().unwrap(), files.api_key.file_name().unwrap()), ("wardsondb.crt".as_ref(), "wardsondb.key".as_ref(), "wardsondb-api.key".as_ref()));
        // Without its token: nothing asked.
        std::fs::remove_file(tls::token_path(&trust_dir, "wardsondb")).unwrap();
        let refused = prepare_database(&trust_dir, trust.address, &DatabaseFiles::under(&root.join("other"))).await.expect_err("no token");
        assert!(format!("{refused:#}").contains("its token for embra-trustd could not be read"), "{refused:#}");
        assert_eq!(trust.asked().len(), 1);
        assert!(!root.join("other").join("wardsondb.crt").exists());
        let os = DatabaseFiles::os();
        assert_eq!((os.api_key.parent(), os.cert.parent(), os.cert_key.parent()), (Some(Path::new(embra_boot::native_model::KEYS_DIR)), Some(Path::new(embra_boot::native_model::KEYS_DIR)), Some(Path::new(embra_boot::native_model::KEYS_DIR))), "the keys' directory, the model server's");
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
