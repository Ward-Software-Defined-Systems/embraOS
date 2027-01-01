use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use parking_lot::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use tracing::{info, warn};

use uuid::Uuid;

use crate::engine::backend::{
    Engine, EngineConfig, PartitionId, StorageBackend, WriteBatchWrapper,
};
use crate::engine::bitmap::{AcceleratorConfig, ScanAccelerator};
use crate::error::AppError;
use crate::index::IndexManager;
use crate::replication::{Replicated, Replication};

/// Memory configuration for the storage backend.
/// Prevents unbounded memory growth under sustained write load.
pub struct MemoryConfig {
    /// Unified block + blob cache size (default: 64 MiB)
    pub cache_size: u64,
    /// Total memory cap for all write buffers across all partitions (default: 64 MiB)
    pub max_write_buffer_size: u64,
    /// Per-partition memtable size limit (default: 8 MiB)
    pub max_memtable_size: u32,
    /// Number of background flush worker threads (default: 2)
    pub flush_workers: usize,
    /// Number of background compaction worker threads (default: 2)
    pub compaction_workers: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        MemoryConfig {
            cache_size: 64 * 1024 * 1024,
            max_write_buffer_size: 64 * 1024 * 1024,
            max_memtable_size: 8 * 1024 * 1024,
            flush_workers: 2,
            compaction_workers: 2,
        }
    }
}

/// Shards of the per-document write lock. A writer hashes (collection, id)
/// to one shard and holds it from the read that decides its write to the
/// commit, so two writers of one document never both read the same
/// revision: the second sees the first's commit, and a stale `_rev` is a
/// conflict instead of a lost update with orphaned index keys (embraOS #64).
///
/// The space is global across collections, so its size bounds how much of
/// it one multi-shard holder takes: `n` ids cover `S·(1 − e^(−n/S))` of `S`
/// shards. At 256, each 256-document chunk of a by-query mutation held 63%
/// of every writer's shards for the length of its commit — a TTL sweep was
/// a rolling write stall across unrelated collections — and ~1,570 custom
/// ids in one bulk insert took all of them. At 65,536 (one byte per
/// `parking_lot::Mutex`, 64 KiB in all) a chunk covers 0.4%, a 500-id bulk
/// insert 0.8%, the 10,000-id maximum 14%.
pub(crate) const WRITE_SHARDS: usize = 65_536;

/// Atomic document counters per collection — O(1) doc count reads.
pub struct DocCounters {
    counts: RwLock<HashMap<String, AtomicI64>>,
}

impl Default for DocCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl DocCounters {
    pub fn new() -> Self {
        DocCounters {
            counts: RwLock::new(HashMap::new()),
        }
    }

    pub fn initialize(&self, collection: &str, count: i64) {
        let mut map = self.counts.write();
        map.insert(collection.to_string(), AtomicI64::new(count));
    }

    pub fn increment(&self, collection: &str, delta: i64) {
        {
            let map = self.counts.read();
            if let Some(counter) = map.get(collection) {
                counter.fetch_add(delta, Ordering::Relaxed);
                return;
            }
        }
        // Unseeded counter (a write racing collection creation, or any path
        // the startup seed missed): dropping the delta would undercount
        // forever — count_only serves straight from these counters.
        self.counts
            .write()
            .entry(collection.to_string())
            .or_insert_with(|| AtomicI64::new(0))
            .fetch_add(delta, Ordering::Relaxed);
    }

    pub fn get(&self, collection: &str) -> i64 {
        let map = self.counts.read();
        map.get(collection)
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    pub fn remove(&self, collection: &str) {
        let mut map = self.counts.write();
        map.remove(collection);
    }
}

pub struct Storage {
    pub engine: Engine,
    pub meta: PartitionId,
    pub index_manager: IndexManager,
    pub doc_counts: DocCounters,
    pub memory_config: MemoryConfig,
    pub scan_accelerator: ScanAccelerator,
    pub engine_name: &'static str,
    /// Collections known to exist — replaces the `_meta` point read that
    /// every document op and query paid. Seeded at startup; insert happens
    /// AFTER a successful create commit, removal BEFORE the drop commit
    /// (re-inserted if that commit fails), so a miss never claims existence
    /// for a half-dropped collection. Misses fall back to `_meta`.
    pub(crate) collections: RwLock<HashSet<String>>,
    /// The collections that are being dropped. They are no more for whoever
    /// asks (`collection_exists`), though `_meta` still names them. Held for
    /// reading while that is looked up there, so that none is cached again
    /// behind its drop.
    pub(crate) dropping: RwLock<HashSet<String>>,
    /// Partition handles by name. Staleness-safe because partitions are
    /// NEVER dropped — drop_collection/drop_index empty them and reuse them
    /// on re-create (invariant noted at drop_collection).
    pub(crate) partitions: RwLock<HashMap<String, PartitionId>>,
    /// The per-document write lock, `WRITE_SHARDS` shards. A single-document
    /// write takes one shard; a bulk mutation takes the shards of its chunk
    /// in index order, each once (`lock_documents`), so no two holders wait
    /// on each other in a cycle.
    pub(crate) write_shards: Vec<Mutex<()>>,
    /// Held for reading by every write of documents, from before it looks
    /// at its collection's indexes to the end of its accelerator hook, and
    /// for writing for an instant (`between_writes`). In the locks' order it
    /// is behind the documents' shards and before the collection's journal.
    writes: RwLock<()>,
    /// Between a write's look at its collection and its beginning, for a test.
    #[cfg(test)]
    pub(crate) write_begins: crate::engine::stop::Stop,
    /// Between a drop's commit and the end of its count, for a test.
    #[cfg(test)]
    pub(crate) drop_committed: crate::engine::stop::Stop,
    /// Held while a collection is made, dropped, enabled for replication or
    /// given a TTL policy: one at a time. Before `making_indexes` in the locks' order, which is
    /// held for as long as an index is made.
    pub(crate) changing_collections: Mutex<()>,
    /// Held while an index is made, and by a drop of its collection: one at
    /// a time.
    pub(crate) making_indexes: Mutex<()>,
    /// The replicated collections (`replication`): empty unless one was
    /// enabled, and then what every write to such a collection goes through.
    pub replication: Replication,
    /// The engine's sequence as the database was opened, before anything of
    /// this run was written: what a snapshot of an earlier run is held to.
    pub opened_at: u64,
    /// Where the data lies, and how much room its filesystem has to have
    /// for a write that adds to it (`check_can_add`), in bytes. 0: any.
    data_dir: PathBuf,
    min_free: AtomicU64,
    /// Whether the last look found less room than that. The log says it
    /// where it changes.
    nearly_full: AtomicBool,
    /// What a test says is free, in place of what the filesystem says.
    #[cfg(test)]
    pub(crate) free_in_a_test: Mutex<Option<u64>>,
    /// How often commits were put on the disk (`sync`): each write to a
    /// replicated collection does it once before it is answered.
    pub(crate) syncs: AtomicU64,
}

impl Storage {
    #[allow(dead_code)]
    pub fn open(data_dir: &Path) -> Result<Self, AppError> {
        Self::open_with_config(data_dir, "rocksdb", MemoryConfig::default())
    }

