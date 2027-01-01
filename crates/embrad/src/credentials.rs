//! The services' tokens for the trust service, and the machine's CA
//! certificate where every service reads it (`embra_common::tls`).
//!
//! At every boot, before the first service, embrad makes one token a
//! service (`tls::token_holders`) and writes each to
//! `/run/embra/trust/<service>.token`, root's and readable by the user that
//! service runs as and by nobody else (0400; the swarm service's and the
//! QNM service's 0440, each its own group's to read). The trust service
//! mints a certificate for the holder of its service's token alone. Once the
//! trust service answers, embrad copies its CA certificate beside the tokens
//! (`tls::CA_PATH`), before any of its clients starts, and makes what the
//! database is started with: its API key, and its certificate with that
//! certificate's key, which the trust service mints for the database's
//! token. The model server's key is made here too, before each of its
//! starts, and so is what the ledger's database is started with
//! ([`prepare_ledger`]), whose files are root's as well and the swarm service's
//! group's to read.

use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use embra_common::proto::trust::CertRole;
use embra_common::proto::trust::trust_service_client::TrustServiceClient;
use embra_common::tls;

/// The group that reads a service's files where embrad is root: the swarm
/// service's own and the QNM service's own, each of which no other program
/// has, root's for every other.
pub(crate) fn group_of(service: &str) -> u32 {
    if service == embra_boot::swarm::SERVICE_NAME {
        embra_boot::swarm::SERVICE_ID
    } else if service == embra_boot::qnm::SERVICE_NAME {
        embra_boot::qnm::SERVICE_ID
    } else {
        0
    }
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

/// One file for a service's program to read, whose group is `group`: root's
/// (where embrad is), so that no user but root writes it, and readable by
/// that group where it is not root's own.
fn write_for(path: &Path, bytes: &[u8], group: u32, as_root: bool) -> io::Result<()> {
    write_whole(path, bytes, if group == 0 { 0o400 } else { 0o440 }, as_root.then_some(group))
}

/// One file written whole: `<path>.new` made with `mode` and given to
/// `group` (where embrad is root, whose file it stays) before a byte of it
/// can be read, then renamed over `path`, so that a reader finds the old
/// file or the new one, never a part of either.
fn write_whole(path: &Path, bytes: &[u8], mode: u32, group: Option<u32>) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| io::Error::other("a file's path has no name"))?;
    let new = path.with_file_name(format!("{}.new", name.to_string_lossy()));
    let _ = std::fs::remove_file(&new);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&new)?;
    if let Some(id) = group {
        std::os::unix::fs::fchown(&file, Some(0), Some(id))?;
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

/// Where the ledger's database's files are made: a directory that is
/// root's, and in it its API key, the certificate its ports show with that
/// certificate's key, and the certificate its pullers show with its key.
#[derive(Clone, Debug)]
pub(crate) struct LedgerFiles {
    pub dir: PathBuf,
    pub api_key: PathBuf,
    pub cert: PathBuf,
    pub cert_key: PathBuf,
    pub client_cert: PathBuf,
    pub client_cert_key: PathBuf,
}

impl LedgerFiles {
    /// The contract's (`tls::LEDGER_*`), in the ledger's own directory
    /// (`embra_boot::swarm::LEDGER_FILES_DIR`).
    pub(crate) fn os() -> LedgerFiles {
        LedgerFiles::named(Path::new(embra_boot::swarm::LEDGER_FILES_DIR))
    }

    /// The same names in `dir`.
    pub(crate) fn named(dir: &Path) -> LedgerFiles {
        let name = |path: &str| dir.join(Path::new(path).file_name().expect("a file's name"));
        LedgerFiles {
            dir: dir.to_path_buf(),
            api_key: name(tls::LEDGER_API_KEY),
            cert: name(tls::LEDGER_CERT),
            cert_key: name(tls::LEDGER_CERT_KEY),
            client_cert: name(tls::LEDGER_CLIENT_CERT),
            client_cert_key: name(tls::LEDGER_CLIENT_CERT_KEY),
        }
    }
}

/// What the ledger's database is started with, made before each of its
/// starts: a new API key, and the two certificates the trust service at
/// `trust` mints for its name under `localhost` with its token, a server's
/// for its ports and a client's for its pullers, each with its key. The
/// directory is root's and every user may enter it; each file is root's
/// (`as_root`), for the swarm service's group to read and nobody else. The
/// database reads each by its path: no secret is an argument.
pub(crate) async fn prepare_ledger(trust_dir: &Path, trust: std::net::SocketAddr, files: &LedgerFiles, as_root: bool) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let group = group_of(embra_boot::swarm::SERVICE_NAME);
    make_dir(&files.dir, as_root).with_context(|| format!("its files' directory could not be made at {}", files.dir.display()))?;
    let key = embra_boot::web_token::mint().context("its key could not be made")?;
    write_for(&files.api_key, key.as_bytes(), group, as_root).with_context(|| format!("its key could not be written at {}", files.api_key.display()))?;
    let token = tls::read_token(&tls::token_path(trust_dir, tls::LEDGER_SERVICE)).context("its token for embra-trustd could not be read")?;
    let channel = tls::trust_channel(&trust_dir.join(tls::CA_FILE), trust, Some(std::time::Duration::from_secs(10)))?;
    let mut client = TrustServiceClient::new(channel);
    for (role, cert, cert_key) in [(CertRole::Server, &files.cert, &files.cert_key), (CertRole::Client, &files.client_cert, &files.client_cert_key)] {
        let minted = client
            .generate_certificate(tls::with_token(tls::loopback_request(tls::LEDGER_SERVICE, role), &token))
            .await
            .context("embra-trustd minted no certificate for it")?
            .into_inner();
        write_for(cert, &minted.cert_pem, group, as_root)?;
        write_for(cert_key, &minted.key_pem, group, as_root)?;
    }
    Ok(())
}

