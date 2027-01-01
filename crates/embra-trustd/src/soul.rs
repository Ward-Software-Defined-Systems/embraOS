//! Soul hash verification.
//!
//! Reads soul.invariant from WardSONDB, computes SHA-256 of the canonical
//! JSON representation, and compares against the stored hash on STATE.

use anyhow::{Result, Context};
use sha2::{Sha256, Digest};
use tracing::debug;

/// What `verify` reports when WardSONDB holds no soul document and no seal
/// hash is stored.
///
/// embrad reads this TEXT to tell a first boot from a failed verification
/// (`embrad/src/supervisor.rs`, `is_first_run`): it compares the report with
/// this sentence exactly (`NO_SOUL_REPORT` there). Reword it there as well,
/// or the first boot halts. Every other report of this module is some other
/// sentence, so no failed verification can read as a first boot.
const NO_SOUL_ERROR: &str = "Soul document not found — no soul exists (first run or data loss)";

/// The report for a soul document that is gone while a seal hash file is
/// present, whatever it holds: tamper or data loss, never a first run. It is
/// not the first-run sentence, so embrad halts on it. Guards
/// `a_missing_soul_with_a_stored_hash_halts_and_without_one_is_a_first_run`,
/// `a_missing_soul_with_an_empty_or_unreadable_hash_file_halts`.
const SEALED_HASH_WITHOUT_SOUL_ERROR: &str = "Soul document missing but a sealed hash is stored";

/// The report for a soul document that carries no `soul` field: the seal
/// cannot be checked, and nothing is hashed in its place (#13). Not a
/// first run.
const SOUL_FIELD_MISSING_ERROR: &str =
    "The stored soul document lacks its soul field; the seal cannot be checked";

/// The bounds on the one client (#41): a database that accepts the
/// connection and never answers used to hold a verification, and with it
/// the boot, for good.
const DB_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DB_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The soul as the seal serializes it: the `soul` field of the document,
/// the way the brain's `seal_soul` writes it. The hash is of these bytes.
fn canonical(soul_json: &serde_json::Value) -> Result<String> {
    let soul_content = soul_json
        .get("soul")
        .ok_or_else(|| anyhow::anyhow!("{SOUL_FIELD_MISSING_ERROR}"))?;

    // Use to_string_pretty to match embra-brain's seal_soul() serialization
    serde_json::to_string_pretty(soul_content)
        .context("The stored soul document does not serialize; the seal cannot be checked")
}