    pub fn open_with_config(
        data_dir: &Path,
        engine_type: &str,
        mem: MemoryConfig,
    ) -> Result<Self, AppError> {
        info!(
            engine = engine_type,
            cache_mb = mem.cache_size / (1024 * 1024),
            write_buffer_mb = mem.max_write_buffer_size / (1024 * 1024),
            memtable_mb = mem.max_memtable_size / (1024 * 1024),
            flush_workers = mem.flush_workers,
            compaction_workers = mem.compaction_workers,
            "Opening database"
        );

        check_engine_marker(data_dir, engine_type)?;

        let engine_config = EngineConfig {
            cache_size_bytes: mem.cache_size,
            write_buffer_bytes: mem.max_write_buffer_size,
            memtable_bytes: mem.max_memtable_size,
            flush_workers: mem.flush_workers,
            compaction_workers: mem.compaction_workers,
        };

        let engine = Engine::open(engine_type, data_dir, &engine_config)?;
        let engine_name = engine.engine_name();
        let opened_at = engine.sequence();

        write_engine_marker(data_dir, engine_name)?;

        let meta = engine.create_or_open_partition("_meta")?;

        let index_manager = IndexManager::new();
        let doc_counts = DocCounters::new();
        let scan_accelerator = ScanAccelerator::new(AcceleratorConfig::default());

        let storage = Storage {
            engine,
            meta,
            index_manager,
            doc_counts,
            memory_config: mem,
            scan_accelerator,
            engine_name,
            collections: RwLock::new(HashSet::new()),
            dropping: RwLock::new(HashSet::new()),
            partitions: RwLock::new(HashMap::new()),
            write_shards: (0..WRITE_SHARDS).map(|_| Mutex::new(())).collect(),
            writes: RwLock::new(()),
            changing_collections: Mutex::new(()),
            #[cfg(test)]
            write_begins: Default::default(),
            #[cfg(test)]
            drop_committed: Default::default(),
            making_indexes: Mutex::new(()),
            replication: Replication::new(),
            opened_at,
            data_dir: data_dir.to_path_buf(),
            min_free: AtomicU64::new(0),
            nearly_full: AtomicBool::new(false),
            #[cfg(test)]
            free_in_a_test: Mutex::new(None),
            syncs: AtomicU64::new(0),
        };

        storage
            .index_manager
            .load_indexes(&storage.engine, &storage.meta)?;
        storage.initialize_doc_counts()?;
        storage.load_replication()?;

        Ok(storage)
    }

    /// The sequence of the last write (`StorageBackend::sequence`).
    pub fn sequence(&self) -> u64 {
        self.engine.sequence()
    }

    /// Check if the storage engine is in a poisoned state.
    pub fn is_poisoned(&self) -> bool {
        self.engine.is_poisoned()
    }

    fn initialize_doc_counts(&self) -> Result<(), AppError> {
        // Names first, partition opens + counts after the registry scan's
        // snapshot is released. Counts are keys-only and exact — required:
        // these counters are authoritative for count_only. This pass also
        // warms the existence and partition caches.
        for col_name in self.collection_names()? {
            let docs_partition = self.create_partition(&format!("{col_name}#docs"))?;
            let count = self.engine.count_prefix(&docs_partition, b"")? as i64;
            self.doc_counts.initialize(&col_name, count);
            self.collections.write().insert(col_name);
        }
        Ok(())
    }

    pub fn create_partition(&self, name: &str) -> Result<PartitionId, AppError> {
        if let Some(p) = self.partitions.read().get(name) {
            return Ok(p.clone());
        }
        let p = self.engine.create_or_open_partition(name)?;
        self.partitions.write().insert(name.to_string(), p.clone());
        Ok(p)
    }

    pub fn write_batch(&self) -> WriteBatchWrapper {
        self.engine.write_batch()
    }

    /// A write of documents is under way for as long as this is held: see
    /// the field.
    pub(crate) fn write_under_way(&self) -> RwLockReadGuard<'_, ()> {
        self.writes.read()
    }

