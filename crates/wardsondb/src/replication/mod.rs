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
//! Replicas reach each other as **peers** ([`peers`]): each is known by a
//! certificate, serves its journal on the replication port to the peers it
//! was told to serve ([`listener`]), and reads the journals of the peers
//! it was told to pull from ([`puller`]). Nothing is written from the
//! network: a replica pulls.
//!
//! A collection can be **frozen** (it takes no write of this database's
//! own) and **sealed** at heads every replica is given (it takes no change
//! any more): [`seal`].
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
//! | `p` + source name | how far another replica's journal was read from that source, and that journal's id |
//! | `d` + place | a change a seal set aside: it lay past the sealed heads |
//!
//! and in `_meta`, under `repl:<collection>`, the stream's key, the
//! journal's id, the admission rule, whether every change is a new
//! document of its own stream, its largest document, the freeze and the
//! seal; under
//! `replpeer:<name>`, a peer.

pub mod apply;
pub mod change;
pub mod journal;
pub mod listener;
pub mod peers;
pub mod puller;
pub mod seal;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::engine::backend::{PartitionId, StorageBackend, collect_keys};
use crate::engine::storage::Storage;
use crate::error::AppError;

use change::{Change, Hash, JournalId, Op, Origin, Signature, StreamKey};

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
    /// Whether this rule takes every stream `other` takes.
    fn covers(&self, other: &Admit) -> bool {
        match (self, other) {
            (Admit::All, _) => true,
            (Admit::Listed(_), Admit::All) => false,
            (Admit::Listed(mine), Admit::Listed(theirs)) => theirs.is_subset(mine),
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
    pub fork: Option<Fork>,
}

/// A change that does not continue its stream's history, as far as it is
/// kept: all of it but its document, and the version that document was
/// written over. Its origin's signature over its hash is
/// the evidence that the origin wrote it; what it says stands in the journal
/// of a replica that took that history. A head is read with every look at
/// its stream, and all of them are when the database opens.
///
/// A change without its document reads as a change: a version of this
/// database that kept the whole of it here opens with such a head too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fork {
    pub origin: Origin,
    pub oseq: u64,
    pub prev: Hash,
    pub op: Op,
    pub id: String,
    pub hash: Hash,
    pub sig: Signature,
}

impl Fork {
    pub(crate) fn of(change: &Change) -> Fork {
        Fork {
            origin: change.origin,
            oseq: change.oseq,
            prev: change.prev,
            op: change.op,
            id: change.id.clone(),
            hash: change.hash,
            sig: change.sig,
        }
    }
}

/// How many streams a collection that takes whoever writes has places for.
/// A replica writes one, and another after it was brought back from a copy.
/// Each stream is told in every page and in every status: without a bound
/// one writer made as many as it liked, and no answer about the collection
/// was read by anybody any more. A stream that has a place keeps it.
///
/// One writer that fills the places keeps no other replica out. Taken
/// whatever their number are this replica's own stream, the ones the
/// collection's rule lists, the ones a seal that waits names, and of each
/// source that is read the one it says is its own.
pub(crate) const STREAMS_MAX: usize = 1_024;

impl Head {
    const NONE: Head = Head {
        oseq: 0,
        hash: Hash::NONE,
        fork: None,
    };
}

/// A stream's head as one replica tells it to another: the number and the
/// hash of the stream's last change it holds on its disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHead {
    pub origin: Origin,
    pub oseq: u64,
    pub hash: Hash,
}

/// A collection that takes no write of this database's own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frozen {
    /// What the freeze was given to be known by.
    pub label: String,
    pub at: String,
    /// Each stream's head when the collection was frozen. For as long as
    /// it is frozen, this is what the replica tells others it holds: what
    /// it takes from them meanwhile is not counted as held by it.
    pub streams: Vec<StreamHead>,
}

/// What `_meta` holds of a replicated collection.
#[derive(Serialize, Deserialize)]
pub(crate) struct Stored {
    /// The stream's key, PKCS#8 in hex.
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) journal_id: JournalId,
    pub(crate) admit: Admit,
    #[serde(default)]
    pub(crate) append_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) document_max: Option<u64>,
    pub(crate) created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) frozen: Option<Frozen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sealing: Option<seal::Seal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sealed: Option<seal::Seal>,
}