/// Every service's token for this boot, made new and written where that
/// service's user alone reads it. `as_root` gives each file to its group
/// ([`group_of`]); an embrad that is not root (a test's) keeps them.
pub(crate) fn make_tokens(dir: &Path, as_root: bool) -> io::Result<()> {
    make_dir(dir, as_root)?;
    for service in tls::token_holders() {
        let token = embra_boot::web_token::mint()?;
        write_for(&tls::token_path(dir, service), format!("{token}\n").as_bytes(), group_of(service), as_root)?;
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
    /// every boot, in a file its user alone reads, in a directory every user
    /// may enter and only root writes. Every file is root's: root reads them
    /// whole, so no other user may write one. The swarm service's and the
    /// QNM service's are each readable by its own group, which no other
    /// program has: those two run as users of their own.
    #[test]
    fn every_service_gets_a_token_of_its_own_that_its_user_alone_reads() {
        let root = scratch("tokens");
        let dir = root.join("trust");
        make_tokens(&dir, false).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o755);
        let mut seen = Vec::new();
        for service in tls::token_holders() {
            let path = tls::token_path(&dir, service);
            let mode = if service == "embra-swarmd" || service == "embra-qnmd" { 0o440 } else { 0o400 };
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, mode, "{service}");
            let token = tls::read_token(&path).unwrap_or_else(|| panic!("{service}'s token reads back"));
            assert!(!seen.contains(&token), "{service}'s token is its own");
            seen.push(token);
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["embra-apid.token", "embra-brain.token", "embra-console.token", "embra-qnmd.token", "embra-swarmd.token", "embra-web.token", "wardsondb-ledger.token", "wardsondb.token"], "nothing else, the trust service's least");
        // The next boot's are new.
        let first = tls::read_token(&tls::token_path(&dir, "embra-web")).unwrap();
        make_tokens(&dir, false).unwrap();
        assert_ne!(tls::read_token(&tls::token_path(&dir, "embra-web")).unwrap(), first);
        assert_eq!((group_of("embra-swarmd"), group_of("embra-web"), group_of("wardsondb")), (embra_boot::swarm::SERVICE_ID, 0, 0));
        assert_eq!(group_of("embra-qnmd"), embra_boot::qnm::SERVICE_ID);
        assert_eq!(embra_boot::qnm::SERVICE_NAME, "embra-qnmd", "the table's name for the QNM service");
        assert_ne!(embra_boot::qnm::SERVICE_ID, embra_boot::swarm::SERVICE_ID, "neither reads the other's token");
        // The ledger's database's token is embrad's to ask with, as the
        // database's is: its program never sees it.
        assert_eq!(group_of(tls::LEDGER_SERVICE), 0);
        assert_eq!(embra_boot::swarm::SERVICE_NAME, "embra-swarmd", "the table's name for the swarm service");
        // The code before its tests, which name the same words.
        let code = include_str!("credentials.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(code.contains("write_for(&tls::token_path(dir, service), format!(\"{token}\\n\").as_bytes(), group_of(service), as_root)?;"), "a file is for its service's group");
        assert_eq!(code.matches("fchown(").count(), 1, "one place gives a file away");
        assert!(code.contains("std::os::unix::fs::fchown(&file, Some(0), Some(id))?;"), "to a group, and never to a user");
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

    /// The ledger's database's files are made before it starts: its API
    /// key, and a server's and a client's certificate the trust service
    /// mints for its name under `localhost` with its token, each with its
    /// key, in a directory that is root's and that every user may enter,
    /// each file root's, for its group to read. Without its token nothing is
    /// asked. The places are the boot contract's and the TLS contract's.
    #[tokio::test]
    async fn the_ledgers_databases_files_are_made_from_the_trust_service_with_its_token() {
        use embra_common::tls::test_support::{StandInTrust, TestCa, TrustAsked};
        let root = scratch("ledger");
        let trust_dir = root.join("trust");
        std::fs::create_dir(&trust_dir).unwrap();
        let token = "fedcba9876543210fedcba9876543210";
        let trust = StandInTrust::start(TestCa::new(), &trust_dir, &[("wardsondb-ledger", token)]).await;
        std::fs::write(tls::token_path(&trust_dir, "wardsondb-ledger"), format!("{token}\n")).unwrap();
        let files = LedgerFiles::named(&root.join("ledger"));
        prepare_ledger(&trust_dir, trust.address, &files, false).await.expect("made");
        let asked = |role| TrustAsked { service: "wardsondb-ledger".into(), role, dns: vec!["wardsondb-ledger.localhost".into()], ips: vec![], token: Some(token.into()) };
        assert_eq!(trust.asked(), [asked(CertRole::Server), asked(CertRole::Client)]);
        assert_eq!(std::fs::metadata(&files.dir).unwrap().mode() & 0o7777, 0o755);
        for file in [&files.api_key, &files.cert, &files.cert_key, &files.client_cert, &files.client_cert_key] {
            assert_eq!(std::fs::metadata(file).unwrap().mode() & 0o7777, 0o440, "{}", file.display());
        }
        assert!(tls::read_token(&files.api_key).is_some(), "a key the database and its client read");
        for (cert, key) in [(&files.cert, &files.cert_key), (&files.client_cert, &files.client_cert_key)] {
            assert!(tls::Identity::from_pem(&std::fs::read(cert).unwrap(), &std::fs::read(key).unwrap()).is_ok(), "{}: the certificate with its key", cert.display());
        }
        assert_ne!(std::fs::read(&files.cert).unwrap(), std::fs::read(&files.client_cert).unwrap());
        // The next start's are new.
        let first = std::fs::read(&files.api_key).unwrap();
        prepare_ledger(&trust_dir, trust.address, &files, false).await.expect("made again");
        assert_ne!(std::fs::read(&files.api_key).unwrap(), first);
        // A link in the directory's place is refused, and nothing is written through it.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("linked")).unwrap();
        let refused = prepare_ledger(&trust_dir, trust.address, &LedgerFiles::named(&root.join("linked")), false).await.expect_err("a link in its place");
        assert!(format!("{refused:#}").contains("a link in its place is refused"), "{refused:#}");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        // Without its token: nothing asked.
        std::fs::remove_file(tls::token_path(&trust_dir, "wardsondb-ledger")).unwrap();
        let asked_before = trust.asked().len();
        let refused = prepare_ledger(&trust_dir, trust.address, &LedgerFiles::named(&root.join("other")), false).await.expect_err("no token");
        assert!(format!("{refused:#}").contains("its token for embra-trustd could not be read"), "{refused:#}");
        assert_eq!(trust.asked().len(), asked_before);
        assert!(!root.join("other").join("server.crt").exists());
        // The OS's places.
        let os = LedgerFiles::os();
        assert_eq!(os.dir, Path::new(embra_boot::swarm::LEDGER_FILES_DIR));
        assert_eq!(
            [&os.api_key, &os.cert, &os.cert_key, &os.client_cert, &os.client_cert_key].map(|path| path.to_str().unwrap()),
            [tls::LEDGER_API_KEY, tls::LEDGER_CERT, tls::LEDGER_CERT_KEY, tls::LEDGER_CLIENT_CERT, tls::LEDGER_CLIENT_CERT_KEY]
        );
        assert_eq!((tls::LEDGER_SERVICE, tls::LEDGER_ADDRESS), (embra_boot::swarm::LEDGER_SERVICE_NAME, embra_boot::swarm::LEDGER));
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
