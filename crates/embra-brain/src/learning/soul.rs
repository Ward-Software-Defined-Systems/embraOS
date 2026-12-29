use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::db::WardsonDbClient;

/// Where the seal's hash lives on STATE. `embra-trustd` reads it at every
/// boot, and a stored hash with no soul document halts the boot.
pub(crate) const SOUL_HASH_PATH: &str = "/embra/state/soul.sha256";

pub async fn seal_soul(db: &WardsonDbClient, soul: &serde_json::Value) -> Result<()> {
    seal_soul_at(db, soul, Path::new(SOUL_HASH_PATH)).await
}

/// `seal_soul` with the hash file named (a test's directory).
async fn seal_soul_at(db: &WardsonDbClient, soul: &serde_json::Value, hash_path: &Path) -> Result<()> {
    if !db.collection_exists("soul.invariant").await? {
        db.create_collection("soul.invariant").await?;
    }

    // The hash embra-trustd computes again at every boot. Both sides have to
    // serialize the value the same way, byte for byte, or the next boot
    // halts: `compute_soul_hash` is the one place on this side, and its
    // bytes are pinned (`canonical_meridian_seal_hash_is_frozen`).
    let hash = compute_soul_hash(soul)?;

    let sealed_doc = serde_json::json!({
        "_id": "soul",
        "soul": soul,
        "sha256": hash,
        "sealed_at": chrono::Utc::now().to_rfc3339(),
        "sealed": true,
    });

    db.write("soul.invariant", &sealed_doc).await?;

    // The soul is on the disk before its hash is. The database answers a
    // write it has handed to the kernel, which writes it out within about
    // half a minute, while the hash below is written with an fsync at once.
    // A power cut in between used to leave a hash on STATE with no soul on
    // DATA, which `embra-trustd` reads as tamper or data loss: the boot
    // halts, and the way out is to wipe DATA. With DATA written out first, a
    // cut leaves either no seal at all or a seal that is whole, but for the
    // instant between this line and the next.
    crate::durable::sync_data().await;

    // Write hash to STATE partition for boot-time verification by embra-trustd
    write_soul_hash(hash_path, &hash).await?;
    tracing::info!("Soul hash written to {}", hash_path.display());

    Ok(())
}

/// The hash file, written atomically (`file_patch::write_atomic_create`: a
/// same-directory temp, fsync, rename), so a crash mid-write leaves the
/// old file or none and never a truncated hash that halts every boot.
pub(crate) async fn write_soul_hash(hash_path: &Path, hash: &str) -> Result<()> {
    if let Some(parent) = hash_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    crate::tools::file_patch::write_atomic_create(hash_path, hash.as_bytes())
        .await
        .map_err(|e| anyhow::anyhow!("Failed to write soul hash to STATE: {}", e))
}

const SEAL_UNKNOWN: u8 = 0;
const SEAL_ABSENT: u8 = 1;
const SEAL_PRESENT: u8 = 2;

/// The seal as last read, for [`is_soul_sealed`].
static LAST_KNOWN_SEAL: AtomicU8 = AtomicU8::new(SEAL_UNKNOWN);

/// Whether a soul is sealed: the `soul.invariant` collection exists. The
/// answer is remembered, and a read that fails answers the last known one
/// with a warning — never "unsealed", which every caller would act on as
/// Learning Mode (the verification of 2026-10-24: twelve callers read the
/// error as `false`). Before the first successful read the error is
/// returned. A seal or a ceremony changes the collection, and the next
/// successful read follows it.
pub async fn is_soul_sealed(db: &WardsonDbClient) -> Result<bool> {
    is_soul_sealed_with(db, &LAST_KNOWN_SEAL).await
}

/// [`is_soul_sealed`] with the memory as a parameter, for a test.
pub(crate) async fn is_soul_sealed_with(db: &WardsonDbClient, last_known: &AtomicU8) -> Result<bool> {
    match db.collection_exists("soul.invariant").await {
        Ok(sealed) => {
            last_known.store(if sealed { SEAL_PRESENT } else { SEAL_ABSENT }, Ordering::Relaxed);
            Ok(sealed)
        }
        Err(e) => match last_known.load(Ordering::Relaxed) {
            SEAL_UNKNOWN => {
                tracing::warn!("soul seal read failed before any read had succeeded: {e}");
                Err(e)
            }
            known => {
                let sealed = known == SEAL_PRESENT;
                tracing::warn!(
                    "soul seal read failed; answering the last known state ({}): {e}",
                    if sealed { "sealed" } else { "unsealed" }
                );
                Ok(sealed)
            }
        },
    }
}