/// The journal's state, under the collection's journal lock: the lock a
/// write holds from the number it gives its change to its commit.
pub(crate) struct State {
    /// The journal's last place.
    pub(crate) lseq: u64,
    pub(crate) heads: HashMap<Origin, Head>,
    pub(crate) admit: Admit,
    pub(crate) conflicts: u64,
    pub(crate) journal_id: JournalId,
    /// The collection takes no write of this database's own.
    pub(crate) frozen: Option<Frozen>,
    /// The collection is to be sealed with this seal once it holds every
    /// change the seal names.
    pub(crate) sealing: Option<seal::Seal>,
    /// The collection takes no change any more.
    pub(crate) sealed: Option<seal::Seal>,
    /// How many changes a seal set aside.
    pub(crate) discarded: u64,
    /// The stream each source said was its own when it was given a place
    /// beyond [`STREAMS_MAX`]: a source is given one.
    pub(crate) own_of: HashMap<String, Origin>,
    /// When the collection was enabled, as `_meta` says it.
    pub(crate) created_at: String,
}

/// The heads that are on the disk, and the ones that wait for it.
pub(crate) struct Held {
    pub(crate) heads: HashMap<Origin, (u64, Hash)>,
    /// What each commit made of its streams' heads, with the journal's
    /// place after it, until a sync that covers the commit returned.
    pub(crate) pending: VecDeque<(u64, Vec<StreamHead>)>,
}

/// A replicated collection.
pub struct Replicated {
    pub name: String,
    /// The stream's key: another one after a rotation.
    pub(crate) key: RwLock<Arc<StreamKey>>,
    pub(crate) partition: PartitionId,
    pub(crate) state: Mutex<State>,
    /// The journal's last place that is on the disk. The feed serves no
    /// change past it: what a replica hands another is what it cannot lose.
    pub(crate) synced: AtomicU64,
    /// Every change is a new document of its own stream. Fixed when the
    /// collection was enabled.
    pub(crate) append_only: bool,
    /// The largest document of the collection, in bytes as it is stored,
    /// where it was given one. Fixed when the collection was enabled.
    pub(crate) document_max: Option<u64>,
    /// Taken after the journal's lock, never before it.
    pub(crate) held: Mutex<Held>,
    /// Held while a seal is completed, and taken before every other lock:
    /// what others wrote past it is read a piece at a time without one, and
    /// two threads that read the same piece would both set it aside.
    pub(crate) completing: Mutex<()>,
    /// Counts up when the journal's place on the disk moved or the
    /// collection's state changed: what a reader that waits looks at.
    pub(crate) moved: tokio::sync::watch::Sender<u64>,
}

/// The replicated collections of a database, and its peers.
pub struct Replication {
    /// The server was started with `--replication`.
    on: AtomicBool,
    /// Some collection is replicated: what a write to any other looks at.
    any: AtomicBool,
    collections: RwLock<HashMap<String, Arc<Replicated>>>,
    pub(crate) peers: RwLock<BTreeMap<String, Arc<peers::Peer>>>,
    /// Counts up when a peer was put or removed: what the pullers'
    /// keeper looks at.
    pub(crate) peers_changed: tokio::sync::watch::Sender<u64>,
    /// The number the next peer that is put is given.
    pub(crate) generation: AtomicU64,
    /// The fingerprints of the certificate the replication port shows and
    /// of the one the pullers show, once each is in use.
    pub(crate) shown_by_port: RwLock<Option<String>>,
    pub(crate) shown_by_pullers: RwLock<Option<String>>,
    /// Where the replication port listens, once it does.
    pub(crate) listening: RwLock<Option<std::net::SocketAddr>>,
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
    pub journal_id: JournalId,
    /// The journal's last place, and the last one that is on the disk.
    pub journal: u64,
    pub synced: u64,
    pub admit: Admit,
    pub append_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_max: Option<u64>,
    /// Each stream's head that is on the disk here.
    pub streams: Vec<StreamStatus>,
    /// How many streams the collection has places for.
    pub streams_max: usize,
    pub conflicts: u64,
    /// How far each source's journal was read.
    pub pulls: Vec<PullStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen: Option<Frozen>,
    /// The seal the collection waits to hold the changes of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealing: Option<seal::Seal>,
    /// The seal, once the collection is sealed, and how many changes it
    /// set aside.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed: Option<seal::Seal>,
    pub discarded: u64,
}

