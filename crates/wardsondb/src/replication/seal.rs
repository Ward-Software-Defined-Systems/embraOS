//! Freezing a replicated collection, sealing it, and giving it a new
//! stream.
//!
//! **Frozen**, a collection takes no write of this database's own. It
//! still takes what other replicas hold, and tells them as held what it
//! held when it was frozen and nothing it took since: whoever counts the
//! replicas that hold a change counts, of a frozen one, only what it can
//! no longer lose a claim to. So a set of frozen replicas can be asked
//! what they hold, and the answer does not move while they are asked.
//!
//! **Sealed**, it takes no change any more. A seal names, for each stream,
//! its last change that belongs to the sealed collection. A replica that
//! is given a seal takes from then on only the changes the seal names,
//! and seals when it holds the last of them; what it holds past the seal
//! is taken back out of its documents, newest first, and set aside where
//! it can be read (`discarded`): never dropped. Replicas that sealed with
//! one seal hold the same changes, and say so with one digest.

use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::sync::Arc;

use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::backend::StorageBackend;
use crate::engine::storage::Storage;
use crate::error::AppError;

use super::change::{
    Change, Hash, JournalId, KEY_LEN, Op, Origin, StreamKey, Version, write_canonical,
};
use super::journal::{self, Offered, version_of_doc};
use super::{
    Admit, Frozen, Head, Replicated, STREAMS_MAX, State, Status, StreamHead, hex, internal,
};

/// What the digest begins with.
const DOMAIN: &[u8] = b"wardsondb.seal.v1\0";
/// The longest label a freeze is known by.
pub(crate) const LABEL_MAX: usize = 256;
/// The largest statement of a seal, in bytes as JSON. Each peer's is shown
/// with this database's own state.
pub(crate) const STATEMENT_MAX: usize = 4 * 1024 * 1024;
/// The longest time of a seal, as a peer says it (RFC 3339).
pub(super) const SEALED_AT_MAX: usize = 64;
/// How much of what other replicas wrote past a seal is set aside in one
/// batch: so many changes, and so many bytes as they are journaled.
pub(super) const ASIDE_CHANGES: usize = 1_000;
const ASIDE_BYTES: usize = 16 * 1024 * 1024;

/// Why a text is no label of a freeze, when it is none.
pub(crate) fn label_fault(label: &str) -> Option<&'static str> {
    if label.len() > LABEL_MAX {
        return Some("it is over 256 bytes");
    }
    if label.chars().any(char::is_control) {
        return Some("it holds a control character");
    }
    None
}
/// How often a seal looks again at a journal that moved under it.
const SEAL_LOOKS: usize = 8;

/// A stream's last change that is in a sealed collection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedHead {
    pub oseq: u64,
    pub hash: Hash,
}

/// A collection's seal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Seal {
    /// Each stream's last change that is in the sealed collection. A
    /// stream that is not named has none in it.
    pub heads: BTreeMap<Origin, SealedHead>,
    /// What its maker says of the seal: any JSON, carried as it is.
    pub statement: Value,
    /// One hash over the collection's name, the heads and the statement:
    /// two replicas that show the same digest sealed the same changes.
    pub digest: Hash,
    /// When this replica sealed: its own, and under no digest. Empty while
    /// the seal waits for its changes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sealed_at: String,
}

/// The digest of a seal of `collection` with these heads and this
/// statement.
pub fn digest_of(
    collection: &str,
    heads: &BTreeMap<Origin, SealedHead>,
    statement: &Value,
) -> Hash {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(DOMAIN);
    ctx.update(&(collection.len() as u32).to_be_bytes());
    ctx.update(collection.as_bytes());
    ctx.update(&(heads.len() as u32).to_be_bytes());
    // A `BTreeMap` walks its keys in their order: the streams' names, by
    // their bytes.
    for (origin, head) in heads {
        ctx.update(&origin.0);
        ctx.update(&head.oseq.to_be_bytes());
        ctx.update(&head.hash.0);
    }
    let mut canonical = Vec::new();
    write_canonical(statement, &mut canonical);
    ctx.update(&(canonical.len() as u64).to_be_bytes());
    ctx.update(&canonical);
    let mut hash = [0u8; KEY_LEN];
    hash.copy_from_slice(ctx.finish().as_ref());
    Hash(hash)
}