/// Reads the seal once at boot, after the migrations, so the memory of
/// [`is_soul_sealed`] is warm before the first client attaches: its error
/// arm then means a database the migrations already failed on, and no
/// first-probe failure can start a turn in Learning Mode (Embra #11).
pub async fn prime_seal_memory(db: &WardsonDbClient) {
    match is_soul_sealed(db).await {
        Ok(sealed) => tracing::info!("soul seal read at boot: {}", if sealed { "sealed" } else { "unsealed" }),
        Err(e) => tracing::warn!("soul seal could not be read at boot: {e}"),
    }
}

/// What the operational turn builds its system prompt from, decided in one
/// place (Embra #11; the round-2 verification's `turn.rs:178`): `Learning`
/// while no soul is sealed; `Sealed` once it is, with the document read;
/// `Refused` when the question could not be answered — the seal probe
/// failing before anything was ever read, the document read failing, or a
/// sealed collection without its document, the state trustd halts a boot
/// on. The turn sends `Refused` to the operator as an Error frame and calls
/// no model. It used to render the Learning Mode placeholder on a failed
/// probe and "(no soul sealed)" under the SOUL header on a failed read: a
/// normal-looking turn, every tool available, no constitution.
#[derive(Debug)]
pub enum SoulForTurn {
    Learning,
    Sealed(serde_json::Value),
    Refused(String),
}

pub async fn soul_for_turn(db: &WardsonDbClient) -> SoulForTurn {
    soul_for_turn_with(db, &LAST_KNOWN_SEAL).await
}

/// [`soul_for_turn`] with the seal memory as a parameter, for a test.
pub(crate) async fn soul_for_turn_with(db: &WardsonDbClient, last_known: &AtomicU8) -> SoulForTurn {
    match is_soul_sealed_with(db, last_known).await {
        Ok(false) => SoulForTurn::Learning,
        Err(e) => SoulForTurn::Refused(format!(
            "Could not verify the sealed soul (storage error: {e}). This turn was not sent; retry in a moment."
        )),
        Ok(true) => match load_sealed_soul(db).await {
            Ok(Some(soul)) => SoulForTurn::Sealed(soul),
            Ok(None) => {
                tracing::error!("the soul collection is present and its document is not; the turn was refused");
                SoulForTurn::Refused(
                    "The sealed soul document could not be read: the collection is there, the document is not. \
                     This turn was not sent; check the database before the next one."
                        .to_string(),
                )
            }
            Err(e) => {
                tracing::warn!("the sealed soul could not be read; the turn was refused: {e}");
                SoulForTurn::Refused(format!(
                    "Could not read the sealed soul (storage error: {e}). This turn was not sent; retry in a moment."
                ))
            }
        },
    }
}

/// Whether a seal hash is stored at `hash_path`: `Ok(true)` for a file of any
/// content, `Ok(false)` only when nothing is there, and the error when that
/// cannot be told (a permission or I/O failure). Presence, not readability,
/// is the question a missing soul document raises: a hash file beside a
/// missing document is the state trustd halts on, whatever the file holds.
pub(crate) fn soul_hash_is_stored(hash_path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(hash_path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// What the seal looks like now (#15): no soul; a soul whose hash matches
/// the stored one; a soul present with a different stored hash or none; or
/// a soul that could not be read. trustd verifies at boot and halts on a
/// mismatch, so the third state is never a boot that was let through — it
/// is a soul or a hash file changed since. The fourth is a database that
/// did not answer (Embra #26, #11: a failed read used to print `unsealed`,
/// the one word that means the turn should not have run). The status
/// surfaces print it; the mode still follows the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealState {
    Unsealed,
    Sealed,
    SealedUnverified,
    Unknown,
}

impl SealState {
    /// The word the status surfaces print: `system_status`, `GetMode`,
    /// `security_check` and `uptime_report`, one word set.
    pub fn status_word(self) -> &'static str {
        match self {
            SealState::Unsealed => "unsealed",
            SealState::Sealed => "sealed",
            SealState::SealedUnverified => "sealed, unverified",
            SealState::Unknown => "unknown",
        }
    }
}

/// The seal re-verified against `SOUL_HASH_PATH`.
pub async fn seal_state(db: &WardsonDbClient) -> SealState {
    seal_state_at(db, Path::new(SOUL_HASH_PATH)).await
}

