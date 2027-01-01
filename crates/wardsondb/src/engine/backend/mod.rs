//! Storage backend abstraction.
//!
//! WardSONDB supports two pluggable KV engines: fjall and RocksDB. This module
//! defines the [`StorageBackend`] trait plus the enum-dispatched [`Engine`] type
//! that the rest of the codebase talks to. Enum dispatch avoids propagating a
//! generic parameter through every module while still monomorphizing calls.

#[cfg(feature = "fjall")]
pub mod fjall_backend;
#[cfg(feature = "rocksdb")]
pub mod rocksdb_backend;

#[cfg(not(any(feature = "fjall", feature = "rocksdb")))]
compile_error!(
    "wardsondb needs a storage engine: build with the default features (both), \
     `--no-default-features --features fjall` or `--no-default-features --features rocksdb`"
);

use std::path::Path;

use crate::error::AppError;

#[cfg(feature = "fjall")]
pub use fjall_backend::FjallBackend;
#[cfg(feature = "rocksdb")]
pub use rocksdb_backend::RocksDbBackend;

/// Tunables passed to a backend on open. Sizes are in bytes.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub cache_size_bytes: u64,
    pub write_buffer_bytes: u64,
    pub memtable_bytes: u32,
    pub flush_workers: usize,
    pub compaction_workers: usize,
}

/// Errors returned by the storage backend.
#[derive(Debug)]
pub enum BackendError {
    /// Generic I/O or internal engine error.
    Internal(String),
    /// Engine has entered a fatal state — no more writes should be accepted.
    Poisoned(String),
    /// A key of that many bytes, past what the engine takes: only an index's
    /// is made of a client's value.
    #[cfg(feature = "fjall")]
    KeyTooLong(usize),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::Internal(m) => write!(f, "backend internal: {m}"),
            BackendError::Poisoned(m) => write!(f, "backend poisoned: {m}"),
            #[cfg(feature = "fjall")]
            BackendError::KeyTooLong(bytes) => write!(f, "a key of {bytes} bytes"),
        }
    }
}

impl std::error::Error for BackendError {}

impl From<BackendError> for AppError {
    fn from(e: BackendError) -> Self {
        match e {
            BackendError::Poisoned(msg) => {
                tracing::error!(
                    error = %msg,
                    "FATAL: Storage engine poisoned — background worker failed. \
                     All writes will be rejected. Restart required."
                );
                AppError::StoragePoisoned
            }
            BackendError::Internal(msg) => {
                tracing::error!(error = %msg, "Storage engine error");
                AppError::Internal(format!("Storage error: {msg}"))
            }
            #[cfg(feature = "fjall")]
            BackendError::KeyTooLong(bytes) => AppError::InvalidDocument(format!(
                "an indexed value is too long: its entry has {bytes} bytes, and the storage \
                 engine takes 65535 at most"
            )),
        }
    }
}

pub type BackendResult<T> = Result<T, BackendError>;

/// Visitor over borrowed key/value slices for the `scan_*` methods. Return
/// `ControlFlow::Break(())` to stop the scan early. The slices are only valid
/// for the duration of the call — copy what you keep.
pub type ScanVisitor<'a> = dyn FnMut(&[u8], &[u8]) -> std::ops::ControlFlow<()> + 'a;

/// Opaque handle to a partition (fjall partition / RocksDB column family).
///
/// Clone is cheap — both variants wrap an Arc-like internal handle.
#[derive(Clone)]
pub enum PartitionId {
    #[cfg(feature = "fjall")]
    Fjall(::fjall::TxPartitionHandle),
    #[cfg(feature = "rocksdb")]
    RocksDb {
        db: std::sync::Arc<::rust_rocksdb::DB>,
        cf_name: std::sync::Arc<str>,
    },
}

