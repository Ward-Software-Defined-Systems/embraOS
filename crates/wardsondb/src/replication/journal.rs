//! A replicated collection's journal: what a write stages beside its
//! document, and what the feed reads back.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::atomic::Ordering;

use parking_lot::MutexGuard;
use serde::Serialize;
use serde_json::Value;

use crate::engine::backend::{PartitionId, StorageBackend, WriteBatchWrapper};
use crate::engine::storage::Storage;
use crate::error::AppError;

use super::change::{Change, Draft, Hash, JOURNAL_ID_LEN, JournalId, KEY_LEN, Op, Origin, Version};
use super::{
    Admit, Conflict, Fork, Head, PullStatus, Replicated, STREAMS_MAX, State, StreamHead, id_scope,
    internal,
};

/// The largest document, as `engine::document` bounds it.
const MAX_DOCUMENT_SIZE: usize = 16 * 1024 * 1024;
/// The most changes one page of the feed holds, and the most bytes of them.
pub const PAGE_CHANGES: usize = 1_000;
pub const PAGE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn partition_name(collection: &str) -> String {
    format!("{collection}#repl")
}

pub(crate) fn journal_key(lseq: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(b'j');
    key.extend_from_slice(&lseq.to_be_bytes());
    key
}

pub(crate) fn stream_key(origin: &Origin, oseq: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + KEY_LEN + 8);
    key.push(b's');
    key.extend_from_slice(&origin.0);
    key.extend_from_slice(&oseq.to_be_bytes());
    key
}

pub(crate) fn mark_key(origin: &Origin) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + KEY_LEN);
    key.push(b'm');
    key.extend_from_slice(&origin.0);
    key
}

pub(crate) fn tomb_key(id: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + id.len());
    key.push(b't');
    key.extend_from_slice(id.as_bytes());
    key
}

pub(crate) fn conflict_key(lseq: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(b'c');
    key.extend_from_slice(&lseq.to_be_bytes());
    key
}

pub(crate) fn pull_key(source: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + source.len());
    key.push(b'p');
    key.extend_from_slice(source.as_bytes());
    key
}

fn u64_of(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.try_into().ok()?))
}

fn version_bytes(version: &Version) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(KEY_LEN + 8);
    bytes.extend_from_slice(&version.origin.0);
    bytes.extend_from_slice(&version.oseq.to_be_bytes());
    bytes
}

fn version_of_bytes(bytes: &[u8]) -> Option<Version> {
    if bytes.len() != KEY_LEN + 8 {
        return None;
    }
    let mut origin = [0u8; KEY_LEN];
    origin.copy_from_slice(&bytes[..KEY_LEN]);
    Some(Version {
        origin: Origin(origin),
        oseq: u64_of(&bytes[KEY_LEN..])?,
    })
}

/// The journal's state as the partition holds it.
pub(crate) fn read_state(
    storage: &Storage,
    partition: &PartitionId,
    admit: Admit,
) -> Result<State, AppError> {
    let mut lseq = 0;
    storage
        .engine
        .scan_range_rev(partition, b"j", b"k", &mut |key, _| {
            lseq = u64_of(&key[1..]).unwrap_or(0);
            ControlFlow::Break(())
        })?;
    let mut heads = HashMap::new();
    let mut fault = false;
    storage
        .engine
        .scan_prefix(partition, b"m", &mut |key, value| {
            let origin: Option<[u8; KEY_LEN]> = key[1..].try_into().ok();
            match (origin, serde_json::from_slice::<Head>(value)) {
                (Some(origin), Ok(head)) => {
                    heads.insert(Origin(origin), head);
                    ControlFlow::Continue(())
                }
                _ => {
                    fault = true;
                    ControlFlow::Break(())
                }
            }
        })?;
    if fault {
        return Err(internal("a stream's head does not read"));
    }
    let conflicts = storage.engine.count_prefix(partition, b"c")?;
    let discarded = storage.engine.count_prefix(partition, b"d")?;
    // A seal takes the journal's last changes out and leaves their places
    // unused: the last place is then one a set-aside change had.
    storage
        .engine
        .scan_range_rev(partition, b"d", b"e", &mut |key, _| {
            lseq = lseq.max(u64_of(&key[1..]).unwrap_or(0));
            ControlFlow::Break(())
        })?;
    Ok(State {
        lseq,
        heads,
        admit,
        conflicts,
        journal_id: JournalId::NONE,
        frozen: None,
        sealing: None,
        sealed: None,
        discarded,
        own_of: HashMap::new(),
        created_at: String::new(),
    })
}

