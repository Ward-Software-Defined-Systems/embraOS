//! Replication of a collection between databases, by signed changes.
//!
//! A collection is replicated when it was enabled for it while it was
//! empty. From then on every write to it is a [`change::Change`] of this
//! replica's stream, written to the collection's **journal** in the batch
//! that writes the document and its index entries, so the journal's order
//! is the order of the commits. The journal also holds the changes of other
//! replicas that were applied here ([`apply`]): a replica serves what it
//! took from a second replica to a third.
//!
//! Nothing in this module opens a socket. The server's routes and its
//! replication listener call into it.
//!
//! What is stored, in the partition `<collection>#repl`:
//!
//! | key | value |
//! |---|---|
//! | `j` + place (u64, big-endian) | the change at that place of the journal, as JSON |
//! | `s` + origin + number | the journal place of that origin's change of that number, and its hash |
//! | `m` + origin | the origin's head here: the number and hash of its last change, or its fork |
//! | `t` + document id | the version that deleted the document |
//! | `c` + place | a conflict: the change at that place was not applied to its document |
//! | `p` + source name | how far another replica's journal was read from that source |
//!
//! and in `_meta`, under `repl:<collection>`, the stream's key and the
//! admission rule.

pub mod apply;
pub mod change;
pub mod journal;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::engine::backend::{PartitionId, StorageBackend, collect_keys};
use crate::engine::storage::Storage;
use crate::error::AppError;

use change::{Change, Hash, Origin, StreamKey};

/// Which streams a collection takes changes of, beside its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Admit {
    /// Every stream whose changes verify.
    All,
    /// The streams named here and no other.
    Listed(BTreeSet<Origin>),
}

impl Admit {
    fn takes(&self, origin: &Origin) -> bool {
        match self {
            Admit::All => true,
            Admit::Listed(origins) => origins.contains(origin),
        }
    }
}

/// An origin's head at this replica: its last change that was taken here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Head {
    pub oseq: u64,
    pub hash: Hash,
    /// The origin wrote two histories: the change that does not continue
    /// the one held here. Its stream is followed no further.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<Box<Change>>,
}

impl Head {
    const NONE: Head = Head {
        oseq: 0,
        hash: Hash::NONE,
        fork: None,
    };
}

/// What `_meta` holds of a replicated collection.
#[derive(Serialize, Deserialize)]
struct Stored {
    /// The stream's key, PKCS#8 in hex.
    key: String,
    admit: Admit,
    created_at: String,
}

/// The journal's state, under the collection's journal lock: the lock a
/// write holds from the number it gives its change to its commit.
pub(crate) struct State {
    /// The journal's last place.
    pub(crate) lseq: u64,
    pub(crate) heads: HashMap<Origin, Head>,
    pub(crate) admit: Admit,
    pub(crate) conflicts: u64,
}

/// A replicated collection.
pub struct Replicated {
    pub name: String,
    pub(crate) key: StreamKey,
    pub(crate) partition: PartitionId,
    pub(crate) state: Mutex<State>,
    /// The journal's last place that is on the disk. The feed serves no
    /// change past it: what a replica hands another is what it cannot lose.
    pub(crate) synced: AtomicU64,
}

/// The replicated collections of a database.
pub struct Replication {
    /// The server was started with `--replication`.
    on: AtomicBool,
    /// Some collection is replicated: what a write to any other looks at.
    any: AtomicBool,
    collections: RwLock<HashMap<String, Arc<Replicated>>>,
}

impl Default for Replication {
    fn default() -> Self {
        Self::new()
    }
}

/// A collection's replication as its status says it.
#[derive(Debug, Serialize)]
pub struct Status {
    pub collection: String,
    /// This replica's stream of the collection.
    pub origin: Origin,
    /// The journal's last place, and the last one that is on the disk.
    pub journal: u64,
    pub synced: u64,
    pub admit: Admit,
    pub streams: Vec<StreamStatus>,
    pub conflicts: u64,
    /// How far each source's journal was read.
    pub pulls: Vec<PullStatus>,
}

