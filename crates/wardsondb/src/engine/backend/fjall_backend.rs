//! Fjall backend implementation.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use fjall::{Batch, Config, PartitionCreateOptions, PersistMode, TxKeyspace};
use tracing::warn;

use super::{
    BackendError, BackendResult, EngineConfig, PartitionId, ScanVisitor, StorageBackend,
    WriteBatchWrapper,
};

pub struct FjallBackend {
    db: TxKeyspace,
    partition_opts: PartitionCreateOptions,
    poisoned: AtomicBool,
}

impl FjallBackend {
    pub fn open(path: &Path, config: &EngineConfig) -> BackendResult<Self> {
        remove_half_made_partitions(path)?;
        let db = Config::new(path)
            .cache_size(config.cache_size_bytes)
            .max_write_buffer_size(config.write_buffer_bytes)
            .flush_workers(config.flush_workers)
            .compaction_workers(config.compaction_workers)
            .open_transactional()
            .map_err(|e| BackendError::Internal(format!("fjall open failed: {e}")))?;

        let partition_opts =
            PartitionCreateOptions::default().max_memtable_size(config.memtable_bytes);

        Ok(FjallBackend {
            db,
            partition_opts,
            poisoned: AtomicBool::new(false),
        })
    }

    fn check_poison<T>(&self, r: Result<T, fjall::Error>) -> BackendResult<T> {
        match r {
            Ok(v) => Ok(v),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("oison") {
                    self.poisoned.store(true, Ordering::Relaxed);
                    return Err(BackendError::Poisoned(msg));
                }
                Err(BackendError::Internal(msg))
            }
        }
    }
}

/// Removes every partition whose making was cut short behind its `manifest`.
///
/// The library makes a partition's directory, writes its `manifest`, syncs
/// both, and writes `levels` after that; at a start it takes a directory
/// with a `manifest` for a whole partition. A machine that stopped between
/// the two was left with a data directory that does not open, "No such file
/// or directory" at every start. Nothing was ever written to such a
/// partition: it is handed out once `levels` stands. One that was written to
/// and lost its `levels` some other way is left, and the start refuses it:
/// it has a segment, or a journal names it.
///
/// The `manifest` goes first. A directory without one is a partition that
/// the library removes by itself, so a stop in the middle of this leaves
/// nothing that keeps the next start from opening.
fn remove_half_made_partitions(data_dir: &Path) -> BackendResult<()> {
    let partitions = data_dir.join("partitions");
    let failed = |at: &Path, e: std::io::Error| {
        BackendError::Internal(format!(
            "a partition whose making was cut short could not be removed ({}): {e}",
            at.display()
        ))
    };
    let entries = match std::fs::read_dir(&partitions) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(failed(&partitions, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| failed(&partitions, e))?;
        // A stray file is none of the library's, which passes it over.
        if !entry
            .file_type()
            .map_err(|e| failed(&partitions, e))?
            .is_dir()
        {
            continue;
        }
        let dir = entry.path();
        let there = |name: &str| dir.join(name).try_exists().map_err(|e| failed(&dir, e));
        if !there("manifest")? || there("levels")? {
            continue;
        }
        let holds_data = ["segments", "blobs"].iter().any(|within| {
            std::fs::read_dir(dir.join(within)).is_ok_and(|mut files| files.next().is_some())
        });
        let journals = data_dir.join("journals");
        let named = || {
            a_journal_names(&journals, entry.file_name().as_encoded_bytes())
                .map_err(|e| failed(&journals, e))
        };
        if holds_data || named()? {
            continue;
        }
        std::fs::remove_file(dir.join("manifest")).map_err(|e| failed(&dir, e))?;
        std::fs::remove_dir_all(&dir).map_err(|e| failed(&dir, e))?;
        warn!(
            partition = %dir.file_name().unwrap_or_default().to_string_lossy(),
            "The machine stopped while this partition was being made; it is empty and is removed"
        );
    }
    Ok(())
}

/// Whether an entry of fjall's journals is of the partition `name`: each has
/// the length of its partition's name in a byte, and the name. The files are
/// read through, which is a second for one of half a gigabyte, and only at a
/// start that found such a partition. A document that holds those very bytes
/// is taken for one, and the start refuses as it did.
fn a_journal_names(journals: &Path, name: &[u8]) -> std::io::Result<bool> {
    use std::io::Read;
    let mut wanted = vec![name.len() as u8];
    wanted.extend_from_slice(name);
    for entry in std::fs::read_dir(journals)? {
        let mut file = std::fs::File::open(entry?.path())?;
        let mut held = Vec::new();
        let mut piece = vec![0u8; 1024 * 1024];
        loop {
            let read = file.read(&mut piece)?;
            if read == 0 {
                break;
            }
            held.extend_from_slice(&piece[..read]);
            if held.windows(wanted.len()).any(|at| at == wanted) {
                return Ok(true);
            }
            let keep = held.len().min(wanted.len() - 1);
            held.drain(..held.len() - keep);
        }
    }
    Ok(false)
}

/// The fjall handle inside a partition id. The mismatch arm exists only
/// while the other engine is compiled in: with one engine the id has one
/// variant, and an `else` on it would be unreachable.
fn fjall_handle(partition: &PartitionId) -> BackendResult<&fjall::TxPartitionHandle> {
    match partition {
        PartitionId::Fjall(handle) => Ok(handle),
        #[cfg(feature = "rocksdb")]
        _ => Err(BackendError::Internal(
            "PartitionId/backend mismatch".into(),
        )),
    }
}