/// Atomic write batch. All staged mutations commit together.
///
/// For fjall we use `Batch` (non-serialized but atomic on commit) rather than
/// `WriteTransaction` — the transaction type borrows a `MutexGuard` from the
/// keyspace, which would force a lifetime parameter all the way up through
/// `Storage`. WardSONDB never uses read-modify-write inside a transaction, so
/// the weaker atomicity of `Batch` is sufficient.
///
/// RocksDB resolves the CF handle per staged key. A stage-then-resolve-once
/// design was tried and REVERTED on bench evidence: buffering (key, value)
/// pairs before the WriteBatch double-copied every payload and cost
/// bulk_insert_500 +33%, while the name-hash lookups it saved measure in
/// microseconds per batch. Don't reintroduce staging without a bench win.
pub enum WriteBatchWrapper {
    #[cfg(feature = "fjall")]
    Fjall(::fjall::Batch),
    #[cfg(feature = "rocksdb")]
    RocksDb {
        batch: ::rust_rocksdb::WriteBatch,
        db: std::sync::Arc<::rust_rocksdb::DB>,
    },
}

/// The longest key fjall takes.
#[cfg(feature = "fjall")]
const FJALL_KEY_MAX: usize = u16::MAX as usize;

impl WriteBatchWrapper {
    // Both failure arms are unreachable today (nothing drops a CF, one engine
    // per process) — surfaced as BackendError rather than a mid-batch abort so
    // an eventual violation fails the request, not the process.
    pub fn insert(
        &mut self,
        partition: &PartitionId,
        key: &[u8],
        value: &[u8],
    ) -> BackendResult<()> {
        match (self, partition) {
            #[cfg(feature = "fjall")]
            (WriteBatchWrapper::Fjall(batch), PartitionId::Fjall(handle)) => {
                // The library asserts it, and the request would end in a panic.
                if key.len() > FJALL_KEY_MAX {
                    return Err(BackendError::KeyTooLong(key.len()));
                }
                batch.insert(handle.inner(), key, value);
                Ok(())
            }
            #[cfg(feature = "rocksdb")]
            (WriteBatchWrapper::RocksDb { batch, db }, PartitionId::RocksDb { cf_name, .. }) => {
                let cf = db.cf_handle(cf_name).ok_or_else(|| {
                    BackendError::Internal(format!(
                        "column family '{cf_name}' missing at batch insert"
                    ))
                })?;
                batch.put_cf(&cf, key, value);
                Ok(())
            }
            #[cfg(all(feature = "fjall", feature = "rocksdb"))]
            _ => Err(BackendError::Internal(
                "WriteBatchWrapper / PartitionId backend mismatch".to_string(),
            )),
        }
    }

    pub fn remove(&mut self, partition: &PartitionId, key: &[u8]) -> BackendResult<()> {
        match (self, partition) {
            #[cfg(feature = "fjall")]
            (WriteBatchWrapper::Fjall(batch), PartitionId::Fjall(handle)) => {
                // One that is too long was never put in.
                if key.len() <= FJALL_KEY_MAX {
                    batch.remove(handle.inner(), key);
                }
                Ok(())
            }
            #[cfg(feature = "rocksdb")]
            (WriteBatchWrapper::RocksDb { batch, db }, PartitionId::RocksDb { cf_name, .. }) => {
                let cf = db.cf_handle(cf_name).ok_or_else(|| {
                    BackendError::Internal(format!(
                        "column family '{cf_name}' missing at batch remove"
                    ))
                })?;
                batch.delete_cf(&cf, key);
                Ok(())
            }
            #[cfg(all(feature = "fjall", feature = "rocksdb"))]
            _ => Err(BackendError::Internal(
                "WriteBatchWrapper / PartitionId backend mismatch".to_string(),
            )),
        }
    }
}