#[derive(Debug, Serialize)]
pub struct StreamStatus {
    pub origin: Origin,
    pub oseq: u64,
    pub hash: Hash,
    pub forked: bool,
}

#[derive(Debug, Serialize)]
pub struct PullStatus {
    pub source: String,
    pub checkpoint: u64,
}

/// A change that was journaled and not applied to its document: the
/// document here was not at the version the change was written over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    /// The change's place in this replica's journal.
    pub lseq: u64,
    pub id: String,
    pub change: change::Version,
    /// What the change was written over, and what the document was at here.
    pub base: Option<change::Version>,
    pub local: Option<change::Version>,
}

fn meta_key(collection: &str) -> String {
    format!("repl:{collection}")
}

fn internal(what: impl std::fmt::Display) -> AppError {
    AppError::Internal(format!("replication: {what}"))
}

impl Replication {
    pub fn new() -> Self {
        Replication {
            on: AtomicBool::new(false),
            any: AtomicBool::new(false),
            collections: RwLock::new(HashMap::new()),
        }
    }

    /// The server's `--replication`. Without it no collection is enabled,
    /// no route answers, and a collection that was enabled before takes no
    /// write: one that bypassed its journal would be a change no other
    /// replica ever sees.
    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// The replicated collection of this name, if it is one.
    pub fn get(&self, collection: &str) -> Option<Arc<Replicated>> {
        if !self.any.load(Ordering::Relaxed) {
            return None;
        }
        self.collections.read().get(collection).cloned()
    }

    /// The names of the replicated collections.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.collections.read().keys().cloned().collect();
        names.sort();
        names
    }

    fn insert(&self, replicated: Arc<Replicated>) {
        self.collections
            .write()
            .insert(replicated.name.clone(), replicated);
        self.any.store(true, Ordering::Relaxed);
    }

    pub(crate) fn remove(&self, collection: &str) -> Option<Arc<Replicated>> {
        let mut collections = self.collections.write();
        let removed = collections.remove(collection);
        self.any.store(!collections.is_empty(), Ordering::Relaxed);
        removed
    }

    pub(crate) fn put_back(&self, replicated: Arc<Replicated>) {
        self.insert(replicated);
    }
}

impl Storage {
    /// Read the replicated collections `_meta` names, at open. Each one's
    /// journal state comes from its partition: the last place, each
    /// origin's head, the count of conflicts. Everything in the journal at
    /// an open is on the disk.
    pub(crate) fn load_replication(&self) -> Result<(), AppError> {
        let mut stored: Vec<(String, Stored)> = Vec::new();
        let mut fault: Option<AppError> = None;
        self.engine
            .scan_prefix(&self.meta, b"repl:", &mut |key, value| {
                let name = std::str::from_utf8(key)
                    .ok()
                    .and_then(|key| key.strip_prefix("repl:"));
                match (name, serde_json::from_slice::<Stored>(value)) {
                    (Some(name), Ok(config)) => {
                        stored.push((name.to_string(), config));
                        std::ops::ControlFlow::Continue(())
                    }
                    _ => {
                        fault = Some(internal("a stored configuration does not read"));
                        std::ops::ControlFlow::Break(())
                    }
                }
            })?;
        if let Some(fault) = fault {
            return Err(fault);
        }
        for (name, config) in stored {
            let key = hex_bytes(&config.key)
                .ok_or_else(|| internal("a stored stream key is not hex"))
                .and_then(|pkcs8| StreamKey::from_stored(&pkcs8).map_err(internal))?;
            let partition = self.create_partition(&journal::partition_name(&name))?;
            let state = journal::read_state(self, &partition, config.admit)?;
            let synced = state.lseq;
            self.replication.insert(Arc::new(Replicated {
                name,
                key,
                partition,
                state: Mutex::new(state),
                synced: AtomicU64::new(synced),
            }));
        }
        Ok(())
    }