fn discard_key(lseq: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(b'd');
    key.extend_from_slice(&lseq.to_be_bytes());
    key
}

/// Each stream's head as the journal's state has it, in the streams'
/// order.
fn heads_of(state: &State) -> Vec<StreamHead> {
    let mut streams: Vec<StreamHead> = state
        .heads
        .iter()
        .filter(|(_, head)| head.oseq > 0)
        .map(|(origin, head)| StreamHead {
            origin: *origin,
            oseq: head.oseq,
            hash: head.hash,
        })
        .collect();
    streams.sort_by_key(|stream| stream.origin);
    streams
}

/// What a document id is at, while a seal takes changes back out.
enum Local {
    Doc(Value),
    Deleted(Version),
    Absent,
}

impl Local {
    fn version(&self) -> Option<Version> {
        match self {
            Local::Doc(doc) => version_of_doc(doc),
            Local::Deleted(version) => Some(*version),
            Local::Absent => None,
        }
    }
}

enum Effect {
    Insert(String, Value),
    Update(String, Value, Value),
    Delete(String, Value),
}

impl Storage {
    /// Freeze the collection under `label`: it takes no write of this
    /// database's own from here on, and tells other replicas as held what
    /// it holds now. A frozen collection is frozen after a restart too.
    /// Frozen under the same label already, it is as it was; under
    /// another, it is frozen anew, at what it holds now. A collection that
    /// waits for its seal, or is sealed, stays as it is.
    pub fn freeze_replication(&self, collection: &str, label: &str) -> Result<Status, AppError> {
        self.check_not_poisoned()?;
        if label_fault(label).is_some() {
            return Err(AppError::InvalidReplication(format!(
                "a freeze's label is {LABEL_MAX} bytes at most, without a control character"
            )));
        }
        let replicated = self.replicated(collection)?;
        {
            let _write = self.write_into(collection, Some(&replicated))?;
            // Under the journal's lock: a write that holds it commits
            // before the collection is frozen, and none begins after.
            let mut state = replicated.state.lock();
            let so_already = state
                .frozen
                .as_ref()
                .is_some_and(|frozen| frozen.label == label);
            if state.sealed.is_none() && state.sealing.is_none() && !so_already {
                let frozen = Frozen {
                    label: label.to_string(),
                    at: chrono::Utc::now().to_rfc3339(),
                    streams: heads_of(&state),
                };
                let mut batch = self.write_batch();
                self.stage_stored(&mut batch, &replicated, &state, |stored| {
                    stored.frozen = Some(frozen.clone())
                })?;
                self.commit_batch(batch)?;
                // On the disk before a reader is told: the heads it is
                // told are heads this replica cannot lose.
                self.sync()?;
                state.frozen = Some(frozen);
                replicated.settle_all(&state);
            }
        }
        self.replication_status(collection)
    }

    /// Thaw a frozen collection: it is written again, and a seal it waited
    /// for is forgotten. A sealed collection is not thawed. Where a stop cut
    /// that seal short, what others wrote past it is partly set aside: it is
    /// read again, but for a stream with two histories, which is followed no
    /// further than it is held then, and it stays among what was set aside.
    pub fn thaw_replication(&self, collection: &str) -> Result<Status, AppError> {
        self.check_not_poisoned()?;
        let replicated = self.replicated(collection)?;
        {
            let _write = self.write_into(collection, Some(&replicated))?;
            let mut state = replicated.state.lock();
            if state.sealed.is_some() {
                return Err(AppError::CollectionSealed(collection.to_string()));
            }
            if state.frozen.is_some() || state.sealing.is_some() {
                let mut batch = self.write_batch();
                self.stage_stored(&mut batch, &replicated, &state, |stored| {
                    stored.frozen = None;
                    stored.sealing = None;
                })?;
                // What lay outside the seal was passed by in every journal
                // that was read while it waited.
                if state.sealing.is_some() {
                    self.stage_no_pulls(&mut batch, &replicated)?;
                }
                self.commit_batch(batch)?;
                self.sync()?;
                state.frozen = None;
                state.sealing = None;
                replicated.settle_all(&state);
            }
        }
        self.replication_status(collection)
    }