/// A checkpoint as it is stored: the place, then the id of the journal
/// that was read when the reader was told it.
fn pull_of(value: &[u8]) -> Option<(u64, JournalId)> {
    let checkpoint = u64_of(value.get(..8)?)?;
    let journal_id = match value.get(8..) {
        Some(id) if id.len() == JOURNAL_ID_LEN => {
            let mut bytes = [0u8; JOURNAL_ID_LEN];
            bytes.copy_from_slice(id);
            JournalId(bytes)
        }
        _ => JournalId::NONE,
    };
    Some((checkpoint, journal_id))
}

pub(crate) fn read_pulls(
    storage: &Storage,
    partition: &PartitionId,
) -> Result<Vec<PullStatus>, AppError> {
    let mut pulls = Vec::new();
    storage
        .engine
        .scan_prefix(partition, b"p", &mut |key, value| {
            if let (Ok(source), Some((checkpoint, journal_id))) =
                (std::str::from_utf8(&key[1..]), pull_of(value))
            {
                pulls.push(PullStatus {
                    source: source.to_string(),
                    checkpoint,
                    journal_id: (journal_id != JournalId::NONE).then_some(journal_id),
                });
            }
            ControlFlow::Continue(())
        })?;
    Ok(pulls)
}

/// The version a stored document of a replicated collection carries.
pub(crate) fn version_of_doc(doc: &Value) -> Option<Version> {
    Some(Version {
        origin: Origin::from_hex(doc.get("_origin")?.as_str()?)?,
        oseq: doc.get("_oseq")?.as_u64()?,
    })
}

/// One page of the feed.
#[derive(Debug, Serialize, serde::Deserialize)]
pub struct Page {
    pub changes: Vec<Offered>,
    /// The journal's last place that is on the disk: a reader that has it
    /// has everything this replica may hand out now.
    pub head: u64,
    /// The journal's id: another one means another journal, to be read
    /// from its start.
    pub journal_id: JournalId,
    /// This replica's own stream of the collection.
    pub origin: Origin,
    /// Each stream's head as this replica tells it: what it holds on its
    /// disk, what it held when it was frozen while it is frozen, and the
    /// seal's heads once it is sealed.
    pub streams: Vec<StreamHead>,
    /// The label the collection is frozen under here: this replica writes
    /// nothing of its own to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<String>,
    /// The collection's seal, once it is sealed here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<super::seal::Seal>,
}

/// A change with its place in the journal it was read from.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
pub struct Offered {
    pub lseq: u64,
    pub change: Change,
}

impl Replicated {
    /// The version that deleted `id` here, if it was deleted and not put
    /// again.
    pub(crate) fn tomb(&self, storage: &Storage, id: &str) -> Result<Option<Version>, AppError> {
        match storage.engine.get(&self.partition, &tomb_key(id))? {
            Some(bytes) => version_of_bytes(&bytes)
                .map(Some)
                .ok_or_else(|| internal("a deleted document's version does not read")),
            None => Ok(None),
        }
    }

    /// The hash of the change this replica took of `origin` under `oseq`,
    /// if it took one.
    pub(crate) fn hash_taken(
        &self,
        storage: &Storage,
        origin: &Origin,
        oseq: u64,
    ) -> Result<Option<Hash>, AppError> {
        let Some(place) = storage
            .engine
            .get(&self.partition, &stream_key(origin, oseq))?
        else {
            return Ok(None);
        };
        let hash: Option<[u8; KEY_LEN]> = place.get(8..).and_then(|hash| hash.try_into().ok());
        hash.map(|hash| Some(Hash(hash)))
            .ok_or_else(|| internal("a stream's place does not read"))
    }