/// The fjall batch inside a batch wrapper; see `fjall_handle`.
fn fjall_batch(batch: WriteBatchWrapper) -> BackendResult<Batch> {
    match batch {
        WriteBatchWrapper::Fjall(b) => Ok(b),
        #[cfg(feature = "rocksdb")]
        _ => Err(BackendError::Internal(
            "WriteBatchWrapper/backend mismatch".into(),
        )),
    }
}

impl StorageBackend for FjallBackend {
    fn create_or_open_partition(&self, name: &str) -> BackendResult<PartitionId> {
        let handle = self
            .db
            .open_partition(name, self.partition_opts.clone())
            .map_err(|e| BackendError::Internal(format!("open partition '{name}': {e}")))?;
        Ok(PartitionId::Fjall(handle))
    }

    fn get(&self, partition: &PartitionId, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        let handle = fjall_handle(partition)?;
        match handle.get(key) {
            Ok(Some(v)) => Ok(Some(v.to_vec())),
            Ok(None) => Ok(None),
            Err(e) => Err(BackendError::Internal(e.to_string())),
        }
    }

    fn get_many(
        &self,
        partition: &PartitionId,
        keys: &[&[u8]],
    ) -> BackendResult<Vec<BackendResult<Option<Vec<u8>>>>> {
        let handle = fjall_handle(partition)?;
        // fjall has no native multi-get; per-key gets match the read
        // semantics the hydration loops have always had.
        Ok(keys
            .iter()
            .map(|key| match handle.get(key) {
                Ok(found) => Ok(found.map(|v| v.to_vec())),
                Err(e) => Err(BackendError::Internal(e.to_string())),
            })
            .collect())
    }

    fn scan_prefix(
        &self,
        partition: &PartitionId,
        prefix: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        let handle = fjall_handle(partition)?;
        let rtx = self.db.read_tx();
        for item in rtx.prefix(handle, prefix) {
            let (k, v) = item.map_err(|e| BackendError::Internal(e.to_string()))?;
            if visit(&k, &v).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn scan_range(
        &self,
        partition: &PartitionId,
        start: &[u8],
        end: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        if start >= end {
            // fjall's RangeBounds would panic on an inverted range.
            return Ok(());
        }
        let handle = fjall_handle(partition)?;
        let rtx = self.db.read_tx();
        for item in rtx.range(handle, start.to_vec()..end.to_vec()) {
            let (k, v) = item.map_err(|e| BackendError::Internal(e.to_string()))?;
            if visit(&k, &v).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn scan_range_rev(
        &self,
        partition: &PartitionId,
        start: &[u8],
        end: &[u8],
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        if start >= end {
            // fjall's RangeBounds would panic on an inverted range.
            return Ok(());
        }
        let handle = fjall_handle(partition)?;
        let rtx = self.db.read_tx();
        for item in rtx.range(handle, start.to_vec()..end.to_vec()).rev() {
            let (k, v) = item.map_err(|e| BackendError::Internal(e.to_string()))?;
            if visit(&k, &v).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn scan_full_from(
        &self,
        partition: &PartitionId,
        made: &mut dyn FnMut(),
        visit: &mut ScanVisitor<'_>,
    ) -> BackendResult<()> {
        let handle = fjall_handle(partition)?;
        let rtx = self.db.read_tx();
        made();
        for item in rtx.iter(handle) {
            let (k, v) = item.map_err(|e| BackendError::Internal(e.to_string()))?;
            if visit(&k, &v).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn count_prefix(&self, partition: &PartitionId, prefix: &[u8]) -> BackendResult<u64> {
        // Counting is a visitor scan that keeps nothing — slices stay
        // refcounted views, no to_vec copies. Snapshot-exact (MVCC tx).
        let mut count = 0u64;
        self.scan_prefix(partition, prefix, &mut |_, _| {
            count += 1;
            ControlFlow::Continue(())
        })?;
        Ok(count)
    }

    fn count_range(&self, partition: &PartitionId, start: &[u8], end: &[u8]) -> BackendResult<u64> {
        let mut count = 0u64;
        self.scan_range(partition, start, end, &mut |_, _| {
            count += 1;
            ControlFlow::Continue(())
        })?;
        Ok(count)
    }

    fn first_key(&self, partition: &PartitionId) -> BackendResult<Option<Vec<u8>>> {
        let mut first = None;
        self.scan_full(partition, &mut |k, _| {
            first = Some(k.to_vec());
            ControlFlow::Break(())
        })?;
        Ok(first)
    }

    fn last_key(&self, partition: &PartitionId) -> BackendResult<Option<Vec<u8>>> {
        let handle = fjall_handle(partition)?;
        let rtx = self.db.read_tx();
        match rtx.iter(handle).next_back() {
            Some(Ok((k, _))) => Ok(Some(k.to_vec())),
            Some(Err(e)) => Err(BackendError::Internal(e.to_string())),
            None => Ok(None),
        }
    }

    fn write_batch(&self) -> WriteBatchWrapper {
        let batch: Batch = self
            .db
            .inner()
            .batch()
            .durability(Some(PersistMode::Buffer));
        WriteBatchWrapper::Fjall(batch)
    }

    fn commit_batch(&self, batch: WriteBatchWrapper) -> BackendResult<()> {
        let b = fjall_batch(batch)?;
        self.check_poison(b.commit())
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Relaxed)
    }

    fn sequence(&self) -> u64 {
        self.db.inner().instant()
    }

    fn flush(&self) -> BackendResult<()> {
        self.db
            .persist(PersistMode::Buffer)
            .map_err(|e| BackendError::Internal(format!("persist failed: {e}")))
    }

    fn sync(&self) -> BackendResult<()> {
        self.db
            .persist(PersistMode::SyncAll)
            .map_err(|e| BackendError::Internal(format!("sync failed: {e}")))
    }

    fn engine_name(&self) -> &'static str {
        "fjall"
    }
}