    /// A write into a collection begins: [`Self::write_under_way`], and the
    /// collection is still what the write took it for. It looked before it
    /// held this (`replicated`: what `journal_of` said, or what an apply, a
    /// freeze or a seal works on), and the collection may have been dropped
    /// or enabled since. Such a write put its document into a collection
    /// that is gone, and the next one of that name held it, or past the
    /// journal of one that is replicated, where no other replica ever sees
    /// it; a freeze put its record behind the drop, and the next collection
    /// of that name was replicated, and frozen, from the next start on.
    pub(crate) fn write_into(
        &self,
        collection: &str,
        replicated: Option<&Replicated>,
    ) -> Result<RwLockReadGuard<'_, ()>, AppError> {
        #[cfg(test)]
        self.write_begins.here();
        let write = self.write_under_way();
        if !self.collection_exists(collection)? {
            return Err(AppError::CollectionNotFound(collection.to_string()));
        }
        let now = self.replication.get(collection);
        let now = now.as_deref().map(std::ptr::from_ref);
        if now != replicated.map(std::ptr::from_ref) {
            return Err(AppError::CollectionChanged(collection.to_string()));
        }
        Ok(write)
    }

    /// Wait until no write of documents is under way, and hold the next ones
    /// up while this is held. Every commit has its count, its index entries
    /// and its accelerator hook then, and what a scan of that instant finds
    /// (`StorageBackend::scan_full_from`) is what the counts say. For an
    /// instant alone, and never by whoever holds a shard or a journal.
    pub(crate) fn between_writes(&self) -> RwLockWriteGuard<'_, ()> {
        self.writes.write()
    }

    /// The shard of one document.
    pub(crate) fn shard_index(collection: &str, id: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        collection.hash(&mut hasher);
        id.hash(&mut hasher);
        (hasher.finish() % WRITE_SHARDS as u64) as usize
    }

    /// Take the shard of one document. Held by every single-document write
    /// from its read to its commit; never taken while another shard is held.
    pub(crate) fn lock_document(&self, collection: &str, id: &str) -> MutexGuard<'_, ()> {
        self.write_shards[Self::shard_index(collection, id)].lock()
    }

    /// Take the shards of many documents, in index order and each once. The
    /// order is what keeps two bulk mutations from waiting on each other:
    /// every multi-shard holder climbs the same ladder, and a single-shard
    /// holder waits on nothing while it holds its shard.
    pub(crate) fn lock_documents<'a, 'b, I>(
        &'a self,
        collection: &str,
        ids: I,
    ) -> Vec<MutexGuard<'a, ()>>
    where
        I: IntoIterator<Item = &'b str>,
    {
        let mut indexes: Vec<usize> = ids
            .into_iter()
            .map(|id| Self::shard_index(collection, id))
            .collect();
        indexes.sort_unstable();
        indexes.dedup();
        indexes
            .into_iter()
            .map(|i| self.write_shards[i].lock())
            .collect()
    }

    pub fn commit_batch(&self, batch: WriteBatchWrapper) -> Result<(), AppError> {
        self.engine.commit_batch(batch)?;
        Ok(())
    }

    /// Guard that rejects writes immediately if the storage is already poisoned.
    pub fn check_not_poisoned(&self) -> Result<(), AppError> {
        if self.is_poisoned() {
            return Err(AppError::StoragePoisoned);
        }
        Ok(())
    }

    /// The room the data directory's filesystem has to have for a write
    /// that adds to it (`--min-free-mb`), in bytes.
    pub fn set_min_free(&self, bytes: u64) {
        self.min_free.store(bytes, Ordering::Relaxed);
    }

    /// Asked before every write that adds something: the storage is not
    /// poisoned, and its filesystem has room (`set_min_free`). A delete and
    /// a drop ask `check_not_poisoned` alone, since they are how room is
    /// made.
    ///
    /// An engine is to be kept away from a full disk. fjall 2.11 drops the
    /// error of its journal's write, and where the document was past its
    /// buffer the flush behind it has nothing left to fail at: the write was
    /// answered as made, and was gone at the next start.
    pub fn check_can_add(&self) -> Result<(), AppError> {
        self.check_room_for(0)
    }

    /// `check_can_add` for a write of `bytes`, where that can be much: it has
    /// to fit above the floor. A batch asks once it knows what of it is new.
    pub fn check_room_for(&self, bytes: u64) -> Result<(), AppError> {
        self.check_free(self.min_free.load(Ordering::Relaxed), bytes)
    }

    /// Asked before a write that changes a document that is there: half of
    /// the floor is left to it, so that a client can still mark, settle and
    /// put away what it has once nothing new is taken.
    pub fn check_can_change(&self) -> Result<(), AppError> {
        self.check_free(self.min_free.load(Ordering::Relaxed) / 2, 0)
    }

    fn check_free(&self, floor: u64, bytes: u64) -> Result<(), AppError> {
        self.check_not_poisoned()?;
        if floor == 0 {
            return Ok(());
        }
        // A filesystem that does not say how much room it has is asked
        // nothing more: the write itself meets whatever is wrong with it.
        let Ok(free) = self.free() else {
            return Ok(());
        };
        let (free_mb, min_free) = (free / MIB, self.min_free.load(Ordering::Relaxed));
        let nearly_full = free < min_free;
        if self.nearly_full.swap(nearly_full, Ordering::Relaxed) != nearly_full {
            let floor_mb = min_free / MIB;
            if nearly_full {
                warn!(
                    free_mb,
                    floor_mb,
                    "The data directory's filesystem is nearly full: nothing new is stored until it \
                     has room (--min-free-mb)"
                );
            } else {
                info!(
                    free_mb,
                    floor_mb, "The data directory's filesystem has room again"
                );
            }
        }
        let needed = floor.saturating_add(bytes);
        if free < needed {
            return Err(AppError::InsufficientStorage {
                free_mb,
                needed_mb: needed.div_ceil(MIB),
            });
        }
        Ok(())
    }

    fn free(&self) -> std::io::Result<u64> {
        #[cfg(test)]
        if let Some(free) = *self.free_in_a_test.lock() {
            return Ok(free);
        }
        free_bytes(&self.data_dir)
    }

    /// Get the oldest and newest document timestamps from first/last keys.
    /// Tries UUIDv7 timestamp extraction first; falls back to reading `_received_at`.
    pub fn get_doc_time_range(
        &self,
        collection: &str,
    ) -> Result<(Option<String>, Option<String>), AppError> {
        if self.doc_counts.get(collection) <= 0 {
            return Ok((None, None));
        }

        let docs_partition = self.get_docs_partition(collection)?;

        let oldest = self
            .engine
            .first_key(&docs_partition)?
            .and_then(|k| self.key_to_timestamp(&k, &docs_partition));
        let newest = self
            .engine
            .last_key(&docs_partition)?
            .and_then(|k| self.key_to_timestamp(&k, &docs_partition));

        Ok((oldest, newest))
    }

    fn key_to_timestamp(&self, key_bytes: &[u8], partition: &PartitionId) -> Option<String> {
        let key_str = std::str::from_utf8(key_bytes).ok()?;
        if let Ok(uuid) = Uuid::parse_str(key_str)
            && let Some(ts) = uuid.get_timestamp()
        {
            let (secs, _nanos) = ts.to_unix();
            if let Some(dt) = chrono::DateTime::from_timestamp(secs as i64, 0) {
                return Some(dt.to_rfc3339());
            }
        }
        if let Ok(Some(doc_bytes)) = self.engine.get(partition, key_str.as_bytes())
            && let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&doc_bytes)
        {
            return doc
                .get("_received_at")
                .and_then(|v| v.as_str())
                .map(String::from);
        }
        None
    }

    pub fn persist(&self) -> Result<(), AppError> {
        self.engine.flush()?;
        Ok(())
    }

    /// Put every commit made so far on the disk (`StorageBackend::sync`).
    pub fn sync(&self) -> Result<(), AppError> {
        self.engine.sync()?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// How often `sync` ran.
    #[cfg(test)]
    pub(crate) fn sync_count(&self) -> u64 {
        self.syncs.load(Ordering::Relaxed)
    }
}

const MIB: u64 = 1024 * 1024;

/// The bytes an unprivileged process can still write on `dir`'s filesystem.
#[cfg(unix)]
fn free_bytes(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends in a NUL and outlives the call, and `stat` is read
    // only where the call says that it was filled.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    Ok(wide(stat.f_bavail) * wide(stat.f_frsize))
}

/// The fields of a `statvfs` are of other widths from one system to the next.
#[cfg(unix)]
fn wide(n: impl Into<u64>) -> u64 {
    n.into()
}

