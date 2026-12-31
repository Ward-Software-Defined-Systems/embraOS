use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use parking_lot::{Mutex, MutexGuard, RwLock};

use tracing::{info, warn};

use uuid::Uuid;

use crate::engine::backend::{
    Engine, EngineConfig, PartitionId, StorageBackend, WriteBatchWrapper,
};
use crate::engine::bitmap::{AcceleratorConfig, ScanAccelerator};
use crate::error::AppError;
use crate::index::IndexManager;
use crate::replication::Replication;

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
    /// Partition handles by name. Staleness-safe because partitions are
    /// NEVER dropped — drop_collection/drop_index empty them and reuse them
    /// on re-create (invariant noted at drop_collection).
    pub(crate) partitions: RwLock<HashMap<String, PartitionId>>,
    /// The per-document write lock, `WRITE_SHARDS` shards. A single-document
    /// write takes one shard; a bulk mutation takes the shards of its chunk
    /// in index order, each once (`lock_documents`), so no two holders wait
    /// on each other in a cycle.
    pub(crate) write_shards: Vec<Mutex<()>>,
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
            partitions: RwLock::new(HashMap::new()),
            write_shards: (0..WRITE_SHARDS).map(|_| Mutex::new(())).collect(),
            replication: Replication::new(),
            opened_at,
            data_dir: data_dir.to_path_buf(),
            min_free: AtomicU64::new(0),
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
    /// An engine is never to meet a full disk. fjall 2.11 drops the error
    /// of its journal's write, and where the document was past its buffer
    /// the flush behind it has nothing left to fail at: the write was
    /// answered as made, and was gone at the next start.
    pub fn check_can_add(&self) -> Result<(), AppError> {
        self.check_not_poisoned()?;
        let floor = self.min_free.load(Ordering::Relaxed);
        if floor == 0 {
            return Ok(());
        }
        // A filesystem that does not say how much room it has is asked
        // nothing more: the write itself meets whatever is wrong with it.
        match free_bytes(&self.data_dir) {
            Ok(free) if free < floor => Err(AppError::InsufficientStorage {
                free_mb: free / (1024 * 1024),
                floor_mb: floor / (1024 * 1024),
            }),
            _ => Ok(()),
        }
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
                    .persist_to_disk(tmp.path(), "_all", storage.sequence())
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

    /// Below the floor a write that adds is refused, whatever it adds, and
    /// what is there is read and deleted as ever: that is how room is made.
    #[test]
    fn below_the_floor_of_free_space_nothing_is_added_and_all_else_goes_on() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage =
            Storage::open_with_config(tmp.path(), "fjall", MemoryConfig::default()).unwrap();
        let doc = |n: u32| serde_json::json!({"_id": format!("d{n}"), "n": n});
        storage.create_collection("c").unwrap();
        storage.insert_document("c", doc(1)).unwrap();
        storage.insert_document("c", doc(2)).unwrap();
        let by_id = || storage.create_index("c", "by_id", &["_id".to_string()]);
        by_id().unwrap();

        storage.set_min_free(u64::MAX);
        // What is there is said to be there, as ever: a client that makes
        // sure of its collections at every start goes on.
        let there = storage.create_collection("c").unwrap_err();
        assert!(matches!(there, AppError::CollectionExists(_)), "{there}");
        let there = by_id().unwrap_err();
        assert!(matches!(there, AppError::IndexExists(_)), "{there}");
        let all = crate::query::filter::parse_filter(&serde_json::json!({})).unwrap();
        let refused = [
            storage.create_collection("other").err(),
            storage.insert_document("c", doc(3)).err(),
            storage.replace_document("c", "d1", doc(1)).err(),
            storage
                .partial_update_document("c", "d1", serde_json::json!({"n": 7}))
                .err(),
            storage
                .update_by_query("c", &all, &serde_json::json!({"$set": {"n": 7}}))
                .err(),
            storage.create_index("c", "by_n", &["n".to_string()]).err(),
        ];
        for (n, refused) in refused.into_iter().enumerate() {
            let why = refused.expect("a write that adds is refused");
            assert!(
                matches!(why, AppError::InsufficientStorage { .. }),
                "write {n}: {why}"
            );
        }
        assert_eq!(storage.get_document("c", "d1").unwrap()["n"], 1);
        storage.delete_document("c", "d1").unwrap();
        storage.drop_collection("c").unwrap();

        storage.set_min_free(1);
        storage.create_collection("c").unwrap();
        storage.insert_document("c", doc(3)).unwrap();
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
