use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::db::WardsonDbClient;

/// Where the seal's hash lives on STATE. `embra-trustd` reads it at every
/// boot, and a stored hash with no soul document halts the boot.
pub(crate) const SOUL_HASH_PATH: &str = "/embra/state/soul.sha256";

/// The soul's collection: one document, `soul`.
const SOUL: &str = "soul.invariant";

/// Seals `soul`: the document in the database, then its hash on STATE. An
/// error leaves no seal behind, whole or half, and the seal can be tried
/// again: a soul whose hash could not be stored is taken back, since the
/// next boot halts on one without the other. An error for which
/// `db::error::is_conflict` is true says that another console's soul stands
/// there.
pub async fn seal_soul(db: &WardsonDbClient, soul: &serde_json::Value) -> Result<()> {
    seal_soul_at(db, soul, Path::new(SOUL_HASH_PATH)).await
}

/// `seal_soul` with the hash file named (a test's directory).
async fn seal_soul_at(db: &WardsonDbClient, soul: &serde_json::Value, hash_path: &Path) -> Result<()> {
    if !db.collection_exists(SOUL).await? {
        // Two consoles may both find it missing; the second create is told so.
        if let Err(e) = db.create_collection(SOUL).await
            && !crate::db::error::is_conflict(&e)
        {
            return Err(e);
        }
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

    if let Err(e) = db.write(SOUL, &sealed_doc).await {
        // An answer can be lost after the write was made: what stands there
        // says whether it was. The time in it is this seal's alone.
        let stands = matches!(read_soul_doc(db).await, Ok(Some(doc)) if doc["sealed_at"] == sealed_doc["sealed_at"] && doc["sha256"] == sealed_doc["sha256"]);
        if !stands {
            return Err(e);
        }
        tracing::warn!("the soul's write was answered with an error and is there all the same: {e}");
    }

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
    if let Err(e) = write_soul_hash(hash_path, &hash).await {
        return Err(match db.delete(SOUL, "soul").await {
            Ok(()) => {
                crate::durable::sync_data().await;
                e
            }
            Err(kept) => anyhow::anyhow!(
                "{e}. The soul itself is stored and could not be taken back ({kept}): with a soul and no hash of it the next boot halts"
            ),
        });
    }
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

/// Whether a soul is sealed: `soul.invariant` holds a document. The
/// answer is remembered, and a read that fails answers the last known one
/// with a warning — never "unsealed", which every caller would act on as
/// Learning Mode (the verification of 2026-10-24: twelve callers read the
/// error as `false`). Before the first successful read the error is
/// returned. A seal or a ceremony changes the collection, and the next
/// successful read follows it.
pub async fn is_soul_sealed(db: &WardsonDbClient) -> Result<bool> {
    is_soul_sealed_with(db, &LAST_KNOWN_SEAL, Path::new(SOUL_HASH_PATH)).await
}

/// The read behind [`is_soul_sealed`]. The collection alone says nothing: a
/// seal that failed at its document leaves it empty, and a machine that
/// took that for sealed had no way back into Learning Mode. Empty beside a
/// stored hash it is a soul that was lost, which is no first boot.
async fn a_soul_stands(db: &WardsonDbClient, hash_path: &Path) -> Result<bool> {
    if !db.collection_exists(SOUL).await? {
        return Ok(false);
    }
    let mut body = crate::db::client::first_doc_query_body();
    body["fields"] = serde_json::json!(["_id"]);
    Ok(!db.query(SOUL, &body).await?.is_empty() || soul_hash_is_stored(hash_path)?)
}

/// [`is_soul_sealed`] with the memory and the hash file as parameters, for
/// a test.
pub(crate) async fn is_soul_sealed_with(db: &WardsonDbClient, last_known: &AtomicU8, hash_path: &Path) -> Result<bool> {
    match a_soul_stands(db, hash_path).await {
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
/// place (Embra #11; the round-2 verification's `turn.rs:178`): the soul
/// that was read, or no turn. `Unsealed` while no soul is sealed: the
/// machine is still in Learning Mode, and a turn beside it would run every
/// tool without a constitution. `Refused` when the question could not be
/// answered — the seal probe or the document's read failing — or when the
/// document is gone and its hash is not, the state trustd halts a boot on.
/// The turn says either to the operator and calls no model.
#[derive(Debug)]
pub enum SoulForTurn {
    Unsealed,
    Sealed(serde_json::Value),
    Refused(String),
}

pub async fn soul_for_turn(db: &WardsonDbClient) -> SoulForTurn {
    soul_for_turn_at(db, Path::new(SOUL_HASH_PATH)).await
}

/// [`soul_for_turn`] against a given hash file (a test's directory).
pub(crate) async fn soul_for_turn_at(db: &WardsonDbClient, hash_path: &Path) -> SoulForTurn {
    match db.collection_exists(SOUL).await {
        Ok(false) => SoulForTurn::Unsealed,
        Err(e) => SoulForTurn::Refused(format!(
            "Could not verify the sealed soul (storage error: {e}). This turn was not sent; retry in a moment."
        )),
        Ok(true) => match load_sealed_soul(db).await {
            Ok(Some(soul)) => SoulForTurn::Sealed(soul),
            // A seal that failed at its document (`a_soul_stands`).
            Ok(None) if matches!(soul_hash_is_stored(hash_path), Ok(false)) => SoulForTurn::Unsealed,
            Ok(None) => {
                tracing::error!("the soul's hash is stored and its document is gone; the turn was refused");
                SoulForTurn::Refused(
                    "The sealed soul could not be read: its hash is stored, its document is not there. \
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
    if !db.collection_exists(SOUL).await? {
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
    match db.read(SOUL, "soul").await {
        Ok(doc) => return Ok(Some(doc)),
        Err(e) if crate::db::error::is_not_found(&e) => {}
        Err(e) => return Err(e),
    }
    // Fallback: query (pre-migration data)
    let results = db
        .query(SOUL, &crate::db::client::first_doc_query_body())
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
    use crate::db::mem::MemDb;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-seal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    fn soul() -> serde_json::Value {
        json!({"format": "graph.v1", "name": "Embra", "nodes": [], "edges": []})
    }

    /// Whether a machine with this database and this hash file reads as
    /// sealed, asked for the first time.
    async fn sealed(db: &WardsonDbClient, hash_path: &Path) -> bool {
        is_soul_sealed_with(db, &AtomicU8::new(SEAL_UNKNOWN), hash_path).await.expect("the database answers")
    }

    /// The database answers the soul's write before the kernel has written
    /// it out, and the hash is written with an fsync: a power cut between
    /// the two left a hash without a soul, and a boot that halts. The seal
    /// has DATA written out after the soul is handed over and before the
    /// hash exists.
    #[tokio::test]
    async fn the_soul_is_written_out_before_its_hash_is_stored() {
        let (_server, mem, db) = MemDb::start().await;
        let dir = scratch("order");
        let hash_path = dir.join("soul.sha256");
        let before = crate::durable::asked();
        seal_soul_at(&db, &soul(), &hash_path).await.expect("the seal is made");
        assert_eq!(crate::durable::asked() - before, 1, "DATA is written out once at the seal");
        assert_eq!(std::fs::read_to_string(&hash_path).unwrap(), compute_soul_hash(&soul()).unwrap());
        assert_eq!(mem.docs(SOUL)[0]["soul"], soul());
        assert!(sealed(&db, &hash_path).await);

        // Another console's seal is a conflict, and stays as it is.
        let other = json!({"format": "graph.v1", "name": "Aster", "nodes": [], "edges": []});
        let err = seal_soul_at(&db, &other, &hash_path).await.unwrap_err();
        assert!(crate::db::error::is_conflict(&err), "{err}");
        assert_eq!(mem.docs(SOUL)[0]["soul"], soul());
        assert_eq!(std::fs::read_to_string(&hash_path).unwrap(), compute_soul_hash(&soul()).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A soul the database refuses gets no hash, and leaves its collection
    /// empty. That read as a seal: the console was told "Soul sealed", every
    /// turn was refused for want of the document, and nothing short of
    /// wiping DATA led back into Learning Mode. It is no seal, and the next
    /// try makes one.
    #[tokio::test]
    async fn a_seal_that_fails_at_its_document_is_no_seal_and_can_be_tried_again() {
        let (_server, mem, db) = MemDb::start().await;
        let dir = scratch("refused");
        let hash_path = dir.join("soul.sha256");
        mem.fail_writes(SOUL, true);
        let before = crate::durable::asked();
        assert!(seal_soul_at(&db, &soul(), &hash_path).await.is_err());
        assert_eq!(crate::durable::asked(), before, "nothing was handed over, so nothing is written out");
        assert!(!hash_path.exists(), "no hash without its soul");
        assert!(mem.has(SOUL) && mem.docs(SOUL).is_empty());
        assert!(!sealed(&db, &hash_path).await, "an empty collection is no soul");
        assert!(matches!(soul_for_turn_at(&db, &hash_path).await, SoulForTurn::Unsealed));

        // Beside a stored hash it is a soul that was lost, and no first boot.
        std::fs::write(&hash_path, "0000").unwrap();
        assert!(sealed(&db, &hash_path).await);
        assert!(matches!(soul_for_turn_at(&db, &hash_path).await, SoulForTurn::Refused(_)));
        std::fs::remove_file(&hash_path).unwrap();

        mem.fail_writes(SOUL, false);
        seal_soul_at(&db, &soul(), &hash_path).await.expect("the next try");
        assert!(sealed(&db, &hash_path).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The next boot halts on a soul without its hash. One whose hash cannot
    /// be stored is taken back, and that is written out as the soul was;
    /// where it cannot be taken back the error says what the next boot does.
    #[tokio::test]
    async fn a_soul_whose_hash_cannot_be_stored_is_taken_back() {
        let (_server, mem, db) = MemDb::start().await;
        let dir = scratch("no-hash");
        // The hash's parent is a file: the hash cannot be written.
        std::fs::write(dir.join("state"), "a file where the directory should be").unwrap();
        let hash_path = dir.join("state").join("soul.sha256");
        let before = crate::durable::asked();
        let err = seal_soul_at(&db, &soul(), &hash_path).await.unwrap_err().to_string();
        assert!(err.starts_with("Failed to write soul hash to STATE") && !err.contains("halts"), "{err}");
        assert_eq!(crate::durable::asked() - before, 2, "the soul was written out before the hash was tried, and its removal after it");
        assert!(mem.docs(SOUL).is_empty());
        assert!(!sealed(&db, &dir.join("none")).await);

        // Asked whether the collection is there, handed the soul, and then
        // asked to take it back.
        mem.fail_calls(SOUL, 2, 1);
        let err = seal_soul_at(&db, &soul(), &hash_path).await.unwrap_err().to_string();
        assert!(err.contains("could not be taken back") && err.contains("the next boot halts"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An answer that is lost says nothing of the write behind it: what
    /// stands in the database does.
    #[tokio::test]
    async fn a_soul_that_stands_though_its_write_was_answered_with_an_error_is_sealed() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct TakesItAndSaysNo(Arc<Mutex<Option<serde_json::Value>>>);
        impl wiremock::Respond for TakesItAndSaysNo {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                match (request.method.as_str(), request.url.path()) {
                    ("POST", "/soul.invariant/docs") => {
                        *self.0.lock().unwrap() = Some(serde_json::from_slice(&request.body).unwrap());
                        ResponseTemplate::new(500)
                    }
                    ("GET", "/soul.invariant/docs/soul") => match self.0.lock().unwrap().clone() {
                        Some(doc) => ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": doc, "meta": {}})),
                        None => ResponseTemplate::new(404),
                    },
                    _ => ResponseTemplate::new(200),
                }
            }
        }
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any()).respond_with(TakesItAndSaysNo::default()).mount(&server).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let dir = scratch("lost-answer");
        let hash_path = dir.join("soul.sha256");
        seal_soul_at(&db, &soul(), &hash_path).await.expect("it stands");
        assert_eq!(std::fs::read_to_string(&hash_path).unwrap(), compute_soul_hash(&soul()).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A seal read that fails answers the last known state, sealed or
    /// unsealed, and is an error only before anything is known: a transient
    /// database error never flips the callers to Learning Mode.
    #[tokio::test]
    async fn a_failed_seal_read_answers_the_last_known_state_and_never_unsealed() {
        let known = AtomicU8::new(SEAL_UNKNOWN);
        let no_hash = Path::new("/nonexistent/soul.sha256");
        let failing = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(500)).mount(&failing).await;
        let down = WardsonDbClient::from_url(&failing.uri());
        assert!(is_soul_sealed_with(&down, &known, no_hash).await.is_err(), "nothing known yet: the error is returned");
        let (_server, mem, db) = MemDb::start().await;
        mem.put(SOUL, json!({"_id": "soul", "soul": soul()}));
        assert!(is_soul_sealed_with(&db, &known, no_hash).await.unwrap());
        assert!(is_soul_sealed_with(&down, &known, no_hash).await.unwrap(), "the last known state is sealed");
        // The collection answers, and the look into it fails.
        mem.fail_calls(SOUL, 1, 1);
        assert!(is_soul_sealed_with(&db, &known, no_hash).await.unwrap());
        assert_eq!(mem.refused(), 1);
        mem.drop_collection(SOUL);
        assert!(!is_soul_sealed_with(&db, &known, no_hash).await.unwrap());
        assert!(!is_soul_sealed_with(&down, &known, no_hash).await.unwrap(), "the last known state is unsealed");
    }
}

#[cfg(test)]
mod seal_state_tests {
    use super::{SealState, SoulForTurn, compute_soul_hash, seal_state_at, soul_for_turn_at};
    use crate::db::WardsonDbClient;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Embra #11: the turn's soul is read or the turn is refused. A sealed
    /// soul reaches the turn; a probe that fails before anything was read,
    /// a document that cannot be read behind a present collection, and a
    /// stored hash without its document each refuse the turn with a
    /// sentence for the operator, and a machine without a soul has none —
    /// never a Null soul rendered as "(no soul sealed)".
    #[tokio::test]
    async fn the_turn_takes_a_soul_that_was_read_or_is_refused() {
        let soul = json!({"name": "Embra"});
        let server = server_with_soul(&soul).await;
        let db = WardsonDbClient::from_url(&server.uri());
        let no_hash = hash_file("turn-none", None);
        assert!(matches!(soul_for_turn_at(&db, &no_hash).await, SoulForTurn::Sealed(s) if s == soul));

        let empty = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(404)).mount(&empty).await;
        let db = WardsonDbClient::from_url(&empty.uri());
        assert!(matches!(soul_for_turn_at(&db, &no_hash).await, SoulForTurn::Unsealed));

        let down = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(500)).mount(&down).await;
        let db = WardsonDbClient::from_url(&down.uri());
        match soul_for_turn_at(&db, &no_hash).await {
            SoulForTurn::Refused(t) => assert!(t.starts_with("Could not verify the sealed soul") && t.contains("not sent"), "{t}"),
            other => panic!("{other:?}"),
        }

        let half = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&half).await;
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(500)).mount(&half).await;
        let db = WardsonDbClient::from_url(&half.uri());
        match soul_for_turn_at(&db, &no_hash).await {
            SoulForTurn::Refused(t) => assert!(t.starts_with("Could not read the sealed soul"), "{t}"),
            other => panic!("{other:?}"),
        }

        let gone = MockServer::start().await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&gone).await;
        Mock::given(method("GET")).and(path("/soul.invariant/docs/soul")).respond_with(ResponseTemplate::new(404)).mount(&gone).await;
        Mock::given(method("POST")).and(path("/soul.invariant/query")).respond_with(envelope(json!([]))).mount(&gone).await;
        let db = WardsonDbClient::from_url(&gone.uri());
        match soul_for_turn_at(&db, &hash_file("turn-lost", Some("0000"))).await {
            SoulForTurn::Refused(t) => assert!(t.contains("its hash is stored, its document is not there"), "{t}"),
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