    /// Give this replica a new stream of the collection, and its journal a
    /// new id: its changes from here on are numbered from 1 under a new
    /// key, and every reader reads its journal from the start. For a
    /// database whose directory was brought back from a copy, before it
    /// writes: other replicas may hold its old stream further than the
    /// copy does, and a change written again under an old number would be
    /// a second history of that stream. The old stream stays admitted.
    pub fn rotate_replication(&self, collection: &str) -> Result<Status, AppError> {
        self.check_not_poisoned()?;
        let replicated = self.replicated(collection)?;
        {
            let _write = self.write_into(collection, Some(&replicated))?;
            let mut state = replicated.state.lock();
            if state.sealed.is_some() {
                return Err(AppError::CollectionSealed(collection.to_string()));
            }
            if state.sealing.is_some() {
                return Err(AppError::CollectionFrozen(format!(
                    "{collection}: it waits for its seal"
                )));
            }
            let key = StreamKey::generate().map_err(internal)?;
            let journal_id = JournalId::random().map_err(internal)?;
            let mut admit = state.admit.clone();
            if let Admit::Listed(origins) = &mut admit {
                origins.insert(replicated.origin());
            }
            let mut batch = self.write_batch();
            self.stage_stored(&mut batch, &replicated, &state, |stored| {
                stored.key = hex(key.to_stored());
                stored.journal_id = journal_id;
                stored.admit = admit.clone();
            })?;
            self.commit_batch(batch)?;
            self.sync()?;
            *replicated.key.write() = Arc::new(key);
            state.journal_id = journal_id;
            state.admit = admit;
            replicated.note_moved();
        }
        self.replication_status(collection)
    }

    /// The journaled change of `origin` under `oseq`.
    fn change_at(
        &self,
        replicated: &Replicated,
        origin: &Origin,
        oseq: u64,
    ) -> Result<Change, AppError> {
        let place = self
            .engine
            .get(&replicated.partition, &journal::stream_key(origin, oseq))?
            .and_then(|place| place.get(..8).and_then(|lseq| lseq.try_into().ok()))
            .map(u64::from_be_bytes)
            .ok_or_else(|| internal("a version names a change the journal does not hold"))?;
        let bytes = self
            .engine
            .get(&replicated.partition, &journal::journal_key(place))?
            .ok_or_else(|| internal("a stream names a place the journal does not hold"))?;
        serde_json::from_slice(&bytes).map_err(internal)
    }

