use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::Result;
use embra_boot::seal::{mark_of, marked};
use sha2::{Digest, Sha256};

use crate::db::WardsonDbClient;

/// Where the seal's hash lives on STATE. `embra-trustd` reads it at every
/// boot, and a stored hash with no soul document halts the boot.
pub(crate) use embra_boot::seal::SOUL_HASH_PATH;

/// The soul's collection: one document, `soul`.
const SOUL: &str = "soul.invariant";

/// One seal is made at a time: it alone reads the mark and writes it.
static SEALING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The database was handed the soul, or may have been, and does not say
/// whether it took it. The maker of the seal tries it again until that is
/// known, however long the database is away: the steps behind a seal are its
/// maker's, and no other console's.
#[derive(Debug, thiserror::Error)]
#[error("the database does not say whether it took the soul: {0}")]
pub struct Unfinished(String);

/// The soul that stands is another console's.
#[derive(Debug, thiserror::Error)]
#[error("another console has sealed a soul")]
pub struct SealedElsewhere;

/// How long the database has for its part of one try, or of one look
/// ([`finish`]). One that keeps its connections and says nothing would hold
/// the console, and every other that waits for [`SEALING`], for as long as
/// its client waits for a word: a quarter of an hour for each request.
const ANSWERED_WITHIN: std::time::Duration = std::time::Duration::from_secs(30);

async fn answered<T>(within: std::time::Duration, asked: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(within, asked).await.unwrap_or_else(|_| Err(anyhow::anyhow!("the database gave no answer within {} seconds", within.as_secs())))
}

/// How long after an [`Unfinished`] the same seal is tried again.
#[cfg(not(test))]
pub(crate) const AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
pub(crate) const AGAIN_AFTER: std::time::Duration = std::time::Duration::from_millis(5);

/// Seals `soul`: the document in the database, and its hash on STATE.
///
/// `made_at` belongs to the console that makes the seal: `None` before its
/// first try, and handed in again as it came back. It is the time in the
/// document, and tells this seal from another console's, which can be of the
/// same imported graph. After an [`Unfinished`] the same call is made again.
/// Any other error leaves no soul of this console's; [`SealedElsewhere`] says
/// that another's stands.
pub async fn seal_soul(db: &WardsonDbClient, soul: &serde_json::Value, made_at: &mut Option<String>) -> Result<()> {
    seal_soul_at(db, soul, made_at, &hash_path(), ANSWERED_WITHIN).await
}

/// Whether a soul is sealed: what Learning Mode asks before it goes on
/// because of one.
pub async fn a_seal_stands(db: &WardsonDbClient) -> Result<bool> {
    finish(db, &hash_path()).await;
    is_soul_sealed(db).await
}

/// Looks every hour, for as long as the brain runs, for a soul whose hash is
/// not stored yet ([`finish`]): Learning Mode is over then, and until the
/// hash is stored the seal reads as unverified and the machine joins no
/// swarm.
pub fn keep_finishing(db: std::sync::Arc<WardsonDbClient>) {
    crate::proactive::supervise("a seal's hash", move || {
        let db = db.clone();
        async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                finish(&db, &hash_path()).await;
            }
        }
    });
}

/// `seal_soul` with the hash file named (a test's directory), and the time
/// the database has.
async fn seal_soul_at(db: &WardsonDbClient, soul: &serde_json::Value, made_at: &mut Option<String>, hash_path: &Path, within: std::time::Duration) -> Result<()> {
    let _one = SEALING.lock().await;
    let first = made_at.is_none();
    match try_to_seal(db, soul, made_at, hash_path, within).await {
        // Handed over, by this try or an earlier one, and not refused: it
        // stands, or can still come to stand, whatever this look failed at.
        Err(e) if made_at.is_some() && !e.is::<SealedElsewhere>() => {
            if first {
                tracing::warn!("a seal is not finished and is tried again until it is: {e}");
            }
            Err(Unfinished(e.to_string()).into())
        }
        tried => tried,
    }
}