    /// Replicate `collection` from here on, or change which streams it
    /// admits. A collection is enabled while it is empty and has no TTL
    /// policy: its journal is its whole history, and a document that is in
    /// no change would be one no other replica ever holds.
    pub fn enable_replication(&self, collection: &str, admit: Admit) -> Result<Status, AppError> {
        self.check_not_poisoned()?;
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        self.ensure_collection_exists(collection)?;
        if let Some(replicated) = self.replication.get(collection) {
            // Enabled already: the admission is what changes.
            let mut state = replicated.state.lock();
            let stored = Stored {
                key: hex(replicated.key.to_stored()),
                admit: admit.clone(),
                created_at: chrono::Utc::now().to_rfc3339(),
            };
            let mut batch = self.write_batch();
            batch.insert(
                &self.meta,
                meta_key(collection).as_bytes(),
                &serde_json::to_vec(&stored)?,
            )?;
            self.commit_batch(batch)?;
            state.admit = admit;
            drop(state);
            self.sync()?;
            return self.replication_status(collection);
        }
        let docs = self.get_docs_partition(collection)?;
        if self.engine.first_key(&docs)?.is_some() {
            return Err(AppError::InvalidReplication(format!(
                "collection '{collection}' holds documents: replication is enabled on an empty collection"
            )));
        }
        if self.get_ttl(collection)?.is_some() {
            return Err(AppError::InvalidReplication(format!(
                "collection '{collection}' has a TTL policy: a replicated collection takes none"
            )));
        }
        let key = StreamKey::generate().map_err(internal)?;
        let partition = self.create_partition(&journal::partition_name(collection))?;
        let stored = Stored {
            key: hex(key.to_stored()),
            admit: admit.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        let mut batch = self.write_batch();
        batch.insert(
            &self.meta,
            meta_key(collection).as_bytes(),
            &serde_json::to_vec(&stored)?,
        )?;
        self.commit_batch(batch)?;
        self.sync()?;
        self.replication.insert(Arc::new(Replicated {
            name: collection.to_string(),
            key,
            partition,
            state: Mutex::new(State {
                lseq: 0,
                heads: HashMap::new(),
                admit,
                conflicts: 0,
            }),
            synced: AtomicU64::new(0),
        }));
        self.replication_status(collection)
    }

    /// The replicated collection, or why there is none to speak of.
    pub(crate) fn replicated(&self, collection: &str) -> Result<Arc<Replicated>, AppError> {
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        self.ensure_collection_exists(collection)?;
        self.replication
            .get(collection)
            .ok_or_else(|| AppError::NotReplicated(collection.to_string()))
    }

    pub fn replication_status(&self, collection: &str) -> Result<Status, AppError> {
        let replicated = self.replicated(collection)?;
        let pulls = journal::read_pulls(self, &replicated.partition)?;
        let state = replicated.state.lock();
        let mut streams: Vec<StreamStatus> = state
            .heads
            .iter()
            .map(|(origin, head)| StreamStatus {
                origin: *origin,
                oseq: head.oseq,
                hash: head.hash,
                forked: head.fork.is_some(),
            })
            .collect();
        streams.sort_by_key(|stream| stream.origin);
        Ok(Status {
            collection: collection.to_string(),
            origin: replicated.key.origin(),
            journal: state.lseq,
            synced: replicated.synced.load(Ordering::Acquire),
            admit: state.admit.clone(),
            streams,
            conflicts: state.conflicts,
            pulls,
        })
    }

    /// Stage the removal of everything a dropped collection's replication
    /// holds, and take it out of the registry: the caller commits the batch
    /// and puts it back if the commit fails.
    pub(crate) fn stage_replication_drop(
        &self,
        collection: &str,
        batch: &mut crate::engine::backend::WriteBatchWrapper,
    ) -> Result<Option<Arc<Replicated>>, AppError> {
        let Some(replicated) = self.replication.remove(collection) else {
            return Ok(None);
        };
        let staged = (|| -> Result<(), AppError> {
            for key in collect_keys(&self.engine, &replicated.partition)? {
                batch.remove(&replicated.partition, &key)?;
            }
            batch.remove(&self.meta, meta_key(collection).as_bytes())?;
            Ok(())
        })();
        match staged {
            Ok(()) => Ok(Some(replicated)),
            Err(e) => {
                self.replication.put_back(replicated);
                Err(e)
            }
        }
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

pub(crate) fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    text.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}