/// `seal_state` against a given hash file (a test's directory). No soul
/// document is `Unsealed`; a soul that could not be read (the collection
/// probe or the document read failing) is `Unknown`, logged, never
/// `unsealed`. `is_soul_sealed`, which the mode follows, answers its last
/// known state instead.
pub(crate) async fn seal_state_at(db: &WardsonDbClient, hash_path: &Path) -> SealState {
    match load_soul(db).await {
        Ok(Some(soul)) => seal_of(&soul, hash_path),
        Ok(None) => SealState::Unsealed,
        Err(e) => {
            tracing::warn!("the seal could not be read for the status surfaces: {e}");
            SealState::Unknown
        }
    }
}

/// The seal of a soul already loaded, against the hash file: `Sealed` when
/// the hash computed now is the stored one, `SealedUnverified` otherwise.
pub(crate) fn seal_of(soul: &serde_json::Value, hash_path: &Path) -> SealState {
    let stored = std::fs::read_to_string(hash_path).ok().map(|s| s.trim().to_string());
    match (compute_soul_hash(soul), stored) {
        (Ok(computed), Some(stored)) if computed == stored => SealState::Sealed,
        _ => SealState::SealedUnverified,
    }
}

pub async fn load_soul(db: &WardsonDbClient) -> Result<Option<serde_json::Value>> {
    Ok(load_soul_doc(db)
        .await?
        .and_then(|doc| doc.get("soul").cloned()))
}

/// The sealed soul for a caller that has just read `is_soul_sealed` as
/// true: the collection is not probed a second time (#38). The operational
/// turn builds its prompt this way, one probe per turn; a caller that has
/// not asked takes `load_soul`, whose probe keeps an unsealed system at
/// `Ok(None)` (a read of a missing collection is an error, not an absence).
pub async fn load_sealed_soul(db: &WardsonDbClient) -> Result<Option<serde_json::Value>> {
    Ok(read_soul_doc(db)
        .await?
        .and_then(|doc| doc.get("soul").cloned()))
}

/// Load the soul document, trying direct GET first, falling back to query.
async fn load_soul_doc(db: &WardsonDbClient) -> Result<Option<serde_json::Value>> {
    if !db.collection_exists("soul.invariant").await? {
        return Ok(None);
    }
    read_soul_doc(db).await
}