#[cfg(not(unix))]
fn free_bytes(_dir: &Path) -> std::io::Result<u64> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Check that the engine marker matches what the caller asked for.
/// Hard error on mismatch — never silently switch engines on existing data.
///
/// An empty marker names no engine: it is what a machine stopped before the
/// first write reached the disk left behind (versions before the durable
/// write below). It reads as absent, and `write_engine_marker` writes it
/// again with the engine now opening the directory.
fn check_engine_marker(data_dir: &Path, engine_type: &str) -> Result<(), AppError> {
    let marker = data_dir.join(".engine");
    if !marker.exists() {
        return Ok(());
    }
    let existing = std::fs::read_to_string(&marker)
        .map_err(|e| AppError::Internal(format!("Failed to read engine marker: {e}")))?;
    let existing = existing.trim();
    if existing.is_empty() {
        warn!(
            "Engine marker {} is empty (an unclean stop during the first start); it is written again as '{engine_type}'",
            marker.display()
        );
        return Ok(());
    }
    if existing != engine_type {
        return Err(AppError::Internal(format!(
            "Data directory was created with engine '{existing}' but '{engine_type}' was requested. \
             Cannot switch engines on existing data; use a different --data-dir or re-create with \
             the desired engine."
        )));
    }
    Ok(())
}