/// The SHA-256 of a soul's serialization, as the seal's hash file holds it.
pub fn hash_of(canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// How the soul stands for a service that works from it
/// (`GetSealedSoul`). Four answers, and never one for another: a service
/// that is told there is no soul waits for one, and one that is told the
/// soul was not read asks again.
#[derive(Debug, PartialEq, Eq)]
pub enum Sealed {
    /// The soul verifies: the hash it was held against, and the soul in
    /// the seal's own serialization, whose SHA-256 is that hash.
    Soul { hash: String, text: String },
    /// No soul is sealed on this machine: no document and no hash.
    None,
    /// A soul is there, or was, and does not verify: the report.
    Refused(String),
    /// The database did not answer, or answered with an error: nothing is
    /// known of the soul.
    Unread(String),
}

pub struct SoulVerifier {
    wardsondb_url: String,
    hash_path: std::path::PathBuf,
    /// One client for the verifier's lifetime (#41): every `VerifySoul`
    /// and `GetSoulStatus` used to build its own, pool and TLS state
    /// included, and kept no connection warm.
    client: reqwest::Client,
    /// The database's key, read from embrad's file at each request: embrad
    /// makes it after this service has started, before the database. None
    /// for a plain URL, a development run's.
    api_key: Option<std::path::PathBuf>,
}

impl SoulVerifier {
    /// Over plain HTTP, without a key: a development run's database.
    pub fn new(wardsondb_url: String, hash_path: std::path::PathBuf) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(DB_CONNECT_TIMEOUT)
            .timeout(DB_REQUEST_TIMEOUT)
            .build()
            .expect("a client with timeouts builds");
        Self { wardsondb_url, hash_path, client, api_key: None }
    }

    /// The reader for `wardsondb_url`: over TLS ([`secured`](Self::secured))
    /// for an `https://` URL, the OS's, and over plain HTTP for any other,
    /// a development run's.
    pub fn for_url(wardsondb_url: String, hash_path: std::path::PathBuf, authority: impl FnOnce() -> Result<embra_common::tls::Authority>, address: std::net::IpAddr, api_key: std::path::PathBuf) -> Result<Self> {
        if wardsondb_url.starts_with("https://") {
            Self::secured(wardsondb_url, hash_path, &authority()?, address, api_key)
        } else {
            Ok(Self::new(wardsondb_url, hash_path))
        }
    }

    /// Over TLS, the OS's: the database at its own name under `localhost`,
    /// resolved to `address` and verified under `authority` (the machine's
    /// CA, this service's own), and its key from `api_key` on every request.
    pub fn secured(wardsondb_url: String, hash_path: std::path::PathBuf, authority: &embra_common::tls::Authority, address: std::net::IpAddr, api_key: std::path::PathBuf) -> Result<Self> {
        let client = embra_common::tls::database_client(authority, address, None)?
            .connect_timeout(DB_CONNECT_TIMEOUT)
            .timeout(DB_REQUEST_TIMEOUT)
            .build()
            .context("the database's client does not build")?;
        Ok(Self { wardsondb_url, hash_path, client, api_key: Some(api_key) })
    }

    /// Verify the soul.
    /// Returns (valid, computed_hash, stored_hash, error_message).
    pub async fn verify(&self) -> (bool, String, String, String) {
        match self.verify_inner().await {
            Ok((computed, stored)) => {
                if computed == stored {
                    (true, computed, stored, String::new())
                } else {
                    (false, computed, stored, "Hash mismatch".to_string())
                }
            }
            Err(e) => {
                let msg = format!("{}", e);
                (false, String::new(), String::new(), msg)
            }
        }
    }

    async fn verify_inner(&self) -> Result<(String, String)> {
        // Read soul from WardSONDB
        let soul_json = match self.read_soul_from_db().await? {
            Some(doc) => doc,
            None => {
                // A missing document is a first run only when no hash file
                // is there at all. Presence is the question, not content: an
                // empty or unreadable hash file beside a missing document is
                // tamper or data loss as much as a full one (#9), and a file
                // whose presence cannot be told halts too. Every one of these
                // reports is some sentence other than NO_SOUL_ERROR.
                match self.stored_hash_is_present() {
                    Ok(false) => anyhow::bail!(NO_SOUL_ERROR),
                    Ok(true) => anyhow::bail!(
                        "{SEALED_HASH_WITHOUT_SOUL_ERROR} at {} — restore DATA, or remove the hash to start over",
                        self.hash_path.display()
                    ),
                    Err(e) => anyhow::bail!(
                        "Soul document missing and the seal hash at {} could not be checked ({e}) — fix STATE, or remove the hash to start over",
                        self.hash_path.display()
                    ),
                }
            }
        };

        // Compute SHA-256
        let computed_hash = self.compute_hash(&soul_json)?;
        debug!("Computed soul hash: {}", computed_hash);

        // Read stored hash from STATE
        let stored_hash = self.read_stored_hash(&computed_hash)?;
        debug!("Stored soul hash: {}", stored_hash);

        Ok((computed_hash, stored_hash))
    }

    /// The sealed soul for a service that works from it: verified here, by
    /// the same steps as [`verify`](Self::verify), and handed over as the
    /// bytes the hash is of. A database that does not answer is told apart
    /// from a soul that is not there and from one that does not verify.
    pub async fn sealed(&self) -> Sealed {
        let document = match self.read_soul_from_db().await {
            Ok(Some(document)) => document,
            Ok(None) => {
                // Presence is the question, as in `verify_inner`: a hash
                // file of any content beside no document is no first run.
                return match self.stored_hash_is_present() {
                    Ok(false) => Sealed::None,
                    Ok(true) => Sealed::Refused(format!("{SEALED_HASH_WITHOUT_SOUL_ERROR} at {}", self.hash_path.display())),
                    Err(e) => Sealed::Refused(format!("Soul document missing and the seal hash at {} could not be checked ({e})", self.hash_path.display())),
                };
            }
            Err(e) => return Sealed::Unread(format!("{e:#}")),
        };
        let text = match canonical(&document) {
            Ok(text) => text,
            Err(e) => return Sealed::Refused(format!("{e:#}")),
        };
        let computed = hash_of(&text);
        match self.read_stored_hash(&computed) {
            Ok(stored) if stored == computed => Sealed::Soul { hash: computed, text },
            Ok(_) => Sealed::Refused("Hash mismatch".to_string()),
            Err(e) => Sealed::Refused(format!("{e:#}")),
        }
    }

    /// The soul document, or `None` when the database has no such document.
    async fn read_soul_from_db(&self) -> Result<Option<serde_json::Value>> {
        let url = format!("{}/soul.invariant/docs/soul", self.wardsondb_url);

        let mut request = self.client.get(&url);
        if let Some(path) = &self.api_key {
            let key = embra_common::tls::read_token(path).with_context(|| format!("the database's key could not be read at {}", path.display()))?;
            request = request.bearer_auth(key);
        }
        let response = request.send().await
            .context("Failed to connect to WardSONDB")?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let envelope: serde_json::Value = response.json().await
            .context("Failed to parse WardSONDB response")?;

        if !envelope["ok"].as_bool().unwrap_or(false) {
            let err = envelope["error"]["message"].as_str().unwrap_or("unknown error");
            anyhow::bail!("WardSONDB error: {}", err);
        }

        let doc = envelope["data"].clone();
        if doc.is_null() {
            anyhow::bail!("Soul document is null");
        }

        Ok(Some(doc))
    }

    /// The hash of the soul as sealed: the `soul` field of the document
    /// (not the metadata around it), serialized the way the brain's
    /// `seal_soul` serializes it. A document without the field, or one that
    /// does not serialize, is a failed verification, never a hash over a
    /// stand-in such as `null` or the empty string (#13).
    fn compute_hash(&self, soul_json: &serde_json::Value) -> Result<String> {
        Ok(hash_of(&canonical(soul_json)?))
    }

    /// Whether a seal hash file is present: `Ok(true)` for a file of any
    /// content, `Ok(false)` only when nothing is there, and the error when
    /// that cannot be told. The 404 path asks this and never reads the file.
    fn stored_hash_is_present(&self) -> std::io::Result<bool> {
        match std::fs::metadata(&self.hash_path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The hash the soul is held against: the stored one. Where none is
    /// stored it is the line of the mark that is the soul's own hash
    /// (`embra_boot::seal`), since the seal was cut short behind its soul; the
    /// brain gives it the file. `computed` is the soul's.
    fn read_stored_hash(&self, computed: &str) -> Result<String> {
        let path = &self.hash_path;
        if !path.try_exists().with_context(|| format!("the seal hash at {} could not be checked", path.display()))? {
            let marked = embra_boot::seal::marked(path).context("Failed to read the mark of a seal that was cut short")?;
            if marked.iter().any(|hash| hash == computed) {
                tracing::warn!("the seal was cut short before its hash was stored: the soul is held against its mark");
                return Ok(computed.to_string());
            }
            // A soul document exists (the 404 path checks presence with
            // `stored_hash_is_present` and never reads the file), so a
            // missing hash is a lost or tampered STATE, and embrad halts on
            // this report (#14: the recovery is named).
            anyhow::bail!(
                "No stored soul hash at {} while a soul document exists — restore STATE, or start over: with a clean install from the installer's medium, or on an unencrypted disk image with seed-state.sh --wipe data on its host",
                path.display()
            );
        }

        let hash = std::fs::read_to_string(path)
            .context("Failed to read stored soul hash")?
            .trim()
            .to_string();

        if hash.is_empty() {
            anyhow::bail!("Stored soul hash is empty");
        }

        Ok(hash)
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn verifier(hash_path: &str) -> SoulVerifier {
        SoulVerifier::new("http://127.0.0.1:1".to_string(), hash_path.into())
    }

    /// The same value and the same hash stand in embra-brain's tests
    /// (`embra-brain/src/learning/soul.rs`, `parity_tests`). The brain seals
    /// with its hash and this service computes it again at every boot: the
    /// two have to serialize a value the same way, byte for byte.
    const PARITY_SOUL: &str = r#"{"name":"Parity","format":"graph.v1","nodes":[{"id":"self","type":"self","text":"Ünïcode — “quoted”\nsecond line","weight":1},{"id":"a","type":"value","text":"t","tags":[],"meta":{}}],"edges":[{"src":"self","dst":"a","relation":"holds"}],"n":42,"neg":-7,"flag":true,"nothing":null}"#;
    const PARITY_HASH: &str = "2e825f06286345aa0e369f9107d34b5d9e77ddd4bdd693408f7a8a997a170f51";

    #[test]
    fn the_hash_is_the_one_the_brain_seals_with() {
        let soul: serde_json::Value = serde_json::from_str(PARITY_SOUL).unwrap();
        // As stored: the soul inside its document. Only the soul is hashed.
        let doc = serde_json::json!({
            "_id": "soul",
            "soul": soul,
            "sha256": "not read here",
            "sealed_at": "2026-01-01T00:00:00Z",
            "sealed": true,
        });
        assert_eq!(verifier("/nonexistent").compute_hash(&doc).unwrap(), PARITY_HASH);
    }

    /// A document without its `soul` field is a failed verification, not a
    /// hash over `null` (#13), in words that are not a first run.
    #[test]
    fn a_document_without_its_soul_field_does_not_hash() {
        let doc = serde_json::json!({ "_id": "soul", "sha256": "x" });
        let err = verifier("/nonexistent").compute_hash(&doc).unwrap_err().to_string();
        assert_eq!(err, SOUL_FIELD_MISSING_ERROR);
        assert!(!err.contains("no soul") && !err.contains("not found"), "{err}");
    }

    /// embrad compares the first-run report with this sentence, exactly
    /// (`is_first_run` in `embrad/src/supervisor.rs`); every other report
    /// of this module is some other sentence.
    #[test]
    fn the_no_soul_report_is_the_sentence_embrad_compares() {
        assert_eq!(NO_SOUL_ERROR, "Soul document not found — no soul exists (first run or data loss)");
    }

    #[test]
    fn the_no_soul_report_carries_the_words_embrad_looks_for() {
        assert!(NO_SOUL_ERROR.contains("no soul"));
        assert!(NO_SOUL_ERROR.contains("not found"));
        assert!(
            !SEALED_HASH_WITHOUT_SOUL_ERROR.contains("no soul")
                && !SEALED_HASH_WITHOUT_SOUL_ERROR.contains("not found"),
            "embrad must halt on it"
        );
    }

    /// A 404 for the soul document is a first run only without a stored
    /// hash. With one it is tamper or data loss, reported in words embrad
    /// halts on (#9).
    #[tokio::test]
    async fn a_missing_soul_with_a_stored_hash_halts_and_without_one_is_a_first_run() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/soul.invariant/docs/soul"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("embra-trustd-h5-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hash = dir.join("soul.sha256");
        std::fs::write(&hash, "abc123\n").unwrap();

        let (valid, _, _, err) = SoulVerifier::new(server.uri(), hash.clone()).verify().await;
        assert!(!valid);
        assert!(err.starts_with(SEALED_HASH_WITHOUT_SOUL_ERROR), "{err}");
        assert!(err.contains(hash.to_str().unwrap()), "{err}");
        assert!(!err.contains("no soul") && !err.contains("not found"), "embrad must halt on it: {err}");

        let (valid, _, _, err) = SoulVerifier::new(server.uri(), dir.join("absent.sha256")).verify().await;
        assert!(!valid);
        assert_eq!(err, NO_SOUL_ERROR, "no hash: a first run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// For a service that works from the soul, the four standings are told
    /// apart: the soul that verifies comes as the bytes its hash is of; no
    /// document and no hash is no soul; a document that does not verify, or
    /// a hash without a document, is a refusal; and a database that answers
    /// with an error, or not at all, says nothing of the soul. A service
    /// told "none" waits, and one told "unread" asks again: neither may be
    /// taken for the other.
    #[tokio::test]
    async fn the_sealed_soul_is_handed_over_as_the_bytes_its_hash_is_of_and_each_other_standing_is_told_apart() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let soul: serde_json::Value = serde_json::from_str(PARITY_SOUL).unwrap();
        let answers = async |status: u16, body: serde_json::Value| {
            let server = MockServer::start().await;
            Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(status).set_body_json(body)).mount(&server).await;
            server
        };
        let held = answers(200, serde_json::json!({"ok": true, "data": {"_id": "soul", "soul": soul, "sealed_at": "2026-01-01T00:00:00Z"}, "meta": {}})).await;
        let fieldless = answers(200, serde_json::json!({"ok": true, "data": {"_id": "soul"}, "meta": {}})).await;
        let failing = answers(500, serde_json::json!({"ok": false, "error": {"message": "the storage engine is poisoned"}})).await;
        let empty = MockServer::start().await;
        let dir = std::env::temp_dir().join(format!("embra-trustd-sealed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (hash, absent) = (dir.join("soul.sha256"), dir.join("absent.sha256"));
        std::fs::write(&hash, format!("{PARITY_HASH}\n")).unwrap();
        let sealed = async |url: String, hash: &std::path::Path| SoulVerifier::new(url, hash.to_path_buf()).sealed().await;

        let Sealed::Soul { hash: verified, text } = sealed(held.uri(), &hash).await else { panic!("the soul verifies") };
        assert_eq!(verified, PARITY_HASH);
        assert_eq!(hash_of(&text), PARITY_HASH, "the bytes handed over are the ones the hash is of");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), soul, "the soul alone, without the document around it");

        assert_eq!(sealed(empty.uri(), &absent).await, Sealed::None, "no document and no hash");
        let lost = sealed(empty.uri(), &hash).await;
        assert!(matches!(&lost, Sealed::Refused(why) if why.starts_with(SEALED_HASH_WITHOUT_SOUL_ERROR)), "a hash without its soul: {lost:?}");
        std::fs::write(&hash, "0".repeat(64)).unwrap();
        assert_eq!(sealed(held.uri(), &hash).await, Sealed::Refused("Hash mismatch".to_string()));
        assert!(matches!(sealed(held.uri(), &absent).await, Sealed::Refused(why) if why.starts_with("No stored soul hash")), "a soul without its hash");
        assert_eq!(sealed(fieldless.uri(), &hash).await, Sealed::Refused(SOUL_FIELD_MISSING_ERROR.to_string()));

        for (url, said) in [(failing.uri(), "an error of the database's"), ("http://127.0.0.1:1".to_string(), "no database")] {
            let unread = sealed(url, &hash).await;
            assert!(matches!(&unread, Sealed::Unread(why) if !why.is_empty()), "{said}: {unread:?}");
        }
        // Nor is a database that does not answer a first run where no hash
        // is stored: nothing was read, so nothing is known.
        assert!(matches!(sealed("http://127.0.0.1:1".to_string(), &absent).await, Sealed::Unread(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A seal that was cut short behind its soul has its hash on the mark
    /// alone (`embra_boot::seal`), beside those of other souls that were
    /// handed over and never came to stand. The soul is taken by its own line
    /// and by no other, and a mark without a soul is no seal: the boot is a
    /// first run. Where a hash is stored the mark says nothing.
    #[tokio::test]
    async fn a_seal_that_was_cut_short_is_held_against_its_mark() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let soul: serde_json::Value = serde_json::from_str(PARITY_SOUL).unwrap();
        let doc = serde_json::json!({"ok": true, "data": {"_id": "soul", "soul": soul}, "meta": {}});
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(200).set_body_json(doc)).mount(&server).await;
        let none = MockServer::start().await;
        let dir = std::env::temp_dir().join(format!("embra-trustd-mark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hash = dir.join("soul.sha256");
        let mark = embra_boot::seal::mark_of(&hash);
        let other = "0".repeat(64);
        let verdict = async |of: &MockServer| {
            let (valid, _, _, err) = SoulVerifier::new(of.uri(), hash.clone()).verify().await;
            (valid, err)
        };

        assert!(verdict(&server).await.1.starts_with("No stored soul hash"), "neither: STATE was lost");
        std::fs::write(&mark, format!("{other}\n")).unwrap();
        assert!(verdict(&server).await.1.starts_with("No stored soul hash"), "a mark of another soul alone");
        std::fs::write(&mark, format!("{other}\n{PARITY_HASH}\n")).unwrap();
        assert_eq!(verdict(&server).await, (true, String::new()));
        assert_eq!(verdict(&none).await, (false, NO_SOUL_ERROR.to_string()), "no soul came to stand");
        std::fs::write(&hash, &other).unwrap();
        assert_eq!(verdict(&server).await, (false, "Hash mismatch".to_string()), "a stored hash is the one that counts");
        std::fs::write(&hash, PARITY_HASH).unwrap();
        assert_eq!(verdict(&server).await, (true, String::new()));
        assert!(mark.exists(), "trustd writes nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The verification of 2026-10-24: `read_stored_hash` errs on an empty
    /// or unreadable file, so keying the 404 branch on it read "present but
    /// empty" as "never sealed" and started Learning Mode. The branch keys
    /// on presence now; what the file holds does not matter.
    #[tokio::test]
    async fn a_missing_soul_with_an_empty_or_unreadable_hash_file_halts() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/soul.invariant/docs/soul"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("embra-trustd-h5-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let empty = dir.join("empty.sha256");
        std::fs::write(&empty, "  \n").unwrap();
        let (valid, _, _, err) = SoulVerifier::new(server.uri(), empty.clone()).verify().await;
        assert!(!valid);
        assert!(err.starts_with(SEALED_HASH_WITHOUT_SOUL_ERROR), "an empty hash file is still a stored hash: {err}");
        assert_ne!(err, NO_SOUL_ERROR);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = dir.join("unreadable.sha256");
            std::fs::write(&unreadable, "abc123\n").unwrap();
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
            let (valid, _, _, err) = SoulVerifier::new(server.uri(), unreadable.clone()).verify().await;
            assert!(!valid);
            assert!(err.starts_with(SEALED_HASH_WITHOUT_SOUL_ERROR), "an unreadable hash file is present: {err}");
            let _ = std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A database that refuses the request for want of its key answers as
    /// the database's middleware does (401, `Valid API key required`): the
    /// verdict names that refusal, never a first run, whether a hash is
    /// stored or not.
    #[tokio::test]
    async fn a_database_that_refuses_the_key_never_reads_as_a_first_run() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let refusal = serde_json::json!({"ok": false, "error": {"code": "UNAUTHORIZED", "message": "Valid API key required"}, "meta": {}});
        Mock::given(method("GET"))
            .and(path("/soul.invariant/docs/soul"))
            .respond_with(ResponseTemplate::new(401).set_body_json(refusal))
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("embra-trustd-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for hash in [dir.join("absent.sha256"), dir.join("soul.sha256")] {
            if hash.ends_with("soul.sha256") {
                std::fs::write(&hash, "abc123\n").unwrap();
            }
            let (valid, _, _, err) = SoulVerifier::new(server.uri(), hash.clone()).verify().await;
            assert!(!valid);
            assert_eq!(err, "WardSONDB error: Valid API key required", "{hash:?}");
            assert_ne!(err, NO_SOUL_ERROR);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The soul's reader over TLS reaches the database at its own name
    /// under `localhost`, verified under the machine's CA alone, with the
    /// database's key on the request, read from embrad's file at the
    /// request: a database under another name or of another CA is reached
    /// by nothing, a plain URL is refused, and without its key file nothing
    /// is asked. The client the brain builds carries the key the same way.
    #[tokio::test]
    async fn the_database_client_trusts_the_machines_ca_alone_names_the_database_and_sends_its_key() {
        use embra_common::tls::test_support::{StandInDatabase, TestCa};
        let dir = std::env::temp_dir().join(format!("embra-trustd-database-client-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = "0123456789abcdef0123456789abcdef";
        let key_file = dir.join("wardsondb-api.key");
        std::fs::write(&key_file, format!("{key}\n")).unwrap();
        let ca = TestCa::new();
        let answer = |path: &str, key: Option<&str>| match (path, key) {
            ("/soul.invariant/docs/soul", Some("0123456789abcdef0123456789abcdef")) => (404, String::new()),
            _ => (401, r#"{"ok":false,"error":{"code":"UNAUTHORIZED","message":"Valid API key required"},"meta":{}}"#.to_string()),
        };
        let database = StandInDatabase::start(&ca, "wardsondb.localhost", answer).await;
        let url = |port: u16| format!("https://wardsondb.localhost:{port}");
        let verifier = |url: String, authority: &embra_common::tls::Authority| SoulVerifier::secured(url, dir.join("absent.sha256"), authority, database.address.ip(), key_file.clone()).unwrap();

        let (_, _, _, err) = verifier(url(database.address.port()), &ca.authority()).verify().await;
        assert_eq!(err, NO_SOUL_ERROR, "the request reached the database with its key");
        assert_eq!(database.seen(), [("/soul.invariant/docs/soul".to_string(), Some(key.to_string()))]);

        // Another name, another CA, a plain URL: nothing is read.
        let elsewhere = StandInDatabase::start(&ca, "localhost", answer).await;
        let (_, _, _, err) = verifier(url(elsewhere.address.port()), &ca.authority()).verify().await;
        assert!(err.contains("Failed to connect to WardSONDB"), "{err}");
        let (_, _, _, err) = verifier(url(database.address.port()), &TestCa::new().authority()).verify().await;
        assert!(err.contains("Failed to connect to WardSONDB"), "{err}");
        let (_, _, _, err) = verifier(format!("http://wardsondb.localhost:{}", database.address.port()), &ca.authority()).verify().await;
        assert!(err.contains("Failed to connect to WardSONDB"), "{err}");
        assert!(elsewhere.seen().is_empty() && database.seen().len() == 1, "none of them asked anything");
        // Nor a plain server that would answer: HTTPS alone.
        let plain = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any()).respond_with(wiremock::ResponseTemplate::new(404)).mount(&plain).await;
        let (_, _, _, err) = verifier(plain.uri(), &ca.authority()).verify().await;
        assert_ne!(err, NO_SOUL_ERROR, "a plain server is not asked");
        assert!(plain.received_requests().await.unwrap().is_empty());
        // A redirect is not followed: a database that sends the request
        // elsewhere has answered nothing, and is never a first run.
        let moving = StandInDatabase::start(&ca, "wardsondb.localhost", |path, _| if path == "/moved" { (404, String::new()) } else { (302, String::new()) }).await;
        let (_, _, _, err) = verifier(url(moving.address.port()), &ca.authority()).verify().await;
        assert_ne!(err, NO_SOUL_ERROR, "{err}");
        assert_eq!(moving.seen().len(), 1, "/moved was never asked");
        // The URL decides: an https one is read over TLS, any other plain.
        assert!(SoulVerifier::for_url(url(database.address.port()), dir.join("h"), || Ok(ca.authority()), database.address.ip(), key_file.clone()).unwrap().api_key.is_some());
        assert!(SoulVerifier::for_url(plain.uri(), dir.join("h"), || anyhow::bail!("no authority is asked for a plain URL"), database.address.ip(), key_file.clone()).unwrap().api_key.is_none());

        // Without its key file nothing is asked.
        std::fs::remove_file(&key_file).unwrap();
        let (_, _, _, err) = verifier(url(database.address.port()), &ca.authority()).verify().await;
        assert!(err.contains("the database's key could not be read"), "{err}");
        assert_eq!(database.seen().len(), 1);

        // The brain's client: the key on every request, in a header marked sensitive.
        let client = embra_common::tls::database_client(&ca.authority(), database.address.ip(), Some(key)).unwrap().build().unwrap();
        let answered = client.get(format!("{}/soul.invariant/docs/soul", url(database.address.port()))).send().await.unwrap();
        assert_eq!(answered.status(), 404);
        assert_eq!(database.seen().last().unwrap().1.as_deref(), Some(key));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn soul_server_doc() -> serde_json::Value {
        let soul: serde_json::Value = serde_json::from_str(PARITY_SOUL).unwrap();
        serde_json::json!({ "ok": true, "data": { "_id": "soul", "soul": soul, "sealed": true } })
    }

    async fn verify_against(body: serde_json::Value, stored: Option<&str>) -> (bool, String, String, String) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/soul.invariant/docs/soul"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "embra-trustd-verify-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let hash = dir.join("soul.sha256");
        if let Some(h) = stored {
            std::fs::write(&hash, format!("{h}\n")).unwrap();
        }
        let out = SoulVerifier::new(server.uri(), hash).verify().await;
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    /// The verdict end to end: the stored hash equal to the computed one
    /// verifies; any other stored hash is a mismatch, with both hashes in
    /// the report for the operator (#52).
    #[tokio::test]
    async fn a_hash_mismatch_is_reported_and_a_match_verifies() {
        let (valid, computed, stored, err) = verify_against(soul_server_doc(), Some(PARITY_HASH)).await;
        assert!(valid, "{err}");
        assert_eq!((computed.as_str(), stored.as_str(), err.as_str()), (PARITY_HASH, PARITY_HASH, ""));

        let other = "0".repeat(64);
        let (valid, computed, stored, err) = verify_against(soul_server_doc(), Some(&other)).await;
        assert!(!valid);
        assert_eq!(err, "Hash mismatch");
        assert_eq!(computed, PARITY_HASH);
        assert_eq!(stored, other);
    }

    /// No report of a failing database or a malformed document is the
    /// first-run sentence, whatever the database says: a verification that
    /// could not run halts the boot, it never re-seals (#52).
    #[tokio::test]
    async fn the_reports_of_a_failing_database_never_read_as_a_first_run() {
        let soul: serde_json::Value = serde_json::from_str(PARITY_SOUL).unwrap();
        let cases = [
            serde_json::json!({ "ok": false, "error": { "message": "collection not found" } }),
            serde_json::json!({ "ok": false, "error": { "message": "no soul here, boom" } }),
            serde_json::json!({ "ok": true, "data": null }),
            serde_json::json!({ "ok": true, "data": { "_id": "soul", "sealed": true } }),
            serde_json::json!({ "ok": true, "data": { "_id": "soul", "soul": soul } }),
        ];
        for body in cases {
            let (valid, _, _, err) = verify_against(body.clone(), None).await;
            assert!(!valid, "{body}");
            assert_ne!(err, NO_SOUL_ERROR, "{body}: {err}");
            assert!(!err.is_empty(), "{body}");
        }
        // The last case is the honest soul with no stored hash: the report
        // names the recovery and is not a first run either.
        let (_, _, _, err) = verify_against(soul_server_doc(), None).await;
        assert!(err.starts_with("No stored soul hash at") && err.contains("a clean install") && err.contains("on an unencrypted disk image with seed-state.sh --wipe data"), "{err}");
        // A database that cannot be reached at all.
        let (valid, _, _, err) = verifier("/nonexistent/soul.sha256").verify().await;
        assert!(!valid);
        assert!(err.starts_with("Failed to connect to WardSONDB"), "{err}");
    }

    /// A soul without its stored hash is a failed verification, and embrad
    /// halts on it. The report must not read as a first boot.
    #[test]
    fn a_missing_or_empty_hash_does_not_read_as_a_missing_soul() {
        let err = verifier("/nonexistent/soul.sha256")
            .read_stored_hash(PARITY_HASH)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("no soul") && !err.contains("not found"), "{err}");

        let dir = std::env::temp_dir().join(format!("embra-trustd-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("soul.sha256");
        std::fs::write(&empty, "  \n").unwrap();
        let err = verifier(empty.to_str().unwrap())
            .read_stored_hash(PARITY_HASH)
            .unwrap_err()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!err.contains("no soul") && !err.contains("not found"), "{err}");
    }
}