#[derive(Debug, Serialize)]
pub struct StreamStatus {
    pub origin: Origin,
    pub oseq: u64,
    pub hash: Hash,
    pub forked: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PullStatus {
    pub source: String,
    pub checkpoint: u64,
    /// The id of the journal that was read, when the reader was told it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_id: Option<JournalId>,
}

/// Why a change that was journaled is not in its document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The document here was not at the version the change was written
    /// over.
    #[default]
    Version,
    /// The collection is append-only, and the change is no new document
    /// of its own stream.
    AppendOnly,
    /// The document is larger than the collection takes.
    Size,
}

/// A change that was journaled and not applied to its document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    /// The change's place in this replica's journal.
    pub lseq: u64,
    pub id: String,
    pub change: change::Version,
    /// What the change was written over, and what the document was at here.
    pub base: Option<change::Version>,
    pub local: Option<change::Version>,
    #[serde(default)]
    pub why: Why,
}

fn meta_key(collection: &str) -> String {
    format!("repl:{collection}")
}

pub(crate) fn internal(what: impl std::fmt::Display) -> AppError {
    AppError::Internal(format!("replication: {what}"))
}

/// What the id of a document of an append-only collection begins with,
/// when `origin` wrote it.
pub(crate) fn id_scope(origin: &Origin) -> String {
    format!("{}.", origin.to_hex())
}

impl Replicated {
    fn new(
        name: String,
        key: StreamKey,
        partition: PartitionId,
        append_only: bool,
        document_max: Option<u64>,
        state: State,
    ) -> Replicated {
        let synced = state.lseq;
        let held = Held {
            heads: state
                .heads
                .iter()
                .map(|(origin, head)| (*origin, (head.oseq, head.hash)))
                .collect(),
            pending: VecDeque::new(),
        };
        Replicated {
            name,
            key: RwLock::new(Arc::new(key)),
            partition,
            state: Mutex::new(state),
            synced: AtomicU64::new(synced),
            append_only,
            document_max,
            held: Mutex::new(held),
            completing: Mutex::new(()),
            moved: tokio::sync::watch::Sender::new(0),
        }
    }

    /// This replica's stream of the collection.
    pub fn origin(&self) -> Origin {
        self.key.read().origin()
    }

    /// What the id of a document this replica writes begins with, in an
    /// append-only collection.
    pub(crate) fn own_scope(&self) -> Option<String> {
        self.append_only.then(|| id_scope(&self.origin()))
    }

    /// Wake the readers that wait for this collection.
    pub(crate) fn note_moved(&self) {
        self.moved
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// A sync that covers every commit up to the journal's place `lseq`
    /// returned: the heads those commits made are on the disk.
    pub(crate) fn settle(&self, lseq: u64) {
        let before = self.synced.fetch_max(lseq, Ordering::AcqRel);
        let mut held = self.held.lock();
        while held
            .pending
            .front()
            .is_some_and(|(place, _)| *place <= lseq)
        {
            if let Some((_, moves)) = held.pending.pop_front() {
                for moved in moves {
                    held.heads.insert(moved.origin, (moved.oseq, moved.hash));
                }
            }
        }
        drop(held);
        // A commit that moved a checkpoint alone has nothing for a reader.
        if before < lseq {
            self.note_moved();
        }
    }

    /// Everything the journal holds is on the disk, and `state` is what it
    /// holds: the heads that are told from here on are the state's.
    pub(crate) fn settle_all(&self, state: &State) {
        self.synced.fetch_max(state.lseq, Ordering::AcqRel);
        let mut held = self.held.lock();
        held.pending.clear();
        held.heads = state
            .heads
            .iter()
            .map(|(origin, head)| (*origin, (head.oseq, head.hash)))
            .collect();
        drop(held);
        self.note_moved();
    }

    /// Each stream's head as this replica tells it to another: the seal's
    /// once the collection is sealed, the ones it was frozen at while it
    /// is frozen, and the ones on its disk otherwise.
    pub(crate) fn told(&self, state: &State) -> Vec<StreamHead> {
        if let Some(seal) = &state.sealed {
            return seal
                .heads
                .iter()
                .map(|(origin, head)| StreamHead {
                    origin: *origin,
                    oseq: head.oseq,
                    hash: head.hash,
                })
                .collect();
        }
        if let Some(frozen) = &state.frozen {
            return frozen.streams.clone();
        }
        self.on_disk()
    }

    /// Each stream's head that is on the disk, in the streams' order.
    pub(crate) fn on_disk(&self) -> Vec<StreamHead> {
        let mut streams: Vec<StreamHead> = self
            .held
            .lock()
            .heads
            .iter()
            .filter(|(_, (oseq, _))| *oseq > 0)
            .map(|(origin, (oseq, hash))| StreamHead {
                origin: *origin,
                oseq: *oseq,
                hash: *hash,
            })
            .collect();
        streams.sort_by_key(|stream| stream.origin);
        streams
    }
}

impl Replication {
    pub fn new() -> Self {
        Replication {
            on: AtomicBool::new(false),
            any: AtomicBool::new(false),
            collections: RwLock::new(HashMap::new()),
            peers: RwLock::new(BTreeMap::new()),
            peers_changed: tokio::sync::watch::Sender::new(0),
            generation: AtomicU64::new(1),
            shown_by_port: RwLock::new(None),
            shown_by_pullers: RwLock::new(None),
            listening: RwLock::new(None),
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
            let mut state = journal::read_state(self, &partition, config.admit)?;
            state.journal_id = config.journal_id;
            state.frozen = config.frozen;
            state.sealing = config.sealing;
            state.sealed = config.sealed;
            state.created_at = config.created_at;
            self.replication.insert(Arc::new(Replicated::new(
                name,
                key,
                partition,
                config.append_only,
                config.document_max,
                state,
            )));
        }
        self.load_peers()
    }