/// The document of a collection known to exist: by its well-known id, else
/// the pre-migration query.
async fn read_soul_doc(db: &WardsonDbClient) -> Result<Option<serde_json::Value>> {
    // Try direct GET by well-known ID. Only a document that is not there
    // falls through to the query (pre-migration data under another id); a
    // failing server is an error, never an absence.
    match db.read("soul.invariant", "soul").await {
        Ok(doc) => return Ok(Some(doc)),
        Err(e) if crate::db::error::is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    // Fallback: query (pre-migration data)
    let results = db
        .query("soul.invariant", &crate::db::client::first_doc_query_body())
        .await?;
    Ok(results.into_iter().next())
}

fn compute_sha256(data: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Compute the SHA-256 hash of a soul value, using the same serialization
/// as `seal_soul` — and as embra-trustd, which verifies it at every boot.
/// Shared by startup validation and migrations.
pub fn compute_soul_hash(soul: &serde_json::Value) -> Result<String> {
    let soul_json = serde_json::to_string_pretty(soul)?;
    Ok(compute_sha256(&soul_json))
}

#[cfg(test)]
mod parity_tests {
    use super::compute_soul_hash;

    /// A soul value with its keys out of order, nested, with empty
    /// containers, text outside ASCII and a line break.
    ///
    /// The same value and the same hash stand in embra-trustd's tests
    /// (`embra-trustd/src/soul.rs`). trustd computes the hash again at every
    /// boot and halts on a difference, so the two sides have to serialize a
    /// value the same way, byte for byte. If one of them changes, its test
    /// fails.
    const PARITY_SOUL: &str = r#"{"name":"Parity","format":"graph.v1","nodes":[{"id":"self","type":"self","text":"Ünïcode — “quoted”\nsecond line","weight":1},{"id":"a","type":"value","text":"t","tags":[],"meta":{}}],"edges":[{"src":"self","dst":"a","relation":"holds"}],"n":42,"neg":-7,"flag":true,"nothing":null}"#;
    const PARITY_HASH: &str = "2e825f06286345aa0e369f9107d34b5d9e77ddd4bdd693408f7a8a997a170f51";

    #[test]
    fn the_seal_hash_is_the_one_trustd_computes() {
        let soul: serde_json::Value = serde_json::from_str(PARITY_SOUL).unwrap();
        assert_eq!(compute_soul_hash(&soul).unwrap(), PARITY_HASH);
    }

    /// A sealed value with numbers that are not whole. A graph is sealed with
    /// its texts alone; a flat soul, which an older instance may have, with
    /// whatever it was written with.
    const NUMBERS_SOUL: &str = r#"{"format":"graph.v1","name":"Numbers","nodes":[{"id":"self","type":"self","text":"t","weight":0.85,"since":1784505600.125}],"edges":[{"src":"self","dst":"self","relation":"holds","weight":0.1,"decay":1e-7,"span":123456789012.5,"far":1e22}]}"#;
    const NUMBERS_HASH: &str = "70ec34146d6adb9583394532ef5dd3532f6a91b983bb9a3f8d39a7b502b35d0a";

    /// The hash is worked out at every boot from what was read, so a number
    /// has to read as the one that was sealed. The JSON library reads every
    /// number exactly where the database is built with the program that
    /// uses it, as in the image, and a few very long ones as their neighbour
    /// where it is not, as in a build of this crate alone. The hash is one
    /// and the same in both.
    #[test]
    fn a_soul_with_numbers_has_one_hash_whichever_way_they_are_read() {
        let soul: serde_json::Value = serde_json::from_str(NUMBERS_SOUL).unwrap();
        assert_eq!(compute_soul_hash(&soul).unwrap(), NUMBERS_HASH);
        let again: serde_json::Value = serde_json::from_str(&serde_json::to_string(&soul).unwrap()).unwrap();
        assert_eq!(compute_soul_hash(&again).unwrap(), NUMBERS_HASH);
        for n in 0..100_000u32 {
            let text = format!("0.{n:05}");
            let read: f64 = serde_json::from_str(&text).unwrap();
            assert_eq!(read.to_bits(), text.parse::<f64>().unwrap().to_bits(), "{text}");
        }
    }
}

#[cfg(test)]
mod hash_file_tests {
    //! The seal's hash file (#53 b6): whole or absent, never truncated.
    use super::write_soul_hash;
    use std::path::PathBuf;

    fn temp(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "embra-soul-hash-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn the_hash_file_is_written_atomically() {
        let dir = temp("write");
        let path = dir.join("soul.sha256");
        write_soul_hash(&path, "abc123").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abc123");
        // A re-seal replaces it, and no temp is left beside it.
        write_soul_hash(&path, "def456").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "def456");
        assert_eq!(names(&dir), vec!["soul.sha256".to_string()]);
        // A missing parent is created.
        let nested = dir.join("state").join("soul.sha256");
        write_soul_hash(&nested, "789").await.unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "789");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_hash_write_leaves_no_temp() {
        // The parent is a file, so no temp can be created in it.
        let dir = temp("fail");
        std::fs::write(dir.join("state"), "a file where the directory should be").unwrap();
        let err = write_soul_hash(&dir.join("state").join("soul.sha256"), "abc").await.unwrap_err();
        assert!(err.to_string().starts_with("Failed to write soul hash to STATE"), "{err}");
        assert_eq!(names(&dir), vec!["state".to_string()], "nothing else was created");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod seal_memory_tests {
    use super::*;
    use crate::db::WardsonDbClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn server(status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(status)).mount(&server).await;
        server
    }

    /// A database that has the soul's collection and takes the document.
    async fn sealing_server() -> MockServer {
        let server = server(200).await;
        Mock::given(method("POST"))
            .and(path("/soul.invariant/docs"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"ok": true, "data": {"_id": "soul"}, "meta": {}})),
            )
            .mount(&server)
            .await;
        server
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-seal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// The database answers the soul's write before the kernel has written
    /// it out, and the hash is written with an fsync: a power cut between
    /// the two left a hash without a soul, and a boot that halts. The seal
    /// has DATA written out after the soul is handed over and before the
    /// hash exists. The second half shows the order: a hash that cannot be
    /// written ends the seal, and DATA had been written out by then.
    #[tokio::test]
    async fn the_soul_is_written_out_before_its_hash_is_stored() {
        let server = sealing_server().await;
        let db = WardsonDbClient::from_url(&server.uri());
        let soul = serde_json::json!({"format": "graph.v1", "name": "Embra", "nodes": [], "edges": []});

        let dir = scratch("order");
        let hash_path = dir.join("soul.sha256");
        let before = crate::durable::asked();
        seal_soul_at(&db, &soul, &hash_path).await.expect("the seal is made");
        assert_eq!(crate::durable::asked() - before, 1, "DATA is written out once at the seal");
        assert_eq!(std::fs::read_to_string(&hash_path).unwrap(), compute_soul_hash(&soul).unwrap());

        // The hash's parent is a file: the hash cannot be written.
        std::fs::write(dir.join("state"), "a file where the directory should be").unwrap();
        let before = crate::durable::asked();
        let err = seal_soul_at(&db, &soul, &dir.join("state").join("soul.sha256")).await.unwrap_err();
        assert!(err.to_string().starts_with("Failed to write soul hash to STATE"), "{err}");
        assert_eq!(crate::durable::asked() - before, 1, "DATA was written out before the hash was tried");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A soul the database refuses is not written out and gets no hash.
    #[tokio::test]
    async fn a_soul_the_database_refuses_gets_no_hash() {
        let server = server(200).await;
        Mock::given(method("POST")).and(path("/soul.invariant/docs")).respond_with(ResponseTemplate::new(507)).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let dir = scratch("refused");
        let hash_path = dir.join("soul.sha256");
        let before = crate::durable::asked();
        let soul = serde_json::json!({"format": "graph.v1", "name": "Embra", "nodes": [], "edges": []});
        assert!(seal_soul_at(&db, &soul, &hash_path).await.is_err());
        assert_eq!(crate::durable::asked(), before, "nothing was handed over, so nothing is written out");
        assert!(!hash_path.exists(), "no hash without its soul");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A seal read that fails answers the last known state, sealed or
    /// unsealed, and is an error only before anything is known: a transient
    /// database error never flips the callers to Learning Mode.
    #[tokio::test]
    async fn a_failed_seal_read_answers_the_last_known_state_and_never_unsealed() {
        let known = AtomicU8::new(SEAL_UNKNOWN);
        let failing = server(500).await;
        let db_failing = WardsonDbClient::from_url(&failing.uri());
        assert!(is_soul_sealed_with(&db_failing, &known).await.is_err(), "nothing known yet: the error is returned");
        let sealed = server(200).await;
        assert!(is_soul_sealed_with(&WardsonDbClient::from_url(&sealed.uri()), &known).await.unwrap());
        assert!(is_soul_sealed_with(&db_failing, &known).await.unwrap(), "the last known state is sealed");
        let unsealed = server(404).await;
        assert!(!is_soul_sealed_with(&WardsonDbClient::from_url(&unsealed.uri()), &known).await.unwrap());
        assert!(!is_soul_sealed_with(&db_failing, &known).await.unwrap(), "the last known state is unsealed");
    }
}

#[cfg(test)]
mod seal_state_tests {
    use super::{SealState, SoulForTurn, compute_soul_hash, seal_state_at, soul_for_turn_with};
    use crate::db::WardsonDbClient;
    use serde_json::json;
    use std::sync::atomic::AtomicU8;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Embra #11: the turn's soul is read or the turn is refused. A sealed
    /// soul reaches the turn; a probe that fails before anything was read,
    /// a document that cannot be read behind a present collection, and a
    /// present collection without its document each refuse the turn with a
    /// sentence for the operator — never the Learning placeholder, never a
    /// Null soul rendered as "(no soul sealed)".
    #[tokio::test]
    async fn the_turn_takes_a_soul_that_was_read_or_is_refused() {
        let soul = json!({"name": "Embra"});
        let server = server_with_soul(&soul).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let memory = AtomicU8::new(0);
        assert!(matches!(soul_for_turn_with(&db, &memory).await, SoulForTurn::Sealed(s) if s == soul));

        let empty = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(404)).mount(&empty).await;
        let db = WardsonDbClient::from_url(&empty.uri());
        assert!(matches!(soul_for_turn_with(&db, &AtomicU8::new(0)).await, SoulForTurn::Learning));

        let down = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(500)).mount(&down).await;
        let db = WardsonDbClient::from_url(&down.uri());
        match soul_for_turn_with(&db, &AtomicU8::new(0)).await {
            SoulForTurn::Refused(t) => assert!(t.starts_with("Could not verify the sealed soul") && t.contains("not sent"), "{t}"),
            other => panic!("{other:?}"),
        }

        let half = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&half).await;
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(500)).mount(&half).await;
        let db = WardsonDbClient::from_url(&half.uri());
        match soul_for_turn_with(&db, &AtomicU8::new(0)).await {
            SoulForTurn::Refused(t) => assert!(t.starts_with("Could not read the sealed soul"), "{t}"),
            other => panic!("{other:?}"),
        }

        let gone = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&gone).await;
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(404)).mount(&gone).await;
        Mock::given(method("POST")).and(path("/soul.invariant/query")).respond_with(envelope(json!([]))).mount(&gone).await;
        let db = WardsonDbClient::from_url(&gone.uri());
        match soul_for_turn_with(&db, &AtomicU8::new(0)).await {
            SoulForTurn::Refused(t) => assert!(t.contains("the collection is there, the document is not"), "{t}"),
            other => panic!("{other:?}"),
        }
    }

    fn envelope(v: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": v, "meta": {}}))
    }

    async fn server_with_soul(soul: &serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/soul.invariant/docs/soul"))
            .respond_with(envelope(json!({"_id": "soul", "soul": soul})))
            .mount(&server)
            .await;
        server
    }

    /// #38: the operational turn reads the seal, then loads the soul it
    /// knows is there; the load probes the collection no second time, where
    /// `load_soul` (a caller that has not asked) probes first.
    #[tokio::test]
    async fn a_sealed_soul_is_loaded_without_a_second_probe() {
        let soul = json!({"name": "Embra"});
        let server = server_with_soul(&soul).await;
        let db = WardsonDbClient::from_url(&server.uri());

        let loaded = super::load_sealed_soul(&db).await.expect("read").expect("a soul");
        assert_eq!(loaded, soul);
        let paths = |reqs: Vec<wiremock::Request>| -> Vec<String> {
            reqs.iter().map(|r| format!("{} {}", r.method, r.url.path())).collect()
        };
        assert_eq!(
            paths(server.received_requests().await.unwrap_or_default()),
            ["GET /soul.invariant/docs/soul"],
            "no probe of the collection"
        );

        let loaded = super::load_soul(&db).await.expect("read").expect("a soul");
        assert_eq!(loaded, soul);
        assert_eq!(
            paths(server.received_requests().await.unwrap_or_default()),
            ["GET /soul.invariant/docs/soul", "GET /soul.invariant", "GET /soul.invariant/docs/soul"],
            "the unasked load probes first"
        );
    }

    fn hash_file(tag: &str, contents: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-seal-state-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("soul.sha256");
        if let Some(c) = contents {
            std::fs::write(&file, c).unwrap();
        }
        file
    }

    /// #15: the word follows the hash as stored now — a match is sealed; a
    /// different or missing hash is sealed and unverified; no soul is
    /// unsealed. trustd halts a mismatch at boot, so the middle state is a
    /// soul or a file changed since, which the status surfaces now show.
    #[tokio::test]
    async fn the_seal_is_re_verified_against_the_stored_hash() {
        let soul = json!({"name": "Embra", "values": ["candor"]});
        let hash = compute_soul_hash(&soul).unwrap();
        let server = server_with_soul(&soul).await;
        let db = WardsonDbClient::from_url(&server.uri());
        assert_eq!(seal_state_at(&db, &hash_file("match", Some(&hash))).await, SealState::Sealed);
        assert_eq!(seal_state_at(&db, &hash_file("other", Some("0000"))).await, SealState::SealedUnverified);
        assert_eq!(seal_state_at(&db, &hash_file("none", None)).await, SealState::SealedUnverified);

        let empty = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(404)).mount(&empty).await;
        let db = WardsonDbClient::from_url(&empty.uri());
        assert_eq!(seal_state_at(&db, &hash_file("unsealed", Some(&hash))).await, SealState::Unsealed);

        // A database that does not answer is `unknown`, never `unsealed`
        // (Embra #26, #11): the collection probe failing, or the document
        // read behind a collection that is there.
        let down = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(500)).mount(&down).await;
        let db = WardsonDbClient::from_url(&down.uri());
        assert_eq!(seal_state_at(&db, &hash_file("down", Some(&hash))).await, SealState::Unknown);
        let half = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&half).await;
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(500)).mount(&half).await;
        let db = WardsonDbClient::from_url(&half.uri());
        assert_eq!(seal_state_at(&db, &hash_file("half", Some(&hash))).await, SealState::Unknown);

        assert_eq!(SealState::Sealed.status_word(), "sealed");
        assert_eq!(SealState::SealedUnverified.status_word(), "sealed, unverified");
        assert_eq!(SealState::Unsealed.status_word(), "unsealed");
        assert_eq!(SealState::Unknown.status_word(), "unknown");
    }
}