async fn try_to_seal(db: &WardsonDbClient, soul: &serde_json::Value, made_at: &mut Option<String>, hash_path: &Path, within: std::time::Duration) -> Result<()> {
    // The hash embra-trustd computes again at every boot. Both sides have to
    // serialize the value the same way, byte for byte, or the next boot
    // halts: `compute_soul_hash` is the one place on this side, and its
    // bytes are pinned (`canonical_meridian_seal_hash_is_frozen`).
    let hash = compute_soul_hash(soul)?;
    let asked = async {
        match load_soul_doc(db).await? {
            Some(doc) => Ok(doc),
            None => hand_over(db, soul, &hash, &mut *made_at, hash_path).await,
        }
    };
    let stands = answered(within, asked).await?;
    // A boot takes the soul by its mark, so a hash that cannot be stored now
    // holds up neither the console nor a boot: `finish` tries it again.
    if let Err(e) = store_the_hash(&stands, hash_path).await {
        tracing::warn!("the soul stands, and its seal is not whole yet: {e}");
    }
    if made_at.is_none() || stands["sealed_at"].as_str() != made_at.as_deref() || stands["sha256"] != hash.as_str() {
        return Err(SealedElsewhere.into());
    }
    Ok(())
}

/// Hands `soul` to the database, its hash marked on STATE before it, and
/// answers the document that stands then: this one, or the one another
/// console was faster with.
async fn hand_over(db: &WardsonDbClient, soul: &serde_json::Value, hash: &str, made_at: &mut Option<String>, hash_path: &Path) -> Result<serde_json::Value> {
    // The hash of a soul that was lost: with another soul beside it the next
    // boot halts.
    anyhow::ensure!(!soul_hash_is_stored(hash_path)?, "a soul's hash is stored at {}, and its soul is gone", hash_path.display());
    if !db.collection_exists(SOUL).await? {
        // Two consoles may both find it missing; the second create is told so.
        if let Err(e) = db.create_collection(SOUL).await
            && !crate::db::error::is_conflict(&e)
        {
            return Err(e);
        }
    }
    // A soul of an earlier try can still be on its way, whatever this one is
    // answered. Its line stands on the mark, which goes behind a stored hash
    // alone.
    let outstanding = made_at.is_some();
    if !outstanding {
        // Joined to what is there: so can another console's.
        let mut lines = marked(hash_path)?;
        lines.retain(|line| line != hash);
        lines.push(hash.to_string());
        write_soul_hash(&mark_of(hash_path), &format!("{}\n", lines.join("\n")))?;
    }
    let made_at_first = made_at.get_or_insert_with(|| chrono::Utc::now().to_rfc3339());
    let sealed_doc = serde_json::json!({
        "_id": "soul",
        "soul": soul,
        "sha256": hash,
        "sealed_at": made_at_first,
        "sealed": true,
    });
    let Err(e) = db.write(SOUL, &sealed_doc).await else { return Ok(sealed_doc) };
    // An answer can be lost after the write was made: what stands there says
    // whether it was.
    match read_soul_doc(db).await {
        Ok(Some(stands)) => Ok(stands),
        Ok(None) => {
            // An answer that was no and nothing there: refused. Without an
            // answer the database can still be at the write.
            if !outstanding && crate::db::error::was_answered(&e) {
                *made_at = None;
            }
            Err(e)
        }
        Err(unread) => Err(anyhow::anyhow!("{e}; {unread}")),
    }
}

