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

use super::change::{Change, Draft, Hash, KEY_LEN, Op, Origin, Version};
use super::{Admit, Conflict, Head, PullStatus, Replicated, State, internal};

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
    Ok(State {
        lseq,
        heads,
        admit,
        conflicts,
    })
}

pub(crate) fn read_pulls(
    storage: &Storage,
    partition: &PartitionId,
) -> Result<Vec<PullStatus>, AppError> {
    let mut pulls = Vec::new();
    storage
        .engine
        .scan_prefix(partition, b"p", &mut |key, value| {
            if let (Ok(source), Some(checkpoint)) = (std::str::from_utf8(&key[1..]), u64_of(value))
            {
                pulls.push(PullStatus {
                    source: source.to_string(),
                    checkpoint,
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
#[derive(Debug, Serialize)]
pub struct Page {
    pub changes: Vec<Offered>,
    /// The journal's last place that is on the disk: a reader that has it
    /// has everything this replica may hand out now.
    pub head: u64,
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

    /// The journal lock, for a write of this replica's own or an apply.
    pub(crate) fn write(&self) -> JournalWriter<'_> {
        let state = self.state.lock();
        JournalWriter {
            lseq: state.lseq,
            heads: HashMap::new(),
            conflicts: 0,
            state,
            replicated: self,
        }
    }
}

/// The journal's lock and what a batch stages under it. The numbers a batch
/// gives its changes are the journal's only once the batch committed:
/// [`JournalWriter::commit`] writes them into the state, and a writer that
/// is dropped leaves the state as it was.
pub(crate) struct JournalWriter<'a> {
    replicated: &'a Replicated,
    state: MutexGuard<'a, State>,
    lseq: u64,
    heads: HashMap<Origin, Head>,
    conflicts: u64,
}

impl JournalWriter<'_> {
    pub(crate) fn admits(&self, origin: &Origin) -> bool {
        *origin == self.replicated.key.origin() || self.state.admit.takes(origin)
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
    /// the history this replica holds.
    pub(crate) fn stage_fork(
        &mut self,
        batch: &mut WriteBatchWrapper,
        theirs: &Change,
    ) -> Result<(), AppError> {
        let mut head = self.head(&theirs.origin);
        head.fork = Some(Box::new(theirs.clone()));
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
    ) -> Result<(), AppError> {
        batch.insert(
            &self.replicated.partition,
            &pull_key(source),
            &checkpoint.to_be_bytes(),
        )?;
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
        let origin = self.replicated.key.origin();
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
        let change = Change::signed(
            &self.replicated.name,
            &self.replicated.key,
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
        let origin = self.replicated.key.origin();
        let head = self.head(&origin);
        let change = Change::signed(
            &self.replicated.name,
            &self.replicated.key,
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
        } = self;
        storage.commit_batch(batch)?;
        state.lseq = lseq;
        state.heads.extend(heads);
        state.conflicts += conflicts;
        drop(state);
        storage.sync()?;
        replicated.synced.fetch_max(lseq, Ordering::AcqRel);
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
        Ok(Page { changes, head })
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