/// Collect every key in a partition, values never copied. Used by the DDL
/// paths that stage whole-partition deletes; a mid-scan engine error aborts
/// the caller instead of truncating the key set.
pub(crate) fn collect_keys(
    engine: &Engine,
    partition: &PartitionId,
) -> BackendResult<Vec<Vec<u8>>> {
    let mut keys = Vec::new();
    engine.scan_full(partition, &mut |k, _| {
        keys.push(k.to_vec());
        std::ops::ControlFlow::Continue(())
    })?;
    Ok(keys)
}

// ─── Trait ───────────────────────────────────────────────────────────

pub trait StorageBackend: Send + Sync {
    fn create_or_open_partition(&self, name: &str) -> BackendResult<PartitionId>;
    fn get(&self, partition: &PartitionId, key: &[u8]) -> BackendResult<Option<Vec<u8>>>;
    /// Point-get many keys, one result per key in input order. A key whose
    /// read failed has its error in its place, and is never told as one that
    /// is not there: what that means is the caller's to say (a query passes
    /// over the document, an insert must not write over it).
    fn get_many(
        &self,
        partition: &PartitionId,
        keys: &[&[u8]],
    ) -> BackendResult<Vec<BackendResult<Option<Vec<u8>>>>>;
    /// Visit every pair with the given prefix in ascending key order, without
    /// materializing anything.
    ///
    /// Contract for all four `scan_*` methods:
    /// - One consistent view per call (fjall: one `read_tx` snapshot; RocksDB:
    ///   one iterator pin), held for the duration of the call.
    /// - Keys/values are borrowed; entries the visitor skips are never copied.
    /// - The visitor MAY read re-entrantly through `get`/`get_many` or a
    ///   nested scan on the same engine (interleaved hydration — pinned by
    ///   `scan_visitor_reentrant_reads` below; fjall's `read_tx` is a
    ///   lock-free snapshot capture and its point reads bypass tx machinery).
    ///   It MUST NOT commit write batches — mutation paths collect their
    ///   matches first and write after the scan returns.
    /// - A mid-iteration engine error returns `Err` like `count_prefix` does,
    ///   never a silent truncation.
    fn scan_prefix(
        &self,
        partition: &PartitionId,
        prefix: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()>;
    /// Visit keys `start <= k < end` ascending. `start >= end` visits nothing
    /// (guarded — fjall's RangeBounds panics on an inverted range).
    fn scan_range(
        &self,
        partition: &PartitionId,
        start: &[u8],
        end: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()>;
    /// Visit the same half-open key set `start <= k < end` DESCENDING,
    /// starting from the largest key strictly below `end`.
    fn scan_range_rev(
        &self,
        partition: &PartitionId,
        start: &[u8],
        end: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()>;
    /// Visit the whole partition in ascending key order.
    fn scan_full(&self, partition: &PartitionId, visit: &mut ScanVisitor<'_>) -> BackendResult<()> {
        self.scan_full_from(partition, &mut || (), visit)
    }
    /// `scan_full` over the partition as it stands when `made` is called:
    /// what is committed after that call is not visited.
    fn scan_full_from(
        &self,
        partition: &PartitionId,
        made: &mut dyn FnMut(),
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()>;
    /// Count keys with the given prefix without materializing keys or
    /// values. Exact, under `scan_prefix`'s snapshot semantics; an empty
    /// prefix counts the whole partition. Iteration errors surface as `Err`.
    fn count_prefix(&self, partition: &PartitionId, prefix: &[u8]) -> BackendResult<u64>;
    /// Count keys `start <= k < end` without materializing. `start >= end`
    /// counts zero (guarded — an inverted range must not reach the engine).
    fn count_range(&self, partition: &PartitionId, start: &[u8], end: &[u8]) -> BackendResult<u64>;
    fn first_key(&self, partition: &PartitionId) -> BackendResult<Option<Vec<u8>>>;
    fn last_key(&self, partition: &PartitionId) -> BackendResult<Option<Vec<u8>>>;
    fn write_batch(&self) -> WriteBatchWrapper;
    fn commit_batch(&self, batch: WriteBatchWrapper) -> BackendResult<()>;
    fn is_poisoned(&self) -> bool;
    /// A number that grows with every commit and with nothing else, and is
    /// after a restart what it was before it, unless commits were lost or
    /// made since: two equal numbers are one state of the data.
    fn sequence(&self) -> u64;
    fn flush(&self) -> BackendResult<()>;
    /// Put every commit made so far on the disk: when this returns, a power
    /// cut loses none of them. `flush` hands them to the operating system
    /// and stops there. A write that another database is told of (a change
    /// of a replicated collection) is answered after this.
    fn sync(&self) -> BackendResult<()>;
    fn engine_name(&self) -> &'static str;
}

// ─── Engine enum (delegating dispatch) ───────────────────────────────

pub enum Engine {
    #[cfg(feature = "fjall")]
    Fjall(FjallBackend),
    #[cfg(feature = "rocksdb")]
    RocksDb(RocksDbBackend),
}

impl Engine {
    pub fn open(engine_type: &str, path: &Path, config: &EngineConfig) -> BackendResult<Self> {
        match engine_type {
            #[cfg(feature = "fjall")]
            "fjall" => Ok(Engine::Fjall(FjallBackend::open(path, config)?)),
            #[cfg(feature = "rocksdb")]
            "rocksdb" => Ok(Engine::RocksDb(RocksDbBackend::open(path, config)?)),
            #[cfg(not(feature = "fjall"))]
            "fjall" => Err(not_compiled_in("fjall")),
            #[cfg(not(feature = "rocksdb"))]
            "rocksdb" => Err(not_compiled_in("rocksdb")),
            other => Err(BackendError::Internal(format!(
                "Unknown storage engine '{other}' (expected 'rocksdb' or 'fjall')"
            ))),
        }
    }
}

/// The error for an engine this build left out: it names the cargo
/// feature that brings it back.
#[cfg(not(all(feature = "fjall", feature = "rocksdb")))]
fn not_compiled_in(engine: &str) -> BackendError {
    BackendError::Internal(format!(
        "Storage engine '{engine}' is not compiled into this build (cargo feature `{engine}`)"
    ))
}

impl StorageBackend for Engine {
    fn create_or_open_partition(&self, name: &str) -> BackendResult<PartitionId> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.create_or_open_partition(name),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.create_or_open_partition(name),
        }
    }
    fn get(&self, partition: &PartitionId, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.get(partition, key),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.get(partition, key),
        }
    }
    fn get_many(
        &self,
        partition: &PartitionId,
        keys: &[&[u8]],
    ) -> BackendResult<Vec<BackendResult<Option<Vec<u8>>>>> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.get_many(partition, keys),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.get_many(partition, keys),
        }
    }
    fn scan_prefix(
        &self,
        partition: &PartitionId,
        prefix: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.scan_prefix(partition, prefix, visit),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.scan_prefix(partition, prefix, visit),
        }
    }
    fn scan_range(
        &self,
        partition: &PartitionId,
        start: &[u8],
        end: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.scan_range(partition, start, end, visit),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.scan_range(partition, start, end, visit),
        }
    }
    fn scan_range_rev(
        &self,
        partition: &PartitionId,
        start: &[u8],
        end: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.scan_range_rev(partition, start, end, visit),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.scan_range_rev(partition, start, end, visit),
        }
    }
    fn scan_full_from(
        &self,
        partition: &PartitionId,
        made: &mut dyn FnMut(),
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.scan_full_from(partition, made, visit),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.scan_full_from(partition, made, visit),
        }
    }
    fn count_prefix(&self, partition: &PartitionId, prefix: &[u8]) -> BackendResult<u64> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.count_prefix(partition, prefix),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.count_prefix(partition, prefix),
        }
    }
    fn count_range(&self, partition: &PartitionId, start: &[u8], end: &[u8]) -> BackendResult<u64> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.count_range(partition, start, end),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.count_range(partition, start, end),
        }
    }
    fn first_key(&self, partition: &PartitionId) -> BackendResult<Option<Vec<u8>>> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.first_key(partition),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.first_key(partition),
        }
    }
    fn last_key(&self, partition: &PartitionId) -> BackendResult<Option<Vec<u8>>> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.last_key(partition),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.last_key(partition),
        }
    }
    fn write_batch(&self) -> WriteBatchWrapper {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.write_batch(),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.write_batch(),
        }
    }
    fn commit_batch(&self, batch: WriteBatchWrapper) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.commit_batch(batch),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.commit_batch(batch),
        }
    }
    fn is_poisoned(&self) -> bool {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.is_poisoned(),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.is_poisoned(),
        }
    }
    fn sequence(&self) -> u64 {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.sequence(),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.sequence(),
        }
    }
    fn flush(&self) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.flush(),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.flush(),
        }
    }
    fn sync(&self) -> BackendResult<()> {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.sync(),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.sync(),
        }
    }
    fn engine_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "fjall")]
            Engine::Fjall(b) => b.engine_name(),
            #[cfg(feature = "rocksdb")]
            Engine::RocksDb(b) => b.engine_name(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::ControlFlow;

    type KvPair = (Vec<u8>, Vec<u8>);

    fn test_engine_config() -> EngineConfig {
        EngineConfig {
            cache_size_bytes: 8 * 1024 * 1024,
            write_buffer_bytes: 8 * 1024 * 1024,
            memtable_bytes: 1024 * 1024,
            flush_workers: 1,
            compaction_workers: 1,
        }
    }

    fn for_each_engine(f: impl Fn(&Engine)) {
        for name in ["rocksdb", "fjall"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let engine = Engine::open(name, tmp.path(), &test_engine_config()).unwrap();
            f(&engine);
        }
    }

    /// The sequence grows with a commit, stands still over reads, and is the
    /// same after a restart: what a snapshot of the data is held to.
    #[test]
    fn an_engines_sequence_is_one_state_of_its_data_across_a_restart() {
        for name in ["rocksdb", "fjall"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let engine = Engine::open(name, tmp.path(), &test_engine_config()).unwrap();
            let empty = engine.sequence();
            let written = seed(&engine);
            let full = engine.sequence();
            assert!(full > empty, "{name}: {full} after {empty}");
            assert_eq!(engine.count_prefix(&written, b"").unwrap(), 20);
            engine.create_or_open_partition("another").unwrap();
            assert_eq!(engine.sequence(), full, "{name}");
            drop((written, engine));

            let engine = Engine::open(name, tmp.path(), &test_engine_config()).unwrap();
            assert_eq!(engine.sequence(), full, "{name}: after a restart");
            let mut batch = engine.write_batch();
            let written = engine.create_or_open_partition("scan_test").unwrap();
            batch.remove(&written, b"a:00").unwrap();
            engine.commit_batch(batch).unwrap();
            assert!(engine.sequence() > full, "{name}: a delete is a write");
        }
    }

    /// A machine that stopped while fjall was making a partition left one
    /// with a `manifest` and no `levels`, and no start opened the directory
    /// from then on. It is removed, and everything that was written is
    /// there. One that holds data is not taken for it.
    #[cfg(feature = "fjall")]
    #[test]
    fn a_partition_whose_making_was_cut_short_keeps_no_start_from_opening() {
        let tmp = tempfile::TempDir::new().unwrap();
        let open = || Engine::open("fjall", tmp.path(), &test_engine_config());
        let of = |partition: &str| tmp.path().join("partitions").join(partition);
        let engine = open().unwrap();
        let written = seed(&engine);
        for name in ["half#docs", "half#idx#by_time"] {
            engine.create_or_open_partition(name).unwrap();
        }
        drop((written, engine));
        for name in ["half#docs", "half#idx#by_time"] {
            std::fs::remove_file(of(name).join("levels")).unwrap();
        }

        let engine = open().expect("the start goes on without the two");
        assert!(!of("half#docs").exists() && !of("half#idx#by_time").exists());
        let written = engine.create_or_open_partition("scan_test").unwrap();
        assert_eq!(engine.count_prefix(&written, b"").unwrap(), 20);
        let again = engine.create_or_open_partition("half#docs").unwrap();
        let mut batch = engine.write_batch();
        batch.insert(&again, b"k", b"v").unwrap();
        engine.commit_batch(batch).unwrap();
        assert_eq!(engine.get(&again, b"k").unwrap(), Some(b"v".to_vec()));
        drop((written, again, engine));

        // One that was written to is not taken for it, whether what it holds
        // is in a segment or in a journal alone.
        assert_eq!(
            std::fs::read_dir(of("scan_test").join("segments"))
                .unwrap()
                .count(),
            0
        );
        std::fs::remove_file(of("scan_test").join("levels")).unwrap();
        assert!(open().is_err(), "a journal names it");
        assert!(of("scan_test").join("manifest").exists());
        std::fs::remove_dir_all(of("scan_test")).unwrap();
        drop(open().unwrap());
        std::fs::create_dir_all(of("unknown#docs").join("segments")).unwrap();
        std::fs::write(of("unknown#docs").join("manifest"), b"").unwrap();
        std::fs::write(of("unknown#docs").join("segments").join("0"), b"data").unwrap();
        assert!(open().is_err(), "it has a segment");
        assert!(of("unknown#docs").join("manifest").exists());
    }

    /// A file that lies beside the partitions is none of the library's,
    /// which passes it over.
    #[cfg(feature = "fjall")]
    #[test]
    fn a_stray_file_beside_the_partitions_keeps_no_start_from_opening() {
        let tmp = tempfile::TempDir::new().unwrap();
        let open = || Engine::open("fjall", tmp.path(), &test_engine_config());
        drop(open().unwrap());
        std::fs::write(tmp.path().join("partitions").join(".DS_Store"), b"").unwrap();
        open().unwrap();
    }

    /// A key past what fjall takes is an error to put, where the library
    /// panics, and is nothing to remove.
    #[cfg(feature = "fjall")]
    #[test]
    fn a_key_past_what_the_engine_takes_is_an_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Engine::open("fjall", tmp.path(), &test_engine_config()).unwrap();
        let p = seed(&engine);
        let mut batch = engine.write_batch();
        let put = batch.insert(&p, &vec![b'k'; FJALL_KEY_MAX + 1], b"");
        assert!(matches!(put, Err(BackendError::KeyTooLong(_))), "{put:?}");
        batch.remove(&p, &vec![b'k'; FJALL_KEY_MAX + 1]).unwrap();
        batch.insert(&p, &vec![b'k'; FJALL_KEY_MAX], b"").unwrap();
        engine.commit_batch(batch).unwrap();
        assert_eq!(engine.count_prefix(&p, b"k").unwrap(), 1);
    }

    /// A scan from an instant visits what was committed by then, and nothing
    /// that came after it.
    #[test]
    fn a_scan_from_an_instant_is_of_that_instant() {
        for name in ["rocksdb", "fjall"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let engine = Engine::open(name, tmp.path(), &test_engine_config()).unwrap();
            let p = seed(&engine);
            let mut found = 0;
            engine
                .scan_full_from(
                    &p,
                    &mut || {
                        let mut batch = engine.write_batch();
                        batch.insert(&p, b"a:000", b"later").unwrap();
                        batch.remove(&p, b"b:09").unwrap();
                        engine.commit_batch(batch).unwrap();
                    },
                    &mut |key, _| {
                        assert_ne!(key, b"a:000", "{name}");
                        found += 1;
                        ControlFlow::Continue(())
                    },
                )
                .unwrap();
            assert_eq!(found, 20, "{name}");
            assert_eq!(engine.count_prefix(&p, b"").unwrap(), 20, "{name}");
        }
    }

    /// 20 pairs: `a:00`..`a:09` -> `va0`..`va9`, `b:00`..`b:09` -> `vb0`..`vb9`.
    fn seed(engine: &Engine) -> PartitionId {
        let p = engine.create_or_open_partition("scan_test").unwrap();
        let mut batch = engine.write_batch();
        for i in 0..10 {
            batch
                .insert(
                    &p,
                    format!("a:{i:02}").as_bytes(),
                    format!("va{i}").as_bytes(),
                )
                .unwrap();
            batch
                .insert(
                    &p,
                    format!("b:{i:02}").as_bytes(),
                    format!("vb{i}").as_bytes(),
                )
                .unwrap();
        }
        engine.commit_batch(batch).unwrap();
        p
    }

    fn collect_visited(
        scan: impl FnOnce(&mut ScanVisitor<'_>) -> BackendResult<()>,
    ) -> Vec<KvPair> {
        let mut got: Vec<KvPair> = Vec::new();
        scan(&mut |k, v| {
            got.push((k.to_vec(), v.to_vec()));
            ControlFlow::Continue(())
        })
        .unwrap();
        got
    }

    /// The four scan shapes against explicit expectations over the seeded
    /// fixture: prefix bounds, half-open range window, descending ==
    /// reversed ascending, full order.
    #[test]
    fn scan_shapes_visit_expected_windows() {
        let pair = |group: char, i: usize| {
            (
                format!("{group}:0{i}").into_bytes(),
                format!("v{group}{i}").into_bytes(),
            )
        };
        for_each_engine(|engine| {
            let p = seed(engine);

            let got = collect_visited(|v| engine.scan_prefix(&p, b"a:", v));
            let want: Vec<KvPair> = (0..10).map(|i| pair('a', i)).collect();
            assert_eq!(got, want);

            // Half-open window a:03..a:07.
            let got = collect_visited(|v| engine.scan_range(&p, b"a:03", b"a:07", v));
            let want: Vec<KvPair> = (3..7).map(|i| pair('a', i)).collect();
            assert_eq!(got, want);

            // Descending == the forward window reversed.
            let got = collect_visited(|v| engine.scan_range_rev(&p, b"a:03", b"a:07", v));
            let mut want = collect_visited(|v| engine.scan_range(&p, b"a:03", b"a:07", v));
            want.reverse();
            assert_eq!(got, want);
            assert_eq!(
                got.first().map(|(k, _)| k.as_slice()),
                Some(b"a:06".as_ref())
            );

            let got = collect_visited(|v| engine.scan_full(&p, v));
            let want: Vec<KvPair> = (0..10)
                .map(|i| pair('a', i))
                .chain((0..10).map(|i| pair('b', i)))
                .collect();
            assert_eq!(got, want);
        });
    }

    /// DT-6/DT-21 remainders: window edges beyond the data, and the count
    /// methods' documented empty-prefix / inverted-range semantics.
    #[test]
    fn scan_and_count_edges() {
        for_each_engine(|engine| {
            let p = seed(engine);

            // end beyond the last key: forward covers the tail, reverse
            // starts from the actual last key.
            let got = collect_visited(|v| engine.scan_range(&p, b"b:05", b"zzzz", v));
            assert_eq!(got.len(), 5, "b:05..b:09");
            let got = collect_visited(|v| engine.scan_range_rev(&p, b"a:05", b"zzzz", v));
            assert_eq!(got.len(), 15, "a:05..a:09 + all of b: descending");
            assert_eq!(
                got.first().map(|(k, _)| k.as_slice()),
                Some(b"b:09".as_ref())
            );
            assert_eq!(
                got.last().map(|(k, _)| k.as_slice()),
                Some(b"a:05".as_ref())
            );

            // Empty window between two real keys.
            let got = collect_visited(|v| engine.scan_range(&p, b"a:05a", b"a:06", v));
            assert!(got.is_empty());

            // Counts: empty prefix = whole partition; no-match prefix = 0;
            // half-open range; inverted range guarded to zero.
            assert_eq!(engine.count_prefix(&p, b"").unwrap(), 20);
            assert_eq!(engine.count_prefix(&p, b"a:").unwrap(), 10);
            assert_eq!(engine.count_prefix(&p, b"zz").unwrap(), 0);
            assert_eq!(engine.count_range(&p, b"a:03", b"a:07").unwrap(), 4);
            assert_eq!(engine.count_range(&p, b"a:07", b"a:03").unwrap(), 0);
            assert_eq!(engine.count_range(&p, b"a:05", b"a:05").unwrap(), 0);
        });
    }

    #[test]
    fn scan_break_stops_early() {
        for_each_engine(|engine| {
            let p = seed(engine);
            let mut seen = 0;
            engine
                .scan_full(&p, &mut |_, _| {
                    seen += 1;
                    if seen == 3 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .unwrap();
            assert_eq!(seen, 3);
        });
    }

    #[test]
    fn scan_range_inverted_visits_nothing() {
        for_each_engine(|engine| {
            let p = seed(engine);
            let mut seen = 0;
            let mut count = |_: &[u8], _: &[u8]| {
                seen += 1;
                ControlFlow::Continue(())
            };
            engine.scan_range(&p, b"a:07", b"a:03", &mut count).unwrap();
            engine
                .scan_range_rev(&p, b"a:07", b"a:03", &mut count)
                .unwrap();
            engine.scan_range(&p, b"a:05", b"a:05", &mut count).unwrap();
            assert_eq!(seen, 0);
        });
    }

    /// The load-bearing H-P2 probe: visitors hydrate re-entrantly while the
    /// scan's snapshot is live. fjall 2.11.2's `read_tx()` is a lock-free
    /// snapshot capture and `TxPartitionHandle::get` bypasses tx machinery,
    /// so this cannot deadlock — if a future fjall changes that, this test
    /// hangs/fails instead of production.
    #[test]
    fn scan_visitor_reentrant_reads() {
        for_each_engine(|engine| {
            let p = seed(engine);
            let mut checked = 0;
            engine
                .scan_prefix(&p, b"a:", &mut |k, v| {
                    let got = engine.get(&p, k).unwrap().unwrap();
                    assert_eq!(got, v);
                    let many = engine.get_many(&p, &[k]).unwrap();
                    assert_eq!(many[0].as_ref().unwrap().as_deref(), Some(v));
                    let mut inner = 0;
                    engine
                        .scan_prefix(&p, b"b:", &mut |_, _| {
                            inner += 1;
                            ControlFlow::Break(())
                        })
                        .unwrap();
                    assert_eq!(inner, 1);
                    checked += 1;
                    ControlFlow::Continue(())
                })
                .unwrap();
            assert_eq!(checked, 10);
        });
    }

    #[test]
    fn get_many_hits_misses_preserve_order() {
        for_each_engine(|engine| {
            let p = seed(engine);
            let keys: Vec<&[u8]> = vec![b"a:00", b"missing", b"a:05", b"also-missing", b"b:09"];
            let got = engine.get_many(&p, &keys).unwrap();
            assert_eq!(got.len(), 5);
            let got: Vec<Option<Vec<u8>>> = got.into_iter().map(|one| one.unwrap()).collect();
            assert_eq!(got[0].as_deref(), Some(b"va0".as_ref()));
            assert!(got[1].is_none());
            assert_eq!(got[2].as_deref(), Some(b"va5".as_ref()));
            assert!(got[3].is_none());
            assert_eq!(got[4].as_deref(), Some(b"vb9".as_ref()));

            let empty = engine.get_many(&p, &[]).unwrap();
            assert!(empty.is_empty());
        });
    }
}