    /// Seal the collection at `heads`, with `statement`. A replica that
    /// holds every stream as far as the seal names it is sealed when this
    /// returns: what it holds past the heads is taken back out of the
    /// documents, newest first, and set aside. One that holds less is
    /// frozen and waits (`sealing` in its status): it takes from then on
    /// only the changes the seal names, and the apply that brings the
    /// last of them seals it. A seal that names another change of a
    /// stream than the one held here is refused, and so is any seal of a
    /// collection that is sealed with another one.
    pub fn seal_replication(
        &self,
        collection: &str,
        heads: BTreeMap<Origin, SealedHead>,
        statement: Value,
    ) -> Result<Status, AppError> {
        self.check_not_poisoned()?;
        if heads.values().any(|head| head.oseq == 0) {
            return Err(AppError::InvalidReplication(
                "a seal names each stream's last change: its number is 1 or more".to_string(),
            ));
        }
        if serde_json::to_vec(&statement)?.len() > STATEMENT_MAX {
            return Err(AppError::InvalidReplication(format!(
                "a seal's statement is {STATEMENT_MAX} bytes at most"
            )));
        }
        let replicated = self.replicated(collection)?;
        let digest = digest_of(collection, &heads, &statement);
        {
            let _write = self.write_into(collection, Some(&replicated))?;
            let mut state = replicated.state.lock();
            if let Some(with_this) = state.sealed.as_ref().map(|sealed| sealed.digest == digest) {
                drop(state);
                return if with_this {
                    self.replication_status(collection)
                } else {
                    Err(AppError::CollectionSealed(format!(
                        "{collection}, with another seal"
                    )))
                };
            }
            for (origin, head) in &heads {
                if let Some(hash) = replicated.hash_taken(self, origin, head.oseq)?
                    && hash != head.hash
                {
                    return Err(AppError::InvalidReplication(format!(
                        "the seal names another change {} of stream {} than this replica holds",
                        head.oseq,
                        origin.to_hex()
                    )));
                }
            }
            let waits_so = state
                .sealing
                .as_ref()
                .is_some_and(|waiting| waiting.digest == digest);
            if !waits_so {
                let seal = Seal {
                    heads,
                    statement,
                    digest,
                    sealed_at: String::new(),
                };
                // Frozen from here on, whatever it was: what lies past the
                // heads is then the same at every look.
                let frozen = state.frozen.clone().unwrap_or_else(|| Frozen {
                    label: String::new(),
                    at: chrono::Utc::now().to_rfc3339(),
                    streams: heads_of(&state),
                });
                let mut batch = self.write_batch();
                self.stage_stored(&mut batch, &replicated, &state, |stored| {
                    stored.frozen = Some(frozen.clone());
                    stored.sealing = Some(seal.clone());
                })?;
                // Another seal waited: what lay outside it and is named
                // by this one was passed by. So was a stream there was no
                // place for.
                if state.sealing.is_some() || state.heads.len() >= STREAMS_MAX {
                    self.stage_no_pulls(&mut batch, &replicated)?;
                }
                self.commit_batch(batch)?;
                self.sync()?;
                state.frozen = Some(frozen);
                state.sealing = Some(seal);
                replicated.settle_all(&state);
            }
        }
        self.complete_seal(collection)?;
        self.replication_status(collection)
    }