/// Stores the hash of a soul that stands by its mark alone: its seal was cut
/// short behind the soul, in this process or in one before it. Learning Mode
/// looks for one, the brain's start, and `keep_finishing`. A mark without a
/// soul stays, since its soul can still be on its way.
async fn finish(db: &WardsonDbClient, hash_path: &Path) {
    let _one = SEALING.lock().await;
    let finished = async {
        if !marked(hash_path)?.is_empty()
            && let Some(stands) = answered(ANSWERED_WITHIN, load_soul_doc(db)).await?
        {
            store_the_hash(&stands, hash_path).await?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = finished.await {
        tracing::warn!("a seal that was cut short is not whole yet: {e}");
    }
}

/// The last step of a seal: the soul `stands` in the database, and its hash is
/// stored once DATA is written out. The database answers a write it has handed
/// to the kernel, which writes it out within about half a minute: a power cut
/// before that would leave a hash with no soul, which `embra-trustd` reads as
/// tamper or data loss. The mark goes behind it.
async fn store_the_hash(stands: &serde_json::Value, hash_path: &Path) -> Result<()> {
    if !soul_hash_is_stored(hash_path)? {
        let hash = compute_soul_hash(&stands["soul"])?;
        // A soul that no seal handed over: the next boot has to halt on it,
        // and this makes no hash of it.
        anyhow::ensure!(marked(hash_path)?.contains(&hash), "the soul in the database is none that a seal handed over");
        anyhow::ensure!(crate::durable::sync_data().await, "DATA could not be written out");
        write_soul_hash(hash_path, &hash)?;
        tracing::info!("Soul hash written to {}", hash_path.display());
    }
    match std::fs::remove_file(mark_of(hash_path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::anyhow!("its mark could not be removed: {e}")),
        _ => Ok(()),
    }
}

/// `text` as the whole of `path`, on the disk when this returns: a new file
/// renamed over it (`embra_boot::whole`), so that a crash leaves the old file
/// or none and never a truncated hash that halts every boot, and its
/// directory written out, without which the name can be gone after a power
/// cut.
fn write_soul_hash(path: &Path, text: &str) -> Result<()> {
    embra_boot::whole::write(path, text.as_bytes())
        .and_then(|()| std::fs::File::open(path.parent().unwrap_or(Path::new("/")))?.sync_all())
        .map_err(|e| anyhow::anyhow!("Failed to write soul hash to STATE: {e}"))
}

/// The hash file of this machine; a test's own, where it has named one.
fn hash_path() -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(named) = tests_support::NAMED.with(|named| named.borrow().clone()) {
        return named;
    }
    SOUL_HASH_PATH.into()
}

#[cfg(test)]
pub(crate) mod tests_support {
    thread_local! {
        pub(super) static NAMED: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    /// From here to its end this thread's seals are made in a directory of
    /// their own, and not on the machine that runs the test.
    pub(crate) struct SealsIn(pub(crate) std::path::PathBuf);

    impl SealsIn {
        pub(crate) fn a_scratch(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("embra-seals-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a scratch directory");
            NAMED.with(|named| *named.borrow_mut() = Some(dir.join("soul.sha256")));
            Self(dir)
        }
    }

    impl Drop for SealsIn {
        fn drop(&mut self) {
            NAMED.with(|named| *named.borrow_mut() = None);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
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
    is_soul_sealed_with(db, &LAST_KNOWN_SEAL, &hash_path()).await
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
/// A seal that a brain before this one left unfinished is finished here.
pub async fn prime_seal_memory(db: &WardsonDbClient) {
    finish(db, &hash_path()).await;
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
    soul_for_turn_at(db, &hash_path()).await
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
/// mismatch, so the third state is a soul or a hash file changed since, or a
/// soul that stands by the mark of its seal (`embra_boot::seal`) and whose
/// hash is not stored yet. The fourth is a database that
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

    #[test]
    fn the_hash_file_is_written_atomically() {
        let dir = temp("write");
        let path = dir.join("soul.sha256");
        write_soul_hash(&path, "abc123").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abc123");
        // A re-seal replaces it, and no temp is left beside it.
        write_soul_hash(&path, "def456").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "def456");
        assert_eq!(names(&dir), vec!["soul.sha256".to_string()]);
        // A missing parent is created.
        let nested = dir.join("state").join("soul.sha256");
        write_soul_hash(&nested, "789").unwrap();
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "789");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_hash_write_leaves_no_temp() {
        // The parent is a file, so no temp can be created in it.
        let dir = temp("fail");
        std::fs::write(dir.join("state"), "a file where the directory should be").unwrap();
        let err = write_soul_hash(&dir.join("state").join("soul.sha256"), "abc").unwrap_err();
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

    fn others_soul() -> serde_json::Value {
        json!({"format": "graph.v1", "name": "Aster", "nodes": [], "edges": []})
    }

    /// A seal whose database has all the time it wants.
    async fn seal(db: &WardsonDbClient, soul: &serde_json::Value, made_at: &mut Option<String>, hash_path: &Path) -> Result<()> {
        seal_soul_at(db, soul, made_at, hash_path, std::time::Duration::from_secs(600)).await
    }

    fn hash_of(soul: &serde_json::Value) -> String {
        compute_soul_hash(soul).unwrap()
    }

    /// What stands on STATE of the seals: the hash, and the lines of the
    /// mark.
    fn on_state(hash_path: &Path) -> (Option<String>, Vec<String>) {
        (std::fs::read_to_string(hash_path).ok(), marked(hash_path).expect("the mark is read"))
    }

    /// Whether a boot goes on from here, as embra-trustd judges it: a soul by
    /// its stored hash or, where none is stored, by its line of the mark, and
    /// no soul where no hash is stored.
    fn a_boot_goes_on(soul: Option<&serde_json::Value>, hash_path: &Path) -> bool {
        let (stored, lines) = on_state(hash_path);
        match (soul.map(|doc| hash_of(&doc["soul"])), stored) {
            (Some(soul), Some(stored)) => stored == soul,
            (Some(soul), None) => lines.contains(&soul),
            (None, stored) => stored.is_none(),
        }
    }

    /// The database answers the soul's write before the kernel has written
    /// it out, and the hash is written with an fsync: a power cut between
    /// the two left a hash without a soul, and a boot that halts. DATA is
    /// written out with the soul in the database and its hash not stored
    /// yet.
    #[tokio::test]
    async fn the_soul_is_written_out_before_its_hash_is_stored() {
        let (_server, mem, db) = MemDb::start().await;
        let dir = scratch("order");
        let hash_path = dir.join("soul.sha256");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let look = {
            let (seen, mem, hash_path) = (seen.clone(), mem.clone(), hash_path.clone());
            move || {
                seen.borrow_mut().push((mem.docs(SOUL).len(), on_state(&hash_path)));
                true
            }
        };
        let _look = crate::durable::AtASync::runs(look);
        let mut made_at = None;
        seal(&db, &soul(), &mut made_at, &hash_path).await.expect("the seal is made");
        assert_eq!(*seen.borrow(), [(1, (None, vec![hash_of(&soul())]))], "once, between the two");
        assert_eq!(on_state(&hash_path), (Some(hash_of(&soul())), vec![]), "the hash is stored, and the mark is gone");
        assert_eq!(mem.docs(SOUL)[0]["soul"], soul());
        assert!(sealed(&db, &hash_path).await);
        seal(&db, &soul(), &mut made_at, &hash_path).await.expect("it is this console's own");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two consoles can import the same graph, one while the other is in the
    /// phases behind its seal, or both at once. One of them is told that the
    /// seal is another's: taken for its own, it wrote the edges of the graph
    /// a second time.
    #[tokio::test]
    async fn a_seal_of_the_same_graph_belongs_to_the_console_that_made_it() {
        let (_server, mem, db) = MemDb::start().await;
        let dir = scratch("same-graph");
        let hash_path = dir.join("soul.sha256");
        let (mut first, mut second) = (None, None);
        seal(&db, &soul(), &mut first, &hash_path).await.expect("the first console's");
        for soul in [soul(), others_soul()] {
            let err = seal(&db, &soul, &mut second, &hash_path).await.unwrap_err();
            assert!(err.is::<SealedElsewhere>(), "{err}");
        }
        assert_eq!(second, None, "nothing was handed over");
        assert_eq!((mem.docs(SOUL).len(), &mem.docs(SOUL)[0]["soul"]), (1, &soul()));
        assert_eq!(on_state(&hash_path), (Some(hash_of(&soul())), vec![]));
        let _ = std::fs::remove_dir_all(&dir);

        // Both have handed it over: the first one's answer is lost, and its
        // soul comes to stand before the second one's, or finds that there.
        for (label, first_stands) in [("both-the-first", true), ("both-the-second", false)] {
            let dir = scratch(label);
            let (_server, database, db) = Database::start(&dir, Does::TakesItLate).await;
            let (mut first, mut second) = (None, None);
            assert!(seal(&db, &soul(), &mut first, &database.hash_path).await.unwrap_err().is::<Unfinished>());
            database.now(if first_stands { Does::TakesTheLateOneFirst } else { Does::Answers });
            let told_second = seal(&db, &soul(), &mut second, &database.hash_path).await;
            database.lands();
            let told_first = seal(&db, &soul(), &mut first, &database.hash_path).await;
            let (its_own, anothers) = if first_stands { (told_first, told_second) } else { (told_second, told_first) };
            assert!(its_own.is_ok() && anothers.unwrap_err().is::<SealedElsewhere>(), "{label}");
            assert_eq!((database.stands().as_deref(), on_state(&database.hash_path)), (Some("Embra"), (Some(hash_of(&soul())), vec![])), "{label}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A database that takes the soul and then says nothing, with its
    /// connections open: the try ends all the same, and the seal goes on once
    /// the database answers.
    #[tokio::test]
    async fn a_database_that_says_nothing_ends_a_try_and_not_the_seal() {
        let dir = scratch("silent");
        let (_server, database, db) = Database::start(&dir, Does::SaysNothing).await;
        let mut made_at = None;
        // (Again where the time was up before the soul was handed over.)
        let err = loop {
            let err = seal_soul_at(&db, &soul(), &mut made_at, &database.hash_path, std::time::Duration::from_secs(1)).await.unwrap_err();
            assert!(err.to_string().ends_with("the database gave no answer within 1 seconds"), "{err}");
            if made_at.is_some() {
                break err;
            }
        };
        assert!(err.is::<Unfinished>(), "{err}");
        database.now(Does::Answers);
        seal(&db, &soul(), &mut made_at, &database.hash_path).await.expect("it stood all the time");
        assert_eq!((database.stands().as_deref(), on_state(&database.hash_path)), (Some("Embra"), (Some(hash_of(&soul())), vec![])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A soul the database refuses leaves its collection empty. That read as
    /// a seal: the console was told "Soul sealed", every turn was refused for
    /// want of the document, and nothing short of wiping DATA led back into
    /// Learning Mode. It is no seal, and the next try makes one.
    #[tokio::test]
    async fn a_seal_that_fails_at_its_document_is_no_seal_and_can_be_tried_again() {
        let (_server, mem, db) = MemDb::start().await;
        let dir = scratch("refused");
        let hash_path = dir.join("soul.sha256");
        mem.fail_writes(SOUL, true);
        let mut made_at = None;
        let err = seal(&db, &soul(), &mut made_at, &hash_path).await.unwrap_err();
        assert!(!err.is::<Unfinished>() && made_at.is_none(), "it is known that no soul stands: {err}");
        assert_eq!(on_state(&hash_path).0, None, "no hash without its soul");
        assert!(mem.has(SOUL) && mem.docs(SOUL).is_empty());
        assert!(!sealed(&db, &hash_path).await, "an empty collection is no soul");
        assert!(matches!(soul_for_turn_at(&db, &hash_path).await, SoulForTurn::Unsealed));
        mem.fail_writes(SOUL, false);

        // Beside a stored hash it is a soul that was lost, and no first boot.
        // Another soul is not put in its place.
        std::fs::write(&hash_path, "0000").unwrap();
        assert!(sealed(&db, &hash_path).await);
        assert!(matches!(soul_for_turn_at(&db, &hash_path).await, SoulForTurn::Refused(_)));
        let err = seal(&db, &soul(), &mut made_at, &hash_path).await.unwrap_err();
        assert!(err.to_string().contains("its soul is gone") && mem.docs(SOUL).is_empty(), "{err}");
        std::fs::remove_file(&hash_path).unwrap();

        seal(&db, &soul(), &mut made_at, &hash_path).await.expect("the next try");
        assert!(sealed(&db, &hash_path).await);
        assert_eq!(on_state(&hash_path), (Some(hash_of(&soul())), vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the database makes of a soul that is handed to it.
    #[derive(Clone, Copy, PartialEq)]
    enum Does {
        Answers,
        /// Takes it, and its answer is lost.
        LosesTheAnswer,
        /// Its answer is lost, and it takes the soul later ([`Database::lands`]).
        TakesItLate,
        /// Takes it and dies: nothing is answered from there on.
        Dies,
        /// Takes the one that is on its way first.
        TakesTheLateOneFirst,
        /// Says no.
        Refuses,
        /// Takes it, and is silent on that connection from there on.
        SaysNothing,
    }

    /// A database of one soul. At every request, before what the request
    /// changes and after it, it asks whether a boot would go on: the power
    /// can go at either.
    #[derive(Clone)]
    struct Database {
        hash_path: std::path::PathBuf,
        does: std::sync::Arc<std::sync::Mutex<Does>>,
        soul: std::sync::Arc<std::sync::Mutex<Option<serde_json::Value>>>,
        on_its_way: std::sync::Arc<std::sync::Mutex<Option<serde_json::Value>>>,
        looks: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl Database {
        async fn start(dir: &Path, does: Does) -> (MockServer, Self, WardsonDbClient) {
            let database = Self {
                hash_path: dir.join("soul.sha256"),
                does: std::sync::Arc::new(std::sync::Mutex::new(does)),
                soul: Default::default(),
                on_its_way: Default::default(),
                looks: Default::default(),
            };
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any()).respond_with(database.clone()).mount(&server).await;
            let db = WardsonDbClient::from_url(&server.uri());
            (server, database, db)
        }

        fn look(&self, soul: &Option<serde_json::Value>) {
            self.looks.lock().unwrap().push(a_boot_goes_on(soul.as_ref(), &self.hash_path));
        }

        fn now(&self, does: Does) {
            *self.does.lock().unwrap() = does;
        }

        /// The soul that was on its way comes to stand, unless one does.
        fn lands(&self) {
            let mut soul = self.soul.lock().unwrap();
            if let Some(late) = self.on_its_way.lock().unwrap().take() {
                soul.get_or_insert(late);
            }
            self.look(&soul);
        }

        /// The name of the soul that stands, after a last look.
        fn stands(&self) -> Option<String> {
            let soul = self.soul.lock().unwrap();
            self.look(&soul);
            let looks = self.looks.lock().unwrap();
            assert!(looks.iter().all(|goes_on| *goes_on), "a boot would have halted: {looks:?}");
            soul.as_ref().map(|doc| doc["soul"]["name"].as_str().unwrap().to_string())
        }
    }

    impl wiremock::Respond for Database {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let mut does = self.does.lock().unwrap();
            let mut soul = self.soul.lock().unwrap();
            self.look(&soul);
            let whole = |doc: serde_json::Value| ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": doc, "meta": {}}));
            match (request.method.as_str(), request.url.path()) {
                _ if *does == Does::Dies && soul.is_some() => ResponseTemplate::new(500),
                ("POST", "/soul.invariant/docs") => {
                    let handed: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    if *does == Does::TakesTheLateOneFirst {
                        *soul = self.on_its_way.lock().unwrap().take();
                        *does = Does::Answers;
                    }
                    if soul.is_some() {
                        return ResponseTemplate::new(409);
                    }
                    if *does == Does::Refuses {
                        return ResponseTemplate::new(500);
                    }
                    match *does {
                        Does::TakesItLate => *self.on_its_way.lock().unwrap() = Some(handed.clone()),
                        _ => *soul = Some(handed.clone()),
                    }
                    self.look(&soul);
                    match *does {
                        Does::Answers => whole(handed),
                        Does::SaysNothing => whole(handed).set_delay(std::time::Duration::from_secs(3600)),
                        _ => ResponseTemplate::new(200).set_body_string("an answer that was cut"),
                    }
                }
                ("GET", "/soul.invariant/docs/soul") => soul.clone().map_or_else(|| ResponseTemplate::new(404), whole),
                ("POST", "/soul.invariant/query") => whole(json!([])),
                _ => ResponseTemplate::new(200),
            }
        }
    }

    /// The next boot halts on a soul without its hash, and an answer that is
    /// lost says nothing of the write behind it. So the hash is on STATE
    /// before the soul is handed over and stays there until it is stored,
    /// whatever the database says meanwhile, or another console does. Taken
    /// off once a look had found no soul, it was missing beside one that came
    /// to stand after the look.
    #[tokio::test]
    async fn no_soul_stands_without_its_hash_or_the_mark_of_it() {
        let whole = |soul: &serde_json::Value| (Some(hash_of(soul)), vec![]);
        for (label, does) in [("answers", Does::Answers), ("loses-the-answer", Does::LosesTheAnswer)] {
            let dir = scratch(label);
            let (_server, database, db) = Database::start(&dir, does).await;
            seal(&db, &soul(), &mut None, &database.hash_path).await.expect(label);
            assert_eq!((database.stands().as_deref(), on_state(&database.hash_path)), (Some("Embra"), whole(&soul())), "{label}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // It dies behind the write: the same seal goes on once it is back.
        let dir = scratch("dies");
        let (_server, database, db) = Database::start(&dir, Does::Dies).await;
        let (mut mine, mut theirs) = (None, None);
        for _ in 0..2 {
            let err = seal(&db, &soul(), &mut mine, &database.hash_path).await.unwrap_err();
            assert!(err.is::<Unfinished>() && err.to_string().starts_with("the database does not say whether it took the soul"), "{err}");
            assert_eq!(on_state(&database.hash_path), (None, vec![hash_of(&soul())]));
        }
        let err = seal(&db, &others_soul(), &mut theirs, &database.hash_path).await.unwrap_err();
        assert!(!err.is::<Unfinished>() && theirs.is_none(), "the other console handed nothing over and has nothing to wait for: {err}");
        database.now(Does::Answers);
        seal(&db, &soul(), &mut mine, &database.hash_path).await.expect("it stood all the time");
        assert_eq!((database.stands().as_deref(), on_state(&database.hash_path)), (Some("Embra"), whole(&soul())));
        let _ = std::fs::remove_dir_all(&dir);

        // It takes the soul after a look that found none, and another
        // console hands its own over in between. One of the two stands, and
        // each console is told which.
        for (label, first) in [("the-late-one-stands", true), ("the-other-one-stands", false)] {
            let dir = scratch(label);
            let (_server, database, db) = Database::start(&dir, Does::TakesItLate).await;
            let (mut mine, mut theirs) = (None, None);
            assert!(seal(&db, &soul(), &mut mine, &database.hash_path).await.unwrap_err().is::<Unfinished>());
            assert_eq!(on_state(&database.hash_path), (None, vec![hash_of(&soul())]), "{label}");
            database.now(if first { Does::TakesTheLateOneFirst } else { Does::Answers });
            let other = seal(&db, &others_soul(), &mut theirs, &database.hash_path).await;
            database.lands();
            let own = seal(&db, &soul(), &mut mine, &database.hash_path).await;
            let (stands, told) = if first { (soul(), (other, own)) } else { (others_soul(), (own, other)) };
            assert!(told.0.unwrap_err().is::<SealedElsewhere>() && told.1.is_ok(), "{label}");
            assert_eq!((database.stands().as_deref(), on_state(&database.hash_path)), (stands["name"].as_str(), whole(&stands)), "{label}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // A try that is refused says nothing of the one before it, whose
        // soul comes to stand after both.
        let dir = scratch("refused-behind-a-late-one");
        let (_server, database, db) = Database::start(&dir, Does::TakesItLate).await;
        let mut mine = None;
        for does in [Does::Refuses, Does::Answers] {
            assert!(seal(&db, &soul(), &mut mine, &database.hash_path).await.unwrap_err().is::<Unfinished>());
            database.now(does);
        }
        database.lands();
        seal(&db, &soul(), &mut mine, &database.hash_path).await.expect("it is this console's own");
        assert_eq!((database.stands().as_deref(), on_state(&database.hash_path)), (Some("Embra"), whole(&soul())));
        let _ = std::fs::remove_dir_all(&dir);

        // Nor is it handed over where STATE does not take the hash.
        let dir = scratch("no-room");
        let (_server, database, db) = Database::start(&dir, Does::Answers).await;
        let in_the_way = embra_boot::whole::beside(&mark_of(&database.hash_path));
        std::fs::create_dir_all(&in_the_way).unwrap();
        let mut made_at = None;
        let err = seal(&db, &soul(), &mut made_at, &database.hash_path).await.unwrap_err();
        assert!(err.to_string().starts_with("Failed to write soul hash to STATE") && made_at.is_none(), "{err}");
        assert_eq!(database.stands(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A soul that stands by its mark is sealed: a hash that cannot be stored
    /// holds up neither its console nor a boot, and is stored at a later
    /// look, of Learning Mode or of the brain's next start. A soul that no
    /// seal handed over gets none.
    #[tokio::test]
    async fn a_hash_that_cannot_be_stored_holds_up_no_seal() {
        let (_server, mem, db) = MemDb::start().await;
        let seals = tests_support::SealsIn::a_scratch("later");
        let hash_path = seals.0.join("soul.sha256");
        let in_the_way = embra_boot::whole::beside(&hash_path);
        for label in ["DATA is not written out", "STATE does not take it"] {
            mem.clear(SOUL);
            let _ = std::fs::remove_file(&hash_path);
            let failing = (label.starts_with("DATA")).then(|| crate::durable::AtASync::runs(|| false));
            if failing.is_none() {
                std::fs::create_dir_all(&in_the_way).unwrap();
            }
            seal(&db, &soul(), &mut None, &hash_path).await.expect(label);
            assert_eq!(on_state(&hash_path), (None, vec![hash_of(&soul())]), "{label}");
            assert!(a_boot_goes_on(mem.docs(SOUL).first(), &hash_path) && sealed(&db, &hash_path).await, "{label}");
            drop(failing);
            let _ = std::fs::remove_dir(&in_the_way);
            if label.starts_with("DATA") {
                assert!(a_seal_stands(&db).await.unwrap());
            } else {
                prime_seal_memory(&db).await;
            }
            assert_eq!(on_state(&hash_path), (Some(hash_of(&soul())), vec![]), "{label}");
        }

        // A mark whose soul is not there stays: it can still be on its way.
        std::fs::remove_file(&hash_path).unwrap();
        mem.clear(SOUL);
        std::fs::write(mark_of(&hash_path), hash_of(&soul())).unwrap();
        finish(&db, &hash_path).await;
        assert_eq!(on_state(&hash_path), (None, vec![hash_of(&soul())]));
        mem.put(SOUL, json!({"_id": "soul", "soul": {"name": "somebody else's"}}));
        finish(&db, &hash_path).await;
        assert_eq!(on_state(&hash_path), (None, vec![hash_of(&soul())]), "the next boot halts on that one");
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