    /// The journal lock, for an apply or a seal.
    pub(crate) fn write(&self) -> JournalWriter<'_> {
        let state = self.state.lock();
        JournalWriter {
            lseq: state.lseq,
            heads: HashMap::new(),
            conflicts: 0,
            state,
            key: self.key.read().clone(),
            replicated: self,
        }
    }

    /// The journal lock, for a new document of this replica's own: refused
    /// while the collection is frozen, and once it is sealed.
    pub(crate) fn local_write(&self) -> Result<JournalWriter<'_>, AppError> {
        let writer = self.write();
        if writer.state.sealed.is_some() {
            return Err(AppError::CollectionSealed(self.name.clone()));
        }
        if writer.state.frozen.is_some() || writer.state.sealing.is_some() {
            return Err(AppError::CollectionFrozen(self.name.clone()));
        }
        Ok(writer)
    }

    /// The journal lock, for a write of this replica's own to a document
    /// that is there: an append-only collection takes none.
    pub(crate) fn local_rewrite(&self) -> Result<JournalWriter<'_>, AppError> {
        if self.append_only {
            return Err(AppError::AppendOnly(self.name.clone()));
        }
        self.local_write()
    }

    /// How far `source`'s journal was read here, and that journal's id.
    pub(crate) fn pull_at(
        &self,
        storage: &Storage,
        source: &str,
    ) -> Result<(u64, JournalId), AppError> {
        match storage.engine.get(&self.partition, &pull_key(source))? {
            Some(value) => {
                pull_of(&value).ok_or_else(|| internal("a source's checkpoint does not read"))
            }
            None => Ok((0, JournalId::NONE)),
        }
    }
}

/// The journal's lock and what a batch stages under it. The numbers a batch
/// gives its changes are the journal's only once the batch committed:
/// [`JournalWriter::commit`] writes them into the state, and a writer that
/// is dropped leaves the state as it was.
pub(crate) struct JournalWriter<'a> {
    replicated: &'a Replicated,
    pub(crate) state: MutexGuard<'a, State>,
    /// The stream's key as it was when the lock was taken.
    key: std::sync::Arc<super::change::StreamKey>,
    lseq: u64,
    heads: HashMap<Origin, Head>,
    conflicts: u64,
}