/// Write the engine marker so that it is on disk whole or not at all: the
/// name goes to `.engine.tmp`, which is fsynced and renamed over `.engine`,
/// and the directory is fsynced after the rename. A plain write left the
/// file created and empty when the machine stopped within the page cache's
/// writeback window of the first start, and the next start refused to open
/// the directory with "engine ''". A marker that already names an engine is
/// left as it is; `check_engine_marker` has compared it.
fn write_engine_marker(data_dir: &Path, engine_name: &str) -> Result<(), AppError> {
    let marker = data_dir.join(".engine");
    let internal = |what: &str, e: std::io::Error| {
        AppError::Internal(format!("Failed to write engine marker ({what}): {e}"))
    };
    match std::fs::read_to_string(&marker) {
        Ok(existing) if !existing.trim().is_empty() => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(internal("read", e)),
    }
    let tmp = data_dir.join(".engine.tmp");
    {
        let mut file = std::fs::File::create(&tmp).map_err(|e| internal("create", e))?;
        std::io::Write::write_all(&mut file, engine_name.as_bytes())
            .map_err(|e| internal("write", e))?;
        file.sync_all().map_err(|e| internal("fsync", e))?;
    }
    std::fs::rename(&tmp, &marker).map_err(|e| internal("rename", e))?;
    std::fs::File::open(data_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| internal("fsync the directory", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_counters_upsert_on_unseeded_increment() {
        let counters = DocCounters::new();
        counters.increment("logs", 1); // no initialize — must not be dropped
        counters.increment("logs", 1);
        assert_eq!(counters.get("logs"), 2);
    }

    #[test]
    fn the_engine_marker_is_written_whole_and_an_empty_one_is_rewritten() {
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join(".engine");
        // A fresh directory: the marker appears with the name, and nothing
        // is left beside it.
        write_engine_marker(tmp.path(), "fjall").unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "fjall");
        assert!(!tmp.path().join(".engine.tmp").exists());
        check_engine_marker(tmp.path(), "fjall").unwrap();
        // A marker that names an engine is kept, and another engine is
        // refused by the check, never by a silent rewrite.
        write_engine_marker(tmp.path(), "rocksdb").unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "fjall");
        let err = check_engine_marker(tmp.path(), "rocksdb").unwrap_err();
        assert!(
            err.to_string().contains("created with engine 'fjall'"),
            "{err}"
        );
        // The trace of an unclean first start, the file created and empty:
        // the check reads it as absent and the write fills it in.
        std::fs::write(&marker, "").unwrap();
        check_engine_marker(tmp.path(), "rocksdb").unwrap();
        write_engine_marker(tmp.path(), "rocksdb").unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "rocksdb");
    }

    /// A start takes the accelerator's snapshot where nothing was written
    /// after it. One more write, an update that changes no count among them,
    /// and it is rebuilt from the documents.
    #[test]
    fn a_start_takes_the_accelerators_snapshot_of_the_last_write_alone() {
        for engine in ["rocksdb", "fjall"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let open = || {
                let storage =
                    Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
                let fields = vec!["kind".to_string()];
                storage.scan_accelerator.configure_fields(fields);
                let taken =
                    storage
                        .scan_accelerator
                        .load_from_disk(tmp.path(), "_all", storage.opened_at);
                storage.scan_accelerator.set_ready(true);
                (taken, storage)
            };
            let snapshot = |storage: &Storage| {
                storage
                    .scan_accelerator
                    .persist_to_disk(
                        tmp.path(),
                        "_all",
                        storage.sequence(),
                        &|| storage.sequence(),
                        &|_| true,
                    )
                    .unwrap()
            };
            let doc = |kind: &str| serde_json::json!({"_id": "d", "kind": kind});

            let (taken, storage) = open();
            assert!(!taken, "{engine}: there is none yet");
            storage.create_collection("c").unwrap();
            storage.insert_document("c", doc("a")).unwrap();
            snapshot(&storage);
            drop(storage);

            let (taken, storage) = open();
            assert!(taken, "{engine}: nothing was written after it");
            assert_eq!(storage.scan_accelerator.positions.len(), 1);
            storage.replace_document("c", "d", doc("b")).unwrap();
            drop(storage);

            let (taken, _storage) = open();
            assert!(!taken, "{engine}: an update came after it");
            assert!(!tmp.path().join("bitmap").join("_all").exists());
        }
    }

    /// Below the floor a write that adds is refused, whatever it adds, below
    /// half of it one that changes what is there too, and what is there is
    /// read and deleted as ever: that is how room is made.
    #[test]
    fn below_the_floor_of_free_space_nothing_is_added_and_all_else_goes_on() {
        const FLOOR: u64 = 256 * MIB;
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        let has_free = |bytes: u64| *storage.free_in_a_test.lock() = Some(bytes);
        let doc = |n: u32| serde_json::json!({"_id": format!("d{n}"), "n": n});
        storage.create_collection("c").unwrap();
        for n in 1..=6 {
            storage.insert_document("c", doc(n)).unwrap();
        }
        let by_id = || storage.create_index("c", "by_id", &["_id".to_string()]);
        by_id().unwrap();
        let ttl = storage.set_ttl("c", 0, "_created_at").unwrap();

        storage.set_min_free(FLOOR);
        let filter = |of: serde_json::Value| crate::query::filter::parse_filter(&of).unwrap();
        let all = filter(serde_json::json!({}));
        let changes = || {
            let set = serde_json::json!({"$set": {"seen": 2}});
            let seen = serde_json::json!({"seen": 1});
            [
                storage.replace_document("c", "d1", doc(1)).err(),
                storage.partial_update_document("c", "d1", seen).err(),
                storage.update_by_query("c", &all, &set).err(),
            ]
        };
        let adds = || {
            [
                storage.create_collection("other").err(),
                storage.insert_document("c", doc(7)).err(),
                storage
                    .insert_document("c", serde_json::json!({"n": 7}))
                    .err(),
                storage
                    .bulk_insert_documents("c", vec![doc(8), doc(9)])
                    .err(),
                storage.create_index("c", "by_n", &["n".to_string()]).err(),
            ]
        };
        let no_room = |why: &AppError| matches!(why, AppError::InsufficientStorage { .. });
        let refused = |writes: Vec<Option<AppError>>| {
            for (n, refused) in writes.into_iter().enumerate() {
                let why = refused.expect("refused");
                assert!(no_room(&why), "write {n}: {why}");
            }
        };

        has_free(FLOOR - 1);
        refused(adds().into());
        assert!(changes().iter().all(Option::is_none));
        has_free(FLOOR / 2);
        assert!(changes().iter().all(Option::is_none));
        has_free(FLOOR / 2 - 1);
        refused(changes().into());
        refused(adds().into());
        assert_eq!(storage.get_document("c", "d1").unwrap()["seen"], 2);
        // What is there is said to be there, as ever: a client that makes
        // sure of its collections and its documents at every start goes on.
        let there = storage.create_collection("c").unwrap_err();
        assert!(matches!(there, AppError::CollectionExists(_)), "{there}");
        let there = by_id().unwrap_err();
        assert!(matches!(there, AppError::IndexExists(_)), "{there}");
        let there = storage.insert_document("c", doc(1)).unwrap_err();
        assert!(matches!(there, AppError::DocumentConflict(_)), "{there}");

        storage.delete_document("c", "d1").unwrap();
        let second = filter(serde_json::json!({"n": 2}));
        assert_eq!(storage.delete_by_query("c", &second).unwrap(), 1);
        storage.drop_index("c", "by_id").unwrap();
        assert_eq!(storage.run_ttl_cleanup("c", &ttl).unwrap(), 4);
        storage.drop_collection("c").unwrap();

        // What is written in one piece has to fit above the floor.
        has_free(FLOOR);
        storage.create_collection("c").unwrap();
        storage.insert_document("c", doc(3)).unwrap();
        let bulk = || storage.bulk_insert_documents("c", vec![doc(4), doc(5)]);
        assert!(no_room(&bulk().unwrap_err()));
        has_free(FLOOR + MIB);
        assert_eq!(bulk().unwrap().0, 2);
        // The same batch again, with no room: each is said to be there.
        has_free(0);
        let (inserted, errors) = bulk().unwrap();
        assert_eq!((inserted, errors.len()), (0, 2), "{errors:?}");
        assert!(
            errors.iter().all(|why| why.contains("already exists")),
            "{errors:?}"
        );
    }

    /// An index that is made while its collection is written to holds every
    /// document. It was filled first and registered after: what was written
    /// between the two was in it at no time, and no answer said so.
    #[test]
    fn an_index_made_beside_writes_holds_every_document() {
        for engine in ["rocksdb", "fjall"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let storage =
                Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
            storage.create_collection("c").unwrap();
            let doc = |n: usize, of: usize| serde_json::json!({"_id": format!("d{n:05}"), "n": n, "of": of});
            storage
                .bulk_insert_documents("c", (0..6000).map(|n| doc(n, 0)).collect())
                .unwrap();
            let made = std::sync::atomic::AtomicBool::new(false);
            let (before, after) = std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    // Every document goes to another value, some go away and
                    // new ones come, from before the making to after it.
                    let mut n = 0;
                    let mut last = 200;
                    while n < last {
                        storage
                            .replace_document(
                                "c",
                                &format!("d{:05}", 29 * n % 6000),
                                doc(29 * n % 6000, 1 + n % 5),
                            )
                            .ok();
                        storage
                            .delete_document("c", &format!("d{:05}", 31 * n % 6000))
                            .ok();
                        storage
                            .insert_document("c", doc(6000 + n, 1 + n % 5))
                            .unwrap();
                        n += 1;
                        if !made.load(Ordering::Acquire) {
                            last = n + 200;
                        }
                    }
                    n
                });
                while storage.collection_doc_count("c").unwrap() == 6000 {
                    std::thread::yield_now();
                }
                let before = storage.collection_doc_count("c").unwrap();
                storage
                    .create_index("c", "by_of", &["of".to_string()])
                    .unwrap();
                made.store(true, Ordering::Release);
                (before, writer.join().unwrap())
            });
            assert!(after > 200, "{engine}: {before}, {after}");
            let partition = storage
                .index_manager
                .get_index_partition("c", "by_of")
                .unwrap();
            let mut entries = Vec::new();
            storage
                .engine
                .scan_full(&partition, &mut |key, _| {
                    entries.push(key.to_vec());
                    std::ops::ControlFlow::Continue(())
                })
                .unwrap();
            let mut wanted: Vec<_> = storage
                .scan_all_documents("c")
                .unwrap()
                .iter()
                .map(|doc| {
                    crate::index::secondary::make_compound_index_key(
                        &[&doc["of"]],
                        doc["_id"].as_str().unwrap(),
                    )
                })
                .collect();
            wanted.sort();
            assert_eq!(entries.len(), wanted.len(), "{engine}");
            assert!(
                entries == wanted,
                "{engine}: the entries are the documents'"
            );
        }
    }

    /// An index whose making fails is one that was never made, and what a
    /// making that was cut short left in its partition is in no later one.
    #[test]
    fn a_making_of_an_index_that_ended_early_leaves_nothing_of_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        // More than one batch of the making takes.
        let docs = (0..1500).map(|n| serde_json::json!({"n": n})).collect();
        storage.bulk_insert_documents("c", docs).unwrap();
        let partition = storage.create_partition("c#idx#by_n").unwrap();
        let docs = storage.get_docs_partition("c").unwrap();
        let write = |to: &PartitionId, key: &[u8]| {
            let mut batch = storage.write_batch();
            batch.insert(to, key, b"no document").unwrap();
            storage.commit_batch(batch).unwrap();
        };
        write(&docs, b"zz");

        let make = || storage.create_index("c", "by_n", &["n".to_string()]);
        make().unwrap_err();
        assert!(storage.list_indexes("c").unwrap().is_empty());
        let entries = || storage.engine.count_prefix(&partition, b"").unwrap();
        assert_eq!(entries(), 0);
        // Nothing keeps it any more either.
        storage
            .insert_document("c", serde_json::json!({"n": 3}))
            .unwrap();
        assert_eq!(entries(), 0);

        let mut batch = storage.write_batch();
        batch.remove(&docs, b"zz").unwrap();
        storage.commit_batch(batch).unwrap();
        write(&partition, b"left behind\x00d");
        make().unwrap();
        assert_eq!(entries(), 1501);
    }

    /// A value that is too long for an index's key on fjall is an error: the
    /// library panics on it. An index that is made over one is one that was
    /// never made, and nothing of it stands in the way of the document.
    #[test]
    fn a_value_too_long_for_an_index_is_refused_and_leaves_no_index_behind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        let long = |id: &str| serde_json::json!({"_id": id, "text": "x".repeat(70_000)});
        storage.insert_document("c", long("a")).unwrap();
        let make = || storage.create_index("c", "by_text", &["text".to_string()]);
        let too_long = |e: AppError| assert!(matches!(e, AppError::InvalidDocument(_)), "{e}");
        too_long(make().unwrap_err());
        assert!(storage.list_indexes("c").unwrap().is_empty());
        storage.replace_document("c", "a", long("a")).unwrap();
        storage.delete_document("c", "a").unwrap();

        make().unwrap();
        too_long(storage.insert_document("c", long("a")).unwrap_err());
        assert_eq!(storage.collection_doc_count("c").unwrap(), 0);
        storage
            .insert_document("c", serde_json::json!({"text": "short"}))
            .unwrap();
    }

    /// Whoever's write was under way as an index was made or dropped knows
    /// the indexes as they were: a new one waits for it, and one that is made
    /// again under a dropped one's name holds nothing of it.
    #[test]
    fn a_write_under_way_meets_the_making_and_the_dropping_of_an_index() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        let make = |field: &str| {
            storage
                .create_index("c", "by_it", &[field.to_string()])
                .unwrap()
        };
        let insert = |a: u32, b: u32| {
            let doc = serde_json::json!({"a": a, "b": b});
            drop(storage.insert_document("c", doc).unwrap());
        };
        let staged = &storage.index_manager.entries_staged;
        staged.between(|| insert(1, 2), || drop(make("a")));
        let found = |field: &str| {
            let request = crate::query::aggregate::AggregateRequest {
                pipeline: vec![serde_json::json!({"$group": {"_id": field, "n": {"$count": {}}}})],
            };
            let found = crate::query::aggregate::execute_aggregate(&storage, "c", &request);
            let found = found.unwrap();
            assert_eq!(found.index_used.as_deref(), Some("by_it"));
            serde_json::json!(found.docs)
        };
        assert_eq!(found("a"), serde_json::json!([{"_id": 1, "n": 1}]));
        let another = || {
            storage.drop_index("c", "by_it").unwrap();
            make("b");
        };
        staged.between(|| insert(3, 4), another);
        assert_eq!(
            found("b"),
            serde_json::json!([{"_id": 2, "n": 1}, {"_id": 4, "n": 1}])
        );
    }

    /// A drop takes every document with it: one whose write is under way is
    /// waited for, and one whose write had looked at the collection and not
    /// begun is not written. Either stayed behind the drop, and the next
    /// collection of the name held it, and counted it or not.
    #[test]
    fn a_drop_leaves_no_document_of_a_write_beside_it() {
        for engine in ["fjall", "rocksdb"] {
            if cfg!(not(feature = "rocksdb")) && engine == "rocksdb" {
                continue;
            }
            if cfg!(not(feature = "fjall")) && engine == "fjall" {
                continue;
            }
            let tmp = tempfile::TempDir::new().unwrap();
            let storage =
                Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
            let id_of = |n: u32| serde_json::json!({"_id": format!("d{n}"), "a": n});
            let holds = || {
                let mut ids = Vec::new();
                let mut note = |doc: serde_json::Value| {
                    ids.push(doc["_id"].as_str().unwrap().to_string());
                    std::ops::ControlFlow::Continue(())
                };
                storage.for_each_document("c", &mut note).unwrap();
                (ids, storage.collection_doc_count("c").unwrap())
            };
            let again = || {
                storage.drop_collection("c").unwrap();
                storage.create_collection("c").unwrap();
            };

            storage.create_collection("c").unwrap();
            let under_way = &storage.index_manager.entries_staged;
            under_way.between(
                || drop(storage.insert_document("c", id_of(1)).unwrap()),
                again,
            );
            assert_eq!(
                holds(),
                (vec![], 0),
                "{engine}: under way as it was dropped"
            );

            let begins = &storage.write_begins;
            let refused = |result: Result<serde_json::Value, AppError>| {
                let gone = matches!(&result, Err(AppError::CollectionNotFound(c)) if c == "c");
                assert!(gone, "{engine}: {result:?}");
            };
            begins.until(
                || refused(storage.insert_document("c", id_of(2))),
                || storage.drop_collection("c").unwrap(),
            );
            storage.create_collection("c").unwrap();
            assert_eq!(
                holds(),
                (vec![], 0),
                "{engine}: not begun as it was dropped"
            );

            // Into the one that was made since it goes as any write does,
            // and is counted once.
            begins.until(
                || drop(storage.insert_document("c", id_of(3)).unwrap()),
                again,
            );
            assert_eq!(holds(), (vec!["d3".to_string()], 1), "{engine}");

            // A write that changes a document reads it once it has begun: the
            // one it was asked about went with the collection, and its next
            // revision is not written into the one of that name there is now.
            type Change = fn(&Storage) -> Result<(), AppError>;
            let changes: [(&str, Change); 3] = [
                ("a replace", |storage| {
                    let doc = serde_json::json!({"a": 5});
                    storage.replace_document("c", "d4", doc).map(drop)
                }),
                ("an update", |storage| {
                    let patch = serde_json::json!({"a": 6});
                    storage.partial_update_document("c", "d4", patch).map(drop)
                }),
                ("a delete", |storage| storage.delete_document("c", "d4")),
            ];
            for (what, change) in changes {
                storage.insert_document("c", id_of(4)).unwrap();
                begins.until(
                    || {
                        let told = change(&storage);
                        let gone =
                            matches!(&told, Err(AppError::DocumentNotFound(id)) if id == "d4");
                        assert!(gone, "{engine}, {what}: {told:?}");
                    },
                    again,
                );
                assert_eq!(holds(), (vec![], 0), "{engine}, {what}");
            }
        }
    }

    /// A collection that is being dropped is no more for whoever asks: its
    /// row and the list of them all named it until the drop's commit. And
    /// that commit is one write with the end of its count: a group by an
    /// index counts on an instant between two writes, and read a count of
    /// documents that were gone.
    #[test]
    fn a_drop_is_one_write_and_its_collection_is_gone_from_its_first_step_on() {
        for engine in ["fjall", "rocksdb"] {
            if cfg!(not(feature = "rocksdb")) && engine == "rocksdb" {
                continue;
            }
            if cfg!(not(feature = "fjall")) && engine == "fjall" {
                continue;
            }
            let tmp = tempfile::TempDir::new().unwrap();
            let storage =
                Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
            storage.replication.set_on(true);
            for name in ["c", "stays"] {
                storage.create_collection(name).unwrap();
                let all = crate::replication::Admit::All;
                storage.enable_replication(name, all, None, None).unwrap();
            }
            for n in 0..3 {
                let doc = serde_json::json!({"_id": format!("d{n}")});
                storage.insert_document("c", doc).unwrap();
            }
            let listed = || -> Vec<String> {
                let listed = storage.list_collections().unwrap();
                let listed: Vec<String> = listed.into_iter().map(|row| row.name).collect();
                assert_eq!(storage.replicated_collections(), listed, "{engine}");
                listed
            };
            assert_eq!(listed(), ["c", "stays"], "{engine}");
            std::thread::scope(|scope| {
                // The drop waits for it.
                let under_way = storage.write_under_way();
                let dropped = scope.spawn(|| {
                    storage.drop_committed.between(
                        || storage.drop_collection("c").unwrap(),
                        || {
                            let _between = storage.between_writes();
                            let docs = storage.get_docs_partition("c").unwrap();
                            let mut there = 0;
                            let mut count = |_: &[u8], _: &[u8]| {
                                there += 1;
                                std::ops::ControlFlow::Continue(())
                            };
                            storage.engine.scan_full(&docs, &mut count).unwrap();
                            let counted = storage.collection_doc_count("c").unwrap();
                            assert_eq!((there, counted), (0, 0), "{engine}");
                        },
                    );
                });
                while !storage.dropping.read().contains("c") && !dropped.is_finished() {
                    std::thread::yield_now();
                }
                assert_eq!(listed(), ["stays"], "{engine}");
                let row = storage.get_collection_info("c").map(|row| row.name);
                let gone = matches!(&row, Err(AppError::CollectionNotFound(c)) if c == "c");
                assert!(gone, "{engine}: {row:?}");
                drop(under_way);
            });
            assert_eq!(listed(), ["stays"], "{engine}");
        }
    }

    /// A document that is there and cannot be read is an error to a query,
    /// whichever way it is answered: an answer without it read as whole.
    #[test]
    fn no_query_passes_over_a_document_it_cannot_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        let by = vec!["a".to_string()];
        storage.create_index("c", "by_a", &by).unwrap();
        for (b, id) in ["d0", "d1"].into_iter().enumerate() {
            let doc = serde_json::json!({"_id": id, "a": 1, "b": b, "c": 1, "k": "x"});
            storage.insert_document("c", doc).unwrap();
        }
        let by_two = vec!["a".to_string(), "b".to_string()];
        storage.create_index("c", "by_a_and_b", &by_two).unwrap();
        storage
            .scan_accelerator
            .configure_fields(vec!["k".to_string()]);
        storage.scan_accelerator.rebuild_from_storage(
            "c",
            &storage
                .scan_all_documents("c")
                .unwrap()
                .into_iter()
                .map(|doc| (doc["_id"].as_str().unwrap().to_string(), doc))
                .collect::<Vec<_>>(),
        );
        // Each way there is to answer one, by what the plan calls it.
        let ask = |body: serde_json::Value| {
            let request = serde_json::from_value(body).unwrap();
            let query = crate::query::parser::parse_query(request, 1000, "c").unwrap();
            crate::query::executor::execute_query(&storage, "c", &query)
        };
        let first = ask(serde_json::json!({"limit": 1})).unwrap();
        let behind = first.next_cursor.expect("a second page");
        let (a, rest) = (
            serde_json::json!({"a": 1}),
            serde_json::json!({"a": 1, "c": 1}),
        );
        let bodies = [
            serde_json::json!({"filter": a}),
            serde_json::json!({"filter": rest}),
            serde_json::json!({"filter": a, "sort": [{"b": "asc"}]}),
            serde_json::json!({"filter": rest, "sort": [{"b": "asc"}]}),
            serde_json::json!({"filter": a, "sort": [{"c": "asc"}]}),
            serde_json::json!({"filter": rest, "count_only": true}),
            serde_json::json!({"filter": {"$or": [a, {"a": 2}]}}),
            serde_json::json!({"filter": {"$or": [a, {"a": 2}]}, "sort": [{"c": "asc"}]}),
            serde_json::json!({"filter": {"k": "x"}}),
            serde_json::json!({"filter": {"k": "x", "c": 1}}),
            serde_json::json!({"filter": {"k": "x", "c": 1}, "count_only": true}),
            serde_json::json!({"filter": {"c": 1}}),
            serde_json::json!({"limit": 10, "cursor": behind}),
        ];
        let docs = storage.get_docs_partition("c").unwrap();
        let put = |bytes: Option<&[u8]>| {
            let mut batch = storage.write_batch();
            match bytes {
                Some(bytes) => batch.insert(&docs, b"d1", bytes).unwrap(),
                None => batch.remove(&docs, b"d1").unwrap(),
            }
            storage.commit_batch(batch).unwrap();
        };
        let found = |answer: crate::query::executor::QueryResult| {
            (answer.docs.len() as u64).max(answer.total_count.unwrap_or(0))
        };
        let mut ways = std::collections::BTreeSet::new();
        for body in &bodies {
            let whole = ask(body.clone()).unwrap();
            ways.insert(whole.scan_strategy.clone().or(whole.index_used.clone()));
            let all = if body["cursor"].is_null() { 2 } else { 1 };
            assert_eq!(found(whole), all, "{body}");
        }
        assert!(ways.len() >= 5, "{ways:?}");
        put(Some(b"{\"a\": 1, \"cut"));
        assert!(storage.scan_all_documents("c").is_err());
        // The server's fault, and not the request's.
        for body in &bodies {
            let refused = ask(body.clone()).err();
            assert!(matches!(refused, Some(AppError::Internal(_))), "{body}");
        }
        // One that went since the index was read is none there is.
        put(None);
        for body in &bodies {
            let docs = ask(body.clone()).unwrap().docs.len() as u64;
            assert!(docs <= 1, "{body}");
        }
    }

    /// Replication is enabled between two writes: what is written is in the
    /// journal, or it is not written. A document of a write that had taken
    /// the collection for one that is not replicated was in no change, and no
    /// other replica ever held it.
    #[test]
    fn an_enabling_leaves_no_document_outside_the_journal() {
        use crate::replication::Admit;
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = if cfg!(feature = "fjall") {
            "fjall"
        } else {
            "rocksdb"
        };
        let storage =
            Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
        storage.replication.set_on(true);
        let insert = |c: &str| storage.insert_document(c, serde_json::json!({"a": 1}));
        let enable = |c: &str| storage.enable_replication(c, Admit::All, None, None);

        storage.create_collection("c").unwrap();
        storage.write_begins.until(
            || {
                let refused = insert("c");
                let changed = matches!(&refused, Err(AppError::CollectionChanged(c)) if c == "c");
                assert!(changed, "{refused:?}");
            },
            || drop(enable("c").unwrap()),
        );
        assert_eq!(storage.collection_doc_count("c").unwrap(), 0);
        insert("c").unwrap();
        assert_eq!(storage.changes_after("c", 0, 10).unwrap().changes.len(), 1);

        // One that is under way is waited for, and the collection is not
        // empty then.
        storage.create_collection("d").unwrap();
        storage.index_manager.entries_staged.between(
            || drop(insert("d").unwrap()),
            || {
                let refused = enable("d");
                let holds = matches!(&refused, Err(AppError::InvalidReplication(why)) if why.contains("holds documents"));
                assert!(holds, "{refused:?}");
            },
        );
        assert_eq!(storage.collection_doc_count("d").unwrap(), 1);
    }

    /// Of two that make one collection at once one makes it. Both did, and
    /// the count of the second took the place of what was counted since.
    #[test]
    fn of_two_that_make_a_collection_one_makes_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = if cfg!(feature = "fjall") {
            "fjall"
        } else {
            "rocksdb"
        };
        let storage =
            Storage::open_with_config(tmp.path(), engine, MemoryConfig::default()).unwrap();
        for n in 0..40 {
            let name = format!("c{n}");
            let start = std::sync::Barrier::new(4);
            let made = std::thread::scope(|scope| {
                let make = || {
                    start.wait();
                    let made = storage.create_collection(&name).is_ok();
                    if made {
                        storage
                            .insert_document(&name, serde_json::json!({"a": 1}))
                            .unwrap();
                    }
                    u32::from(made)
                };
                let makers: Vec<_> = (0..4).map(|_| scope.spawn(make)).collect();
                makers
                    .into_iter()
                    .map(|maker| maker.join().unwrap())
                    .sum::<u32>()
            });
            let counted = storage.collection_doc_count(&name).unwrap();
            assert_eq!((made, counted), (1, 1), "{name}");
        }
    }

    /// A query that was planned by an index, and by a compound one, is asked
    /// again where the index is dropped before it is read. It found nothing,
    /// or no partition.
    #[test]
    fn a_query_whose_index_is_dropped_under_it_is_planned_again() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        let doc = serde_json::json!({"a": 1, "b": 2});
        storage.insert_document("c", doc.clone()).unwrap();
        for fields in [
            vec!["a".to_string()],
            vec!["a".to_string(), "b".to_string()],
        ] {
            storage.create_index("c", "by_it", &fields).unwrap();
            let filter = crate::query::filter::parse_filter(&doc).unwrap();
            let query = crate::query::parser::ParsedQuery {
                filter: Some(filter),
                sort: vec![],
                limit: 10,
                offset: 0,
                fields: None,
                count_only: false,
                cursor: None,
            };
            let ask = || crate::query::executor::execute_query(&storage, "c", &query).unwrap();
            assert_eq!(ask().index_used.as_deref(), Some("by_it"));
            let found = Mutex::new(None);
            storage.index_manager.query_planned.until(
                || *found.lock() = Some(ask()),
                || storage.drop_index("c", "by_it").unwrap(),
            );
            let found = found.into_inner().unwrap();
            assert_eq!(
                (found.docs.len(), found.index_used),
                (1, None),
                "{fields:?}"
            );
        }
    }

    /// The hooks of the writes before a drop come before the drop's: one that
    /// came after it brought its document back, into the collection that was
    /// made next under the name.
    #[test]
    fn a_dropped_collection_leaves_nothing_in_the_accelerator() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        let accelerator = &storage.scan_accelerator;
        accelerator.configure_fields(vec!["n".into()]);
        accelerator.set_ready(true);
        let insert = || drop(storage.insert_document("c", serde_json::json!({"n": 1})));
        accelerator
            .before_a_hook
            .between(insert, || storage.drop_collection("c").unwrap());
        storage.create_collection("c").unwrap();
        let held = accelerator.count_by_field("c", "n", None).unwrap();
        assert!(held.is_empty(), "{held:?}");
    }

    /// The hook of an insert comes before that of an update that finds the
    /// document right behind the insert's commit. The other way round the
    /// accelerator held the document under the value it had first.
    #[test]
    fn the_accelerator_is_told_of_a_documents_writes_in_their_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        storage.create_collection("c").unwrap();
        storage.scan_accelerator.configure_fields(vec!["n".into()]);
        storage.scan_accelerator.set_ready(true);
        let zero = crate::query::filter::parse_filter(&serde_json::json!({"n": 0})).unwrap();
        let count_up = || {
            let one = serde_json::json!({"$set": {"n": 1}});
            assert_eq!(storage.update_by_query("c", &zero, &one).unwrap(), 1);
        };
        let doc = || serde_json::json!({"n": 0});
        let by_itself = || drop(storage.insert_document("c", doc()).unwrap());
        let in_bulk = || drop(storage.bulk_insert_documents("c", vec![doc()]).unwrap());
        let before_a_hook = &storage.scan_accelerator.before_a_hook;
        before_a_hook.between(by_itself, count_up);
        before_a_hook.between(in_bulk, count_up);
        let held = storage.scan_accelerator.count_by_field("c", "n", None);
        assert_eq!(held, Some(vec![("n1".to_string(), 2)]));
    }

    #[test]
    fn many_documents_lock_their_shards_in_index_order_and_each_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        // More ids than shards: several share one, and a shard taken twice
        // by one holder would deadlock it against itself.
        let ids: Vec<String> = (0..WRITE_SHARDS * 2).map(|i| format!("d{i}")).collect();
        let guards = storage.lock_documents("c", ids.iter().map(String::as_str));
        let mut indexes: Vec<usize> = ids.iter().map(|id| Storage::shard_index("c", id)).collect();
        indexes.sort_unstable();
        indexes.dedup();
        assert_eq!(guards.len(), indexes.len(), "each shard once");
        assert!(guards.len() <= WRITE_SHARDS);
        drop(guards);
        // A single document's shard is on the same ladder, and taken again
        // after the release.
        let one = storage.lock_document("c", "d0");
        drop(one);
        assert!(Storage::shard_index("c", "d0") < WRITE_SHARDS);
        assert_eq!(
            Storage::shard_index("c", "d0"),
            Storage::shard_index("c", "d0"),
            "the shard of a document is a function of its name"
        );
    }

    #[test]
    fn doc_counters_initialize_overrides_and_remove_clears() {
        let counters = DocCounters::new();
        counters.increment("logs", 5);
        counters.initialize("logs", 100); // startup seeding is authoritative
        assert_eq!(counters.get("logs"), 100);
        counters.increment("logs", -1);
        assert_eq!(counters.get("logs"), 99);
        counters.remove("logs");
        assert_eq!(counters.get("logs"), 0);
    }
}