    /// Whether this replica holds every stream as far as `heads` names it.
    fn holds(
        &self,
        replicated: &Replicated,
        heads: &BTreeMap<Origin, SealedHead>,
    ) -> Result<bool, AppError> {
        for (origin, head) in heads {
            if replicated.hash_taken(self, origin, head.oseq)? != Some(head.hash) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The seal that waits and what lies past it, when the replica holds
    /// every change the seal names.
    fn seal_that_is_due(
        &self,
        replicated: &Replicated,
    ) -> Result<Option<(Seal, Vec<Offered>)>, AppError> {
        let state = replicated.state.lock();
        let Some(seal) = state.sealing.clone() else {
            return Ok(None);
        };
        if !self.holds(replicated, &seal.heads)? {
            return Ok(None);
        }
        let past = self.past_the_heads(replicated, &seal.heads)?;
        Ok(Some((seal, past)))
    }

    /// Take up each seal a stop cut short: the changes it names may all be
    /// here, and no peer there to bring one that completes it.
    pub fn complete_waiting_seals(&self) {
        for collection in self.replication.names() {
            let waits = self
                .replication
                .get(&collection)
                .is_some_and(|replicated| replicated.state.lock().sealing.is_some());
            if waits && let Err(e) = self.complete_seal(&collection) {
                tracing::warn!(collection, error = %e, "A seal that waits could not be completed");
            }
        }
    }

    /// Seal the collection with the seal it waits for, if it holds every
    /// change that seal names: when it sealed, in how many pieces what
    /// others wrote past the seal was set aside before.
    pub(crate) fn complete_seal(&self, collection: &str) -> Result<Option<usize>, AppError> {
        let replicated = self.replicated(collection)?;
        let _alone = replicated.completing.lock();
        let pieces = if replicated.append_only {
            self.set_aside_the_others(&replicated)?
        } else {
            0
        };
        let docs_partition = self.get_docs_partition(collection)?;
        for _ in 0..SEAL_LOOKS {
            // What lies past the heads is read first, for its documents'
            // shards: they are taken before the journal's lock, as every
            // write takes them.
            let Some((seal, past)) = self.seal_that_is_due(&replicated)? else {
                return Ok(None);
            };
            let shards =
                self.lock_documents(collection, past.iter().map(|one| one.change.id.as_str()));
            let write = self.write_into(collection, Some(&replicated))?;
            let mut writer = replicated.write();
            // An apply, or a thaw and a seal, may have come between the two
            // looks.
            let places =
                |changes: &[Offered]| -> Vec<u64> { changes.iter().map(|one| one.lseq).collect() };
            let as_it_was = writer.state.sealing.as_ref() == Some(&seal)
                && places(&self.past_the_heads(&replicated, &seal.heads)?) == places(&past);
            if !as_it_was {
                drop(writer);
                drop(write);
                drop(shards);
                continue;
            }

            let mut batch = self.write_batch();
            let mut locals: HashMap<&str, Local> = HashMap::new();
            let mut effects: Vec<Effect> = Vec::new();
            let mut conflicts_gone = 0u64;
            // Newest first: a change is taken back out of a document that
            // is at the version it gave it.
            for one in past.iter().rev() {
                let change = &one.change;
                let id = change.id.as_str();
                let local = match locals.remove(id) {
                    Some(local) => local,
                    None => match self.engine.get(&docs_partition, id.as_bytes())? {
                        Some(bytes) => Local::Doc(serde_json::from_slice(&bytes)?),
                        None => match replicated.tomb(self, id)? {
                            Some(version) => Local::Deleted(version),
                            None => Local::Absent,
                        },
                    },
                };
                let local = if local.version() == Some(change.version()) {
                    // The document goes back to what the change was
                    // written over.
                    let before = match change.base {
                        None => None,
                        Some(base) => Some(self.change_at(&replicated, &base.origin, base.oseq)?),
                    };
                    match (local, before) {
                        (Local::Doc(doc), None) => {
                            self.index_manager.remove_index_entries_from_batch(
                                &mut batch, collection, id, &doc,
                            )?;
                            batch.remove(&docs_partition, id.as_bytes())?;
                            effects.push(Effect::Delete(id.to_string(), doc));
                            Local::Absent
                        }
                        (local, Some(before)) => match (before.op, before.doc) {
                            (Op::Put, Some(earlier)) => {
                                match &local {
                                    Local::Doc(doc) => {
                                        self.index_manager.remove_index_entries_from_batch(
                                            &mut batch, collection, id, doc,
                                        )?;
                                    }
                                    _ => writer.stage_no_tomb(&mut batch, id)?,
                                }
                                batch.insert(
                                    &docs_partition,
                                    id.as_bytes(),
                                    &serde_json::to_vec(&earlier)?,
                                )?;
                                self.index_manager.add_index_entries_to_batch(
                                    &mut batch, collection, id, &earlier,
                                )?;
                                effects.push(match local {
                                    Local::Doc(doc) => {
                                        Effect::Update(id.to_string(), doc, earlier.clone())
                                    }
                                    _ => Effect::Insert(id.to_string(), earlier.clone()),
                                });
                                Local::Doc(earlier)
                            }
                            (_, _) => {
                                // It was written over a deletion.
                                if let Local::Doc(doc) = local {
                                    self.index_manager.remove_index_entries_from_batch(
                                        &mut batch, collection, id, &doc,
                                    )?;
                                    batch.remove(&docs_partition, id.as_bytes())?;
                                    effects.push(Effect::Delete(id.to_string(), doc));
                                }
                                let version = Version {
                                    origin: before.origin,
                                    oseq: before.oseq,
                                };
                                writer.stage_tomb(&mut batch, id, &version)?;
                                Local::Deleted(version)
                            }
                        },
                        // A deletion that was written over nothing is no
                        // change an origin makes; its record goes, and the
                        // id is free.
                        (_, None) => {
                            writer.stage_no_tomb(&mut batch, id)?;
                            Local::Absent
                        }
                    }
                } else {
                    // It was journaled and never applied: its record goes
                    // with it.
                    let key = journal::conflict_key(one.lseq);
                    if self.engine.get(&replicated.partition, &key)?.is_some() {
                        batch.remove(&replicated.partition, &key)?;
                        conflicts_gone += 1;
                    }
                    local
                };
                locals.insert(id, local);
                batch.remove(&replicated.partition, &journal::journal_key(one.lseq))?;
                batch.remove(
                    &replicated.partition,
                    &journal::stream_key(&change.origin, change.oseq),
                )?;
                batch.insert(
                    &replicated.partition,
                    &discard_key(one.lseq),
                    &serde_json::to_vec(change)?,
                )?;
            }

            // Each stream's head is the seal's from here on; a stream the
            // seal does not name has no change in the collection.
            let mut heads_now: HashMap<Origin, Option<Head>> = HashMap::new();
            for one in &past {
                let origin = one.change.origin;
                let fork = writer.head(&origin).fork;
                let head = seal.heads.get(&origin).map(|sealed| Head {
                    oseq: sealed.oseq,
                    hash: sealed.hash,
                    fork,
                });
                match &head {
                    Some(head) => batch.insert(
                        &replicated.partition,
                        &journal::mark_key(&origin),
                        &serde_json::to_vec(head)?,
                    )?,
                    None => batch.remove(&replicated.partition, &journal::mark_key(&origin))?,
                }
                heads_now.insert(origin, head);
            }

            let sealed = Seal {
                sealed_at: chrono::Utc::now().to_rfc3339(),
                ..seal
            };
            self.stage_stored(&mut batch, &replicated, &writer.state, |stored| {
                stored.sealing = None;
                stored.sealed = Some(sealed.clone());
            })?;
            self.commit_batch(batch)?;
            // On the disk before a reader is shown the seal.
            self.sync()?;
            for (origin, head) in heads_now {
                match head {
                    Some(head) => writer.state.heads.insert(origin, head),
                    None => writer.state.heads.remove(&origin),
                };
            }
            writer.state.conflicts -= conflicts_gone.min(writer.state.conflicts);
            writer.state.discarded += past.len() as u64;
            writer.state.sealing = None;
            writer.state.sealed = Some(sealed);
            replicated.settle_all(&writer.state);
            drop(writer);

            let mut delta = 0i64;
            for effect in &effects {
                match effect {
                    Effect::Insert(id, doc) => {
                        delta += 1;
                        self.scan_accelerator.on_insert(collection, id, doc);
                    }
                    Effect::Update(id, old, doc) => {
                        self.scan_accelerator.on_update(collection, id, old, doc)
                    }
                    Effect::Delete(id, old) => {
                        delta -= 1;
                        self.scan_accelerator.on_delete(collection, id, old);
                    }
                }
            }
            if delta != 0 {
                self.doc_counts.increment(collection, delta);
            }
            drop(write);
            drop(shards);
            return Ok(Some(pieces));
        }
        Err(internal(
            "the journal moved at every look while its collection was sealed",
        ))
    }

    /// Set aside what other replicas wrote past the seal that waits, once
    /// the replica holds every change the seal names: the newest first, in
    /// pieces that are each a batch of their own. What others wrote has no
    /// bound, and one batch held all of it in memory.
    ///
    /// In an append-only collection no change lies over another, so none is
    /// in the way of a document that stays. A stop between two pieces
    /// leaves a collection that waits for its seal, with streams that end
    /// earlier. This replica's own changes past the seal are not among
    /// them: they go with the seal itself, and a thaw that comes before it
    /// finds this replica's stream whole. How many pieces there were.
    pub(super) fn set_aside_the_others(&self, replicated: &Replicated) -> Result<usize, AppError> {
        let collection = replicated.name.as_str();
        let docs_partition = self.get_docs_partition(collection)?;
        let own = replicated.key.read().origin();
        let mut below = u64::MAX;
        let mut pieces = 0;
        loop {
            let seal = {
                let state = replicated.state.lock();
                match &state.sealing {
                    Some(seal) if self.holds(replicated, &seal.heads)? => seal.clone(),
                    _ => return Ok(pieces),
                }
            };
            let piece = self.newest_past(replicated, &seal.heads, &own, below)?;
            let Some(last) = piece.last() else {
                return Ok(pieces);
            };
            below = last.lseq;

            let ids = piece.iter().map(|one| one.change.id.as_str());
            let shards = self.lock_documents(collection, ids);
            let write = self.write_into(collection, Some(replicated))?;
            let mut writer = replicated.write();
            // A thaw may have come between, or another seal: the next look
            // says what is to be done.
            if writer.state.sealing.as_ref() != Some(&seal) {
                return Ok(pieces);
            }
            let mut batch = self.write_batch();
            let mut heads_now: HashMap<Origin, Option<Head>> = HashMap::new();
            let mut gone: Vec<(&str, Value)> = Vec::new();
            let mut conflicts_gone = 0u64;
            for one in &piece {
                let (change, id) = (&one.change, one.change.id.as_str());
                let held = match self.engine.get(&docs_partition, id.as_bytes())? {
                    Some(bytes) => Some(serde_json::from_slice::<Value>(&bytes)?)
                        .filter(|doc| journal::version_of_doc(doc) == Some(change.version())),
                    None => None,
                };
                match held {
                    Some(doc) => {
                        self.index_manager
                            .remove_index_entries_from_batch(&mut batch, collection, id, &doc)?;
                        batch.remove(&docs_partition, id.as_bytes())?;
                        gone.push((id, doc));
                    }
                    // It was journaled and never applied: its record goes
                    // with it.
                    None => {
                        let key = journal::conflict_key(one.lseq);
                        if self.engine.get(&replicated.partition, &key)?.is_some() {
                            batch.remove(&replicated.partition, &key)?;
                            conflicts_gone += 1;
                        }
                    }
                }
                batch.remove(&replicated.partition, &journal::journal_key(one.lseq))?;
                let place = journal::stream_key(&change.origin, change.oseq);
                batch.remove(&replicated.partition, &place)?;
                batch.insert(
                    &replicated.partition,
                    &discard_key(one.lseq),
                    &serde_json::to_vec(change)?,
                )?;
                // Newest first: the stream ends at the change before the
                // last of its own this piece holds.
                let head = (change.oseq > 1).then(|| Head {
                    oseq: change.oseq - 1,
                    hash: change.prev,
                    fork: writer.head(&change.origin).fork,
                });
                heads_now.insert(change.origin, head);
            }
            for (origin, head) in &heads_now {
                let mark = journal::mark_key(origin);
                match head {
                    Some(head) => {
                        batch.insert(&replicated.partition, &mark, &serde_json::to_vec(head)?)?
                    }
                    None => batch.remove(&replicated.partition, &mark)?,
                }
            }
            self.commit_batch(batch)?;
            for (origin, head) in heads_now {
                match head {
                    Some(head) => writer.state.heads.insert(origin, head),
                    None => writer.state.heads.remove(&origin),
                };
            }
            writer.state.conflicts -= conflicts_gone.min(writer.state.conflicts);
            writer.state.discarded += piece.len() as u64;
            pieces += 1;
            drop(writer);

            for (id, doc) in &gone {
                self.scan_accelerator.on_delete(collection, id, doc);
            }
            if !gone.is_empty() {
                self.doc_counts.increment(collection, -(gone.len() as i64));
            }
            drop(write);
            drop(shards);
        }
    }

    /// The newest of the journal's changes below place `below` that lie
    /// past `heads` and are not `own`'s: one at the least while there is
    /// one, [`ASIDE_CHANGES`] and about [`ASIDE_BYTES`] at the most.
    pub(super) fn newest_past(
        &self,
        replicated: &Replicated,
        heads: &BTreeMap<Origin, SealedHead>,
        own: &Origin,
        below: u64,
    ) -> Result<Vec<Offered>, AppError> {
        let mut piece = Vec::new();
        let mut bytes = 0usize;
        let mut fault = false;
        let end = journal::journal_key(below);
        self.engine
            .scan_range_rev(&replicated.partition, b"j", &end, &mut |key, value| {
                let lseq: Option<[u8; 8]> = key.get(1..).and_then(|lseq| lseq.try_into().ok());
                let (Some(lseq), Ok(change)) = (lseq, serde_json::from_slice::<Change>(value))
                else {
                    fault = true;
                    return ControlFlow::Break(());
                };
                let stays = heads
                    .get(&change.origin)
                    .is_some_and(|head| change.oseq <= head.oseq);
                if stays || change.origin == *own {
                    return ControlFlow::Continue(());
                }
                bytes += value.len();
                let lseq = u64::from_be_bytes(lseq);
                piece.push(Offered { lseq, change });
                if piece.len() >= ASIDE_CHANGES || bytes >= ASIDE_BYTES {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })?;
        if fault {
            return Err(internal("a journaled change does not read"));
        }
        Ok(piece)
    }

    /// The journal's changes that lie past `heads`, in the journal's order.
    fn past_the_heads(
        &self,
        replicated: &Replicated,
        heads: &BTreeMap<Origin, SealedHead>,
    ) -> Result<Vec<Offered>, AppError> {
        let mut past = Vec::new();
        let mut fault = false;
        self.engine
            .scan_prefix(&replicated.partition, b"j", &mut |key, value| {
                let lseq: Option<[u8; 8]> = key.get(1..).and_then(|lseq| lseq.try_into().ok());
                match (lseq, serde_json::from_slice::<Change>(value)) {
                    (Some(lseq), Ok(change)) => {
                        let within = heads
                            .get(&change.origin)
                            .is_some_and(|head| change.oseq <= head.oseq);
                        if !within {
                            past.push(Offered {
                                lseq: u64::from_be_bytes(lseq),
                                change,
                            });
                        }
                        ControlFlow::Continue(())
                    }
                    _ => {
                        fault = true;
                        ControlFlow::Break(())
                    }
                }
            })?;
        if fault {
            return Err(internal("a journaled change does not read"));
        }
        Ok(past)
    }

    /// The changes a seal set aside, in the order they were journaled.
    pub fn replication_discarded(&self, collection: &str) -> Result<Vec<Offered>, AppError> {
        let replicated = self.replicated(collection)?;
        let mut discarded = Vec::new();
        let mut fault = false;
        self.engine
            .scan_prefix(&replicated.partition, b"d", &mut |key, value| {
                let lseq: Option<[u8; 8]> = key.get(1..).and_then(|lseq| lseq.try_into().ok());
                match (lseq, serde_json::from_slice::<Change>(value)) {
                    (Some(lseq), Ok(change)) => {
                        discarded.push(Offered {
                            lseq: u64::from_be_bytes(lseq),
                            change,
                        });
                        ControlFlow::Continue(())
                    }
                    _ => {
                        fault = true;
                        ControlFlow::Break(())
                    }
                }
            })?;
        if fault {
            return Err(internal("a change that was set aside does not read"));
        }
        Ok(discarded)
    }
}