impl JournalWriter<'_> {
    /// Whether a change of `origin` is taken here: one's own always, one the
    /// collection's rule lists, and where the rule takes whoever writes, a
    /// stream that has a place, one there is a place for ([`STREAMS_MAX`]),
    /// and one that is `named` by the seal that waits.
    pub(crate) fn admits(&self, origin: &Origin, named: bool) -> bool {
        if *origin == self.key.origin() {
            return true;
        }
        let is_held = self.heads.contains_key(origin) || self.state.heads.contains_key(origin);
        match &self.state.admit {
            Admit::Listed(origins) => origins.contains(origin),
            Admit::All => is_held || named || self.streams() < STREAMS_MAX,
        }
    }

    /// Whether `origin` is taken beyond the places there are, as the stream
    /// `source` says is its own: the first it says so of is.
    pub(crate) fn admits_as_own(&mut self, source: &str, own: Origin, origin: &Origin) -> bool {
        own == *origin
            && self.state.admit == Admit::All
            && *self.state.own_of.entry(source.to_string()).or_insert(own) == own
    }

    /// How many streams the collection has, with what this batch staged.
    fn streams(&self) -> usize {
        let held = &self.state.heads;
        let staged = self
            .heads
            .keys()
            .filter(|origin| !held.contains_key(*origin));
        held.len() + staged.count()
    }

    /// The origin's head, with what this batch staged.
    pub(crate) fn head(&self, origin: &Origin) -> Head {
        self.heads
            .get(origin)
            .or_else(|| self.state.heads.get(origin))
            .cloned()
            .unwrap_or(Head::NONE)
    }

    /// Stage `change` at the journal's next place, as its origin's head.
    pub(crate) fn stage(
        &mut self,
        batch: &mut WriteBatchWrapper,
        change: &Change,
    ) -> Result<u64, AppError> {
        let partition = &self.replicated.partition;
        self.lseq += 1;
        let lseq = self.lseq;
        batch.insert(partition, &journal_key(lseq), &serde_json::to_vec(change)?)?;
        // The place, then the hash: a change that comes again is told from
        // a second history without reading the journal.
        let mut place = Vec::with_capacity(8 + KEY_LEN);
        place.extend_from_slice(&lseq.to_be_bytes());
        place.extend_from_slice(&change.hash.0);
        batch.insert(partition, &stream_key(&change.origin, change.oseq), &place)?;
        let head = Head {
            oseq: change.oseq,
            hash: change.hash,
            fork: None,
        };
        batch.insert(
            partition,
            &mark_key(&change.origin),
            &serde_json::to_vec(&head)?,
        )?;
        self.heads.insert(change.origin, head);
        Ok(lseq)
    }

    /// Stage the end of `origin`'s stream here: `theirs` does not continue
    /// the history this replica holds. What is kept of it is [`Fork`]'s.
    pub(crate) fn stage_fork(
        &mut self,
        batch: &mut WriteBatchWrapper,
        theirs: &Change,
    ) -> Result<(), AppError> {
        let mut head = self.head(&theirs.origin);
        head.fork = Some(Fork::of(theirs));
        batch.insert(
            &self.replicated.partition,
            &mark_key(&theirs.origin),
            &serde_json::to_vec(&head)?,
        )?;
        self.heads.insert(theirs.origin, head);
        Ok(())
    }

    pub(crate) fn stage_conflict(
        &mut self,
        batch: &mut WriteBatchWrapper,
        conflict: &Conflict,
    ) -> Result<(), AppError> {
        batch.insert(
            &self.replicated.partition,
            &conflict_key(conflict.lseq),
            &serde_json::to_vec(conflict)?,
        )?;
        self.conflicts += 1;
        Ok(())
    }

    pub(crate) fn stage_tomb(
        &mut self,
        batch: &mut WriteBatchWrapper,
        id: &str,
        version: &Version,
    ) -> Result<(), AppError> {
        batch.insert(
            &self.replicated.partition,
            &tomb_key(id),
            &version_bytes(version),
        )?;
        Ok(())
    }

    pub(crate) fn stage_no_tomb(
        &mut self,
        batch: &mut WriteBatchWrapper,
        id: &str,
    ) -> Result<(), AppError> {
        batch.remove(&self.replicated.partition, &tomb_key(id))?;
        Ok(())
    }

    pub(crate) fn stage_pull(
        &mut self,
        batch: &mut WriteBatchWrapper,
        source: &str,
        checkpoint: u64,
        journal_id: JournalId,
    ) -> Result<(), AppError> {
        let mut value = Vec::with_capacity(8 + JOURNAL_ID_LEN);
        value.extend_from_slice(&checkpoint.to_be_bytes());
        if journal_id != JournalId::NONE {
            value.extend_from_slice(&journal_id.0);
        }
        batch.insert(&self.replicated.partition, &pull_key(source), &value)?;
        Ok(())
    }

    /// A put of this replica's own: `doc` gets the version of the change,
    /// the change is staged, and the document's bytes come back for the
    /// batch. `base` is the version of the document before, a deleted one's
    /// included (`over_tomb`: the deletion's record goes with this batch).
    /// A document too large to store stages nothing.
    pub(crate) fn local_put(
        &mut self,
        batch: &mut WriteBatchWrapper,
        id: &str,
        doc: &mut Value,
        base: Option<Version>,
        over_tomb: bool,
    ) -> Result<Vec<u8>, AppError> {
        let origin = self.key.origin();
        // The id was made before this lock was taken: a stream that was
        // given a new key meanwhile is not the one the id names.
        if self.replicated.append_only && (base.is_some() || !id.starts_with(&id_scope(&origin))) {
            return Err(AppError::InvalidReplication(format!(
                "a document of the append-only collection '{}' is a new one whose id begins with this replica's stream: {}",
                self.replicated.name,
                id_scope(&origin)
            )));
        }
        let head = self.head(&origin);
        let oseq = head.oseq + 1;
        let obj = doc
            .as_object_mut()
            .ok_or_else(|| AppError::InvalidDocument("Document must be a JSON object".into()))?;
        obj.insert("_origin".to_string(), Value::String(origin.to_hex()));
        obj.insert("_oseq".to_string(), Value::Number(oseq.into()));
        let bytes = serde_json::to_vec(doc)?;
        if bytes.len() > MAX_DOCUMENT_SIZE {
            return Err(AppError::DocumentTooLarge);
        }
        if let Some(max) = self.replicated.document_max
            && bytes.len() as u64 > max
        {
            return Err(AppError::InvalidDocument(format!(
                "the document is {} bytes, and collection '{}' takes {max} at most",
                bytes.len(),
                self.replicated.name
            )));
        }
        let change = Change::signed(
            &self.replicated.name,
            &self.key,
            Draft {
                oseq,
                prev: head.hash,
                op: Op::Put,
                id: id.to_string(),
                base,
                doc: Some(doc.clone()),
            },
        );
        self.stage(batch, &change)?;
        if over_tomb {
            self.stage_no_tomb(batch, id)?;
        }
        Ok(bytes)
    }

    /// A delete of this replica's own, of a document at `base`.
    pub(crate) fn local_delete(
        &mut self,
        batch: &mut WriteBatchWrapper,
        id: &str,
        base: Version,
    ) -> Result<(), AppError> {
        let origin = self.key.origin();
        let head = self.head(&origin);
        let change = Change::signed(
            &self.replicated.name,
            &self.key,
            Draft {
                oseq: head.oseq + 1,
                prev: head.hash,
                op: Op::Delete,
                id: id.to_string(),
                base: Some(base),
                doc: None,
            },
        );
        self.stage(batch, &change)?;
        self.stage_tomb(batch, id, &change.version())
    }

    /// Commit the batch, then the journal's state, then make it durable:
    /// the caller answers only after this returned. The lock is released
    /// before the sync, which covers every commit before it, so writers
    /// wait for the disk together and not one after another.
    pub(crate) fn commit(
        self,
        storage: &Storage,
        batch: WriteBatchWrapper,
    ) -> Result<(), AppError> {
        let JournalWriter {
            replicated,
            mut state,
            lseq,
            heads,
            conflicts,
            ..
        } = self;
        storage.commit_batch(batch)?;
        let moves: Vec<StreamHead> = heads
            .iter()
            .map(|(origin, head)| StreamHead {
                origin: *origin,
                oseq: head.oseq,
                hash: head.hash,
            })
            .collect();
        state.lseq = lseq;
        state.heads.extend(heads);
        state.conflicts += conflicts;
        // In the commits' order: the lock is still held.
        replicated.held.lock().pending.push_back((lseq, moves));
        drop(state);
        storage.sync()?;
        replicated.settle(lseq);
        Ok(())
    }
}