    /// Replicate `collection` from here on, or change which streams it
    /// admits. A collection is enabled while it is empty and has no TTL
    /// policy: its journal is its whole history, and a document that is in
    /// no change would be one no other replica ever holds.
    ///
    /// `append_only` says whether every change of the collection is a new
    /// document of its own stream, whose id begins with the stream's name,
    /// so that no document of it is replaced, patched or deleted. It is
    /// fixed when the collection is enabled; `None` leaves it as it is,
    /// and is `false` for a collection that is enabled now. So is the
    /// largest document the collection takes (`document_max`, in bytes as
    /// it is stored; none for a collection that is given none): a larger
    /// one is refused where it is written, and one another replica wrote
    /// is journaled and left out of the documents, so that a query reads
    /// none past it.
    pub fn enable_replication(
        &self,
        collection: &str,
        admit: Admit,
        append_only: Option<bool>,
        document_max: Option<u64>,
    ) -> Result<Status, AppError> {
        self.check_not_poisoned()?;
        if !self.replication.is_on() {
            return Err(AppError::ReplicationOff);
        }
        let _alone = self.changing_collections.lock();
        self.ensure_collection_exists(collection)?;
        if let Some(replicated) = self.replication.get(collection) {
            // Enabled already: the admission is what changes.
            if append_only.is_some_and(|asked| asked != replicated.append_only) {
                return Err(AppError::InvalidReplication(format!(
                    "collection '{collection}': whether it is append-only was fixed when it was enabled"
                )));
            }
            if document_max.is_some_and(|asked| Some(asked) != replicated.document_max) {
                return Err(AppError::InvalidReplication(format!(
                    "collection '{collection}': its largest document was fixed when it was enabled"
                )));
            }
            let mut state = replicated.state.lock();
            let mut batch = self.write_batch();
            self.stage_stored(&mut batch, &replicated, &state, |stored| {
                stored.admit = admit.clone()
            })?;
            // A stream that is admitted from here on was passed by in every
            // journal that was read: each is read from its start again.
            if !state.admit.covers(&admit) {
                self.stage_no_pulls(&mut batch, &replicated)?;
            }
            self.commit_batch(batch)?;
            state.admit = admit;
            drop(state);
            self.sync()?;
            replicated.note_moved();
            return self.replication_status(collection);
        }
        if document_max == Some(0) {
            return Err(AppError::InvalidReplication(format!(
                "collection '{collection}': its largest document is one byte or more"
            )));
        }
        let docs = self.get_docs_partition(collection)?;
        // Between two writes, until the collection is known as replicated:
        // one that is under way took it for one that is not, and its
        // document would be in no change. One that has looked and not begun
        // looks again (`write_into`).
        let between = self.between_writes();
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
        self.check_can_add()?;
        let key = StreamKey::generate().map_err(internal)?;
        let journal_id = JournalId::random().map_err(internal)?;
        let append_only = append_only.unwrap_or(false);
        let partition = self.create_partition(&journal::partition_name(collection))?;
        let created_at = chrono::Utc::now().to_rfc3339();
        let stored = Stored {
            key: hex(key.to_stored()),
            journal_id,
            admit: admit.clone(),
            append_only,
            document_max,
            created_at: created_at.clone(),
            frozen: None,
            sealing: None,
            sealed: None,
        };
        let mut batch = self.write_batch();
        batch.insert(
            &self.meta,
            meta_key(collection).as_bytes(),
            &serde_json::to_vec(&stored)?,
        )?;
        self.commit_batch(batch)?;
        self.sync()?;
        self.replication.insert(Arc::new(Replicated::new(
            collection.to_string(),
            key,
            partition,
            append_only,
            document_max,
            State {
                lseq: 0,
                heads: HashMap::new(),
                admit,
                conflicts: 0,
                journal_id,
                frozen: None,
                sealing: None,
                sealed: None,
                discarded: 0,
                own_of: HashMap::new(),
                created_at,
            },
        )));
        drop(between);
        self.replication.note_peers_changed();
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
        let on_disk = replicated.on_disk();
        let mut streams: Vec<StreamStatus> = on_disk
            .iter()
            .map(|stream| StreamStatus {
                origin: stream.origin,
                oseq: stream.oseq,
                hash: stream.hash,
                forked: state
                    .heads
                    .get(&stream.origin)
                    .is_some_and(|head| head.fork.is_some()),
            })
            .collect();
        // A stream that is held as far as nothing and has two histories.
        for (origin, head) in &state.heads {
            if head.oseq == 0 && head.fork.is_some() {
                streams.push(StreamStatus {
                    origin: *origin,
                    oseq: 0,
                    hash: Hash::NONE,
                    forked: true,
                });
            }
        }
        streams.sort_by_key(|stream| stream.origin);
        Ok(Status {
            collection: collection.to_string(),
            origin: replicated.origin(),
            journal_id: state.journal_id,
            journal: state.lseq,
            synced: replicated.synced.load(Ordering::Acquire),
            admit: state.admit.clone(),
            append_only: replicated.append_only,
            document_max: replicated.document_max,
            streams,
            streams_max: STREAMS_MAX,
            conflicts: state.conflicts,
            pulls,
            frozen: state.frozen.clone(),
            sealing: state.sealing.clone(),
            sealed: state.sealed.clone(),
            discarded: state.discarded,
        })
    }