impl Storage {
    /// The journal of a collection a write is about to change: `None` for a
    /// collection that is not replicated. A replicated collection takes no
    /// write while the server runs without `--replication`.
    pub(crate) fn journal_of(
        &self,
        collection: &str,
    ) -> Result<Option<std::sync::Arc<Replicated>>, AppError> {
        match self.replication.get(collection) {
            None => Ok(None),
            Some(_) if !self.replication.is_on() => Err(AppError::ReplicationOff),
            Some(replicated) => Ok(Some(replicated)),
        }
    }

    /// The journal's changes after place `after`, in its order, as far as
    /// they are on the disk: at most `limit` of them and [`PAGE_BYTES`].
    pub fn changes_after(
        &self,
        collection: &str,
        after: u64,
        limit: usize,
    ) -> Result<Page, AppError> {
        let replicated = self.replicated(collection)?;
        let head = replicated.synced.load(Ordering::Acquire);
        let limit = limit.clamp(1, PAGE_CHANGES);
        let mut changes = Vec::new();
        let mut bytes = 0usize;
        let mut fault = false;
        if after < head {
            self.engine.scan_range(
                &replicated.partition,
                &journal_key(after + 1),
                &journal_key(head + 1),
                &mut |key, value| {
                    let (Some(lseq), Ok(change)) =
                        (u64_of(&key[1..]), serde_json::from_slice::<Change>(value))
                    else {
                        fault = true;
                        return ControlFlow::Break(());
                    };
                    // One change always goes out, whatever its size.
                    if !changes.is_empty() && bytes + value.len() > PAGE_BYTES {
                        return ControlFlow::Break(());
                    }
                    bytes += value.len();
                    changes.push(Offered { lseq, change });
                    if changes.len() >= limit {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
            )?;
        }
        if fault {
            return Err(internal("a journaled change does not read"));
        }
        let state = replicated.state.lock();
        Ok(Page {
            changes,
            head,
            journal_id: state.journal_id,
            origin: replicated.origin(),
            streams: replicated.told(&state),
            frozen: state.frozen.as_ref().map(|frozen| frozen.label.clone()),
            sealed: state.sealed.clone(),
        })
    }

    /// The changes that were journaled here and not applied to their
    /// documents, oldest first.
    pub fn replication_conflicts(&self, collection: &str) -> Result<Vec<Conflict>, AppError> {
        let replicated = self.replicated(collection)?;
        let mut conflicts = Vec::new();
        let mut fault = false;
        self.engine
            .scan_prefix(
                &replicated.partition,
                b"c",
                &mut |_, value| match serde_json::from_slice::<Conflict>(value) {
                    Ok(conflict) => {
                        conflicts.push(conflict);
                        ControlFlow::Continue(())
                    }
                    Err(_) => {
                        fault = true;
                        ControlFlow::Break(())
                    }
                },
            )?;
        if fault {
            return Err(internal("a recorded conflict does not read"));
        }
        Ok(conflicts)
    }
}