    /// Stage the forgetting of how far every source's journal was read:
    /// changes that were passed by are met again.
    pub(crate) fn stage_no_pulls(
        &self,
        batch: &mut crate::engine::backend::WriteBatchWrapper,
        replicated: &Replicated,
    ) -> Result<(), AppError> {
        for pull in journal::read_pulls(self, &replicated.partition)? {
            batch.remove(&replicated.partition, &journal::pull_key(&pull.source))?;
        }
        Ok(())
    }

    /// Stage what `_meta` holds of a replicated collection, as the state
    /// under its lock says it with `change` made to it.
    pub(crate) fn stage_stored(
        &self,
        batch: &mut crate::engine::backend::WriteBatchWrapper,
        replicated: &Replicated,
        state: &State,
        change: impl FnOnce(&mut Stored),
    ) -> Result<(), AppError> {
        let mut stored = Stored {
            key: hex(replicated.key.read().to_stored()),
            journal_id: state.journal_id,
            admit: state.admit.clone(),
            append_only: replicated.append_only,
            document_max: replicated.document_max,
            created_at: state.created_at.clone(),
            frozen: state.frozen.clone(),
            sealing: state.sealing.clone(),
            sealed: state.sealed.clone(),
        };
        change(&mut stored);
        batch.insert(
            &self.meta,
            meta_key(&replicated.name).as_bytes(),
            &serde_json::to_vec(&stored)?,
        )?;
        Ok(())
    }

    /// The names of the replicated collections, without one that is being
    /// dropped: it is no more, here as in each request.
    pub fn replicated_collections(&self) -> Vec<String> {
        let mut names = self.replication.names();
        names.retain(|name| self.collection_exists(name).unwrap_or(true));
        names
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
            Ok(()) => {
                // A reader that waits for the collection is told at once.
                replicated.note_moved();
                Ok(Some(replicated))
            }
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
