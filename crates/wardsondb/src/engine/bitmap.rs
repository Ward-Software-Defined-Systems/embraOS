use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use parking_lot::{RwLock, RwLockReadGuard};
use roaring::RoaringBitmap;
use serde_json::Value;
use tracing::{info, warn};

use crate::query::filter::{FilterNode, FilterOp, resolve_json_path};

/// Bumped when the value-key encoding (or any persisted layout) changes:
/// `load_from_disk` refuses other formats, which routes startup through a
/// storage rebuild instead of serving keys the query side can't match.
/// v3: per-collection membership bitmaps (F1 — collection-scoped answers).
/// v4: one `snapshot.json` that says which write was the last it holds and
/// what it was made under (the fields, the cap); a disabled column.
/// v5: a number without a fraction has an integer's key.
const BITMAP_SNAPSHOT_FORMAT: u64 = 5;

/// Collision-free, type-tagged string key for a value. One prefix byte
/// keeps every JSON type in a disjoint key space — under the old untagged
/// scheme the string "123" shared a key with the number 123 (bitmap eq
/// scans cross-matched them) and "__null__" with null, and the aggregate
/// path could only guess types back. `string_key_to_value` is the exact
/// inverse, with numbers as `plain_number` has them: `3` and `3.0` are one
/// value here as they are to a filter.
pub fn value_to_string_key(value: &Value) -> String {
    match value {
        Value::Null => "z".to_string(),
        Value::Bool(true) => "t".to_string(),
        Value::Bool(false) => "f".to_string(),
        Value::Number(n) => format!("n{}", crate::index::secondary::plain_number(n)),
        Value::String(s) => format!("s{s}"),
        other => format!("j{}", serde_json::to_string(other).unwrap_or_default()),
    }
}

/// Exact inverse of `value_to_string_key` (numbers and containers decode
/// through serde, which produced their text in the first place).
pub fn string_key_to_value(key: &str) -> Value {
    match key.as_bytes().first() {
        Some(b'z') => Value::Null,
        Some(b't') => Value::Bool(true),
        Some(b'f') => Value::Bool(false),
        Some(b'n') | Some(b'j') => serde_json::from_str(&key[1..]).unwrap_or(Value::Null),
        Some(b's') => Value::String(key[1..].to_string()),
        // Unreachable for keys this module produced.
        _ => Value::Null,
    }
}

// ── RowPositionMap ──────────────────────────────────────────────────────────

/// Bidirectional mapping between document IDs and row positions (u32).
pub struct RowPositionMap {
    /// Collection -> document id -> position. An id names a document within
    /// its collection: two collections may each hold one of the same id, and
    /// a change of the one is none of the other.
    id_to_pos: RwLock<HashMap<String, HashMap<Arc<str>, u32>>>,
    pos_to_id: RwLock<Vec<Option<Arc<str>>>>,
    /// Which positions belong to which collection. The position space and
    /// the value bitmaps are GLOBAL across collections, so every bitmap
    /// answer must be intersected with the queried collection's membership
    /// (F1 — un-scoped answers returned other collections' documents), and
    /// drop_collection subtracts one membership instead of wiping the
    /// accelerator. This guard is only ever taken alone or after the id/pos
    /// guards drop — never nested under `columns` — so it adds no
    /// lock-order edge to the positions-before-columns discipline.
    by_collection: RwLock<HashMap<String, RoaringBitmap>>,
    next_pos: AtomicU32,
    hole_count: AtomicU32,
    /// What the entries of `id_to_pos` take (`entry_bytes`), kept with them:
    /// the budget is asked for in the middle of a rebuild, where counting
    /// every id again each time would cost as much as the rebuild.
    id_bytes: AtomicUsize,
}

/// What one id takes in `id_to_pos`: hash, bucket pointer, the key's Arc
/// pointer and the u32 value (about 48 bytes), the Arc's header (16) and the
/// id itself.
fn entry_bytes(doc_id: &str) -> usize {
    48 + 16 + doc_id.len()
}

impl Default for RowPositionMap {
    fn default() -> Self {
        Self::new()
    }
}

impl RowPositionMap {
    pub fn new() -> Self {
        RowPositionMap {
            id_to_pos: RwLock::new(HashMap::new()),
            pos_to_id: RwLock::new(Vec::new()),
            by_collection: RwLock::new(HashMap::new()),
            next_pos: AtomicU32::new(0),
            hole_count: AtomicU32::new(0),
            id_bytes: AtomicUsize::new(0),
        }
    }

    /// Give a document the next row position, or `None` where it has one: a
    /// rebuild that began and ended between a write and its hook found the
    /// document in the storage. No answer sees the position before
    /// [`Self::publish`]: until then it is outside every collection, and
    /// every answer is scoped to one.
    pub fn assign(&self, doc_id: &str, collection: &str) -> Option<u32> {
        let shared: Arc<str> = Arc::from(doc_id);
        let pos = {
            let mut ids = self.id_to_pos.write();
            let ids = ids.entry(collection.to_string()).or_default();
            match ids.entry(Arc::clone(&shared)) {
                Entry::Occupied(_) => return None,
                Entry::Vacant(place) => {
                    *place.insert(self.next_pos.fetch_add(1, Ordering::Relaxed))
                }
            }
        };
        self.id_bytes
            .fetch_add(entry_bytes(doc_id), Ordering::Relaxed);
        {
            let mut vec = self.pos_to_id.write();
            if pos as usize >= vec.len() {
                vec.resize(pos as usize + 1, None);
            }
            vec[pos as usize] = Some(shared);
        }
        Some(pos)
    }

    /// The document at `pos` is one of `collection` from here on. Its bits
    /// are in every column by then, so that no answer takes it for a document
    /// without their fields.
    pub fn publish(&self, pos: u32, collection: &str) {
        self.by_collection
            .write()
            .entry(collection.to_string())
            .or_default()
            .insert(pos);
    }

    /// The positions of a collection's documents.
    pub fn members(&self, collection: &str) -> RoaringBitmap {
        let by_collection = self.by_collection.read();
        by_collection.get(collection).cloned().unwrap_or_default()
    }

    /// The row position of a collection's document.
    pub fn get_position(&self, doc_id: &str, collection: &str) -> Option<u32> {
        self.id_to_pos.read().get(collection)?.get(doc_id).copied()
    }

    /// Lookup document ID by row position. Query paths batch through
    /// `resolve_window` instead; kept for single-position callers.
    #[allow(dead_code)]
    pub fn get_doc_id(&self, pos: u32) -> Option<Arc<str>> {
        let vec = self.pos_to_id.read();
        vec.get(pos as usize).and_then(|opt| opt.clone())
    }

    /// Remove a document from id_to_pos (position stays allocated; bitmap handles the hole).
    pub fn remove(&self, doc_id: &str, collection: &str) {
        let pos = self
            .id_to_pos
            .write()
            .get_mut(collection)
            .and_then(|ids| ids.remove(doc_id));
        if let Some(pos) = pos {
            self.id_bytes
                .fetch_sub(entry_bytes(doc_id), Ordering::Relaxed);
            {
                let mut vec = self.pos_to_id.write();
                if let Some(slot) = vec.get_mut(pos as usize) {
                    *slot = None;
                }
            }
            if let Some(members) = self.by_collection.write().get_mut(collection) {
                members.remove(pos);
            }
            self.hole_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Restrict a global bitmap answer to one collection's positions (F1).
    /// A collection with no membership entry has no documents: the result
    /// empties rather than leaking other collections' positions.
    pub fn scope_to_collection(&self, bitmap: &mut RoaringBitmap, collection: &str) {
        match self.by_collection.read().get(collection) {
            Some(members) => *bitmap &= members,
            None => bitmap.clear(),
        }
    }

    /// Remove every position belonging to `collection` (drop_collection).
    /// The membership entry is taken out FIRST, so scoped scans exclude the
    /// collection immediately; the id/pos cleanup then proceeds in bounded
    /// chunks so concurrent writers never stall behind one long guard.
    /// Returns the removed positions for the caller's column subtraction.
    pub fn remove_collection(&self, collection: &str) -> RoaringBitmap {
        let removed = match self.by_collection.write().remove(collection) {
            Some(m) => m,
            None => return RoaringBitmap::new(),
        };
        let ids = self.id_to_pos.write().remove(collection);
        let bytes: usize = ids
            .iter()
            .flat_map(HashMap::keys)
            .map(|id| entry_bytes(id))
            .sum();
        self.id_bytes.fetch_sub(bytes, Ordering::Relaxed);
        let mut holes = 0u32;
        let mut iter = removed.iter();
        loop {
            let chunk: Vec<u32> = iter.by_ref().take(65_536).collect();
            if chunk.is_empty() {
                break;
            }
            let mut vec = self.pos_to_id.write();
            for &pos in &chunk {
                if let Some(slot) = vec.get_mut(pos as usize)
                    && slot.take().is_some()
                {
                    holes += 1;
                }
            }
        }
        self.hole_count.fetch_add(holes, Ordering::Relaxed);
        removed
    }

    /// Number of active mappings.
    pub fn len(&self) -> u32 {
        let ids = self.id_to_pos.read();
        ids.values().map(|ids| ids.len() as u32).sum()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Forget every position, and give back the memory they took.
    pub fn clear(&self) {
        *self.id_to_pos.write() = HashMap::new();
        *self.pos_to_id.write() = Vec::new();
        *self.by_collection.write() = HashMap::new();
        self.next_pos.store(0, Ordering::Relaxed);
        self.hole_count.store(0, Ordering::Relaxed);
        self.id_bytes.store(0, Ordering::Relaxed);
    }

    /// Ratio of deleted (None) holes to total allocated positions.
    pub fn hole_ratio(&self) -> f32 {
        let total = self.next_pos.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        let holes = self.hole_count.load(Ordering::Relaxed);
        holes as f32 / total as f32
    }

    /// Resolve bitmap positions (ascending order) to doc ids under ONE short
    /// guard, dropped before the caller does any IO — never hold a position
    /// or column guard across blocking work (the b965de5 rule). `skip`/`take`
    /// window the *resolved ids* (matching the materialized paths, which
    /// offset over docs), so hole positions from transient delete races are
    /// skipped without consuming the window.
    pub fn resolve_window(
        &self,
        positions: &RoaringBitmap,
        skip: usize,
        take: usize,
    ) -> Vec<Arc<str>> {
        let vec = self.pos_to_id.read();
        positions
            .iter()
            .filter_map(|pos| vec.get(pos as usize).and_then(|slot| slot.clone()))
            .skip(skip)
            .take(take)
            .collect()
    }

    /// Estimated memory usage in bytes, accounting for variable-length IDs.
    pub fn memory_bytes(&self) -> usize {
        let vec_bytes = self.pos_to_id.read().len() * std::mem::size_of::<Option<Arc<str>>>();
        let member_bytes: usize = self
            .by_collection
            .read()
            .iter()
            .map(|(name, bm)| name.len() + bm.serialized_size())
            .sum();
        self.id_bytes.load(Ordering::Relaxed) + vec_bytes + member_bytes
    }
}

// ── BitmapColumn ────────────────────────────────────────────────────────────

/// One bitmap per distinct value for a tracked field.
pub struct BitmapColumn {
    #[allow(dead_code)]
    pub field_path: String,
    /// value_key -> RoaringBitmap of row positions
    pub value_bitmaps: RwLock<HashMap<String, RoaringBitmap>>,
    /// All positions that have this field (for $exists and $ne)
    pub exists_bitmap: RwLock<RoaringBitmap>,
    pub cardinality: AtomicU32,
    /// The field had one value more than the cap. The column holds nothing
    /// from then on and answers nothing, since an answer without that value
    /// is a wrong one; the next rebuild starts it over. Set under the write
    /// guard of `value_bitmaps`, and read under a guard of what is read.
    disabled: AtomicBool,
}

impl BitmapColumn {
    pub fn new(field_path: String) -> Self {
        BitmapColumn {
            field_path,
            value_bitmaps: RwLock::new(HashMap::new()),
            exists_bitmap: RwLock::new(RoaringBitmap::new()),
            cardinality: AtomicU32::new(0),
            disabled: AtomicBool::new(false),
        }
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    /// The column's bitmaps, one a value. `None` once it is disabled.
    fn values(&self) -> Option<RwLockReadGuard<'_, HashMap<String, RoaringBitmap>>> {
        let values = self.value_bitmaps.read();
        (!self.is_disabled()).then_some(values)
    }

    /// The positions that have the field. `None` once it is disabled.
    fn exists(&self) -> Option<RwLockReadGuard<'_, RoaringBitmap>> {
        let exists = self.exists_bitmap.read();
        (!self.is_disabled()).then_some(exists)
    }

    /// The document at `pos` goes from the value `old` to the value `new`,
    /// where `None` is a document without the field: an insert has no `old`,
    /// a delete no `new`. A value past the cap disables the column.
    fn change(&self, pos: u32, old: Option<&str>, new: Option<String>, max_cardinality: u32) {
        let mut bitmaps = self.value_bitmaps.write();
        if self.is_disabled() {
            return;
        }
        if let Some(old) = old
            && let Some(bitmap) = bitmaps.get_mut(old)
        {
            bitmap.remove(pos);
            if bitmap.is_empty() {
                bitmaps.remove(old);
            }
        }
        let (had, has) = (old.is_some(), new.is_some());
        if let Some(new) = new {
            if bitmaps.len() >= max_cardinality as usize && !bitmaps.contains_key(&new) {
                self.disabled.store(true, Ordering::Release);
                self.cardinality.store(max_cardinality, Ordering::Relaxed);
                *bitmaps = HashMap::new();
                drop(bitmaps);
                *self.exists_bitmap.write() = RoaringBitmap::new();
                warn!(
                    field = %self.field_path,
                    max_cardinality,
                    "Bitmap column disabled: the field has more distinct values than \
                     --bitmap-max-cardinality. Its queries are served without it"
                );
                return;
            }
            bitmaps.entry(new).or_default().insert(pos);
        }
        self.cardinality
            .store(bitmaps.len() as u32, Ordering::Relaxed);
        drop(bitmaps); // before the guard of the exists bitmap
        if has && !had {
            self.exists_bitmap.write().insert(pos);
        } else if had && !has {
            self.exists_bitmap.write().remove(pos);
        }
    }

    /// Take the positions of a dropped collection out.
    fn subtract(&self, removed: &RoaringBitmap) {
        let mut bitmaps = self.value_bitmaps.write();
        if self.is_disabled() {
            return;
        }
        bitmaps.retain(|_, bitmap| {
            *bitmap -= removed;
            !bitmap.is_empty()
        });
        self.cardinality
            .store(bitmaps.len() as u32, Ordering::Relaxed);
        drop(bitmaps);
        *self.exists_bitmap.write() -= removed;
    }

    /// Hold nothing, and start over.
    fn clear(&self) {
        let mut bitmaps = self.value_bitmaps.write();
        *bitmaps = HashMap::new();
        *self.exists_bitmap.write() = RoaringBitmap::new();
        self.cardinality.store(0, Ordering::Relaxed);
        self.disabled.store(false, Ordering::Release);
    }

    /// Estimated memory usage in bytes.
    pub fn memory_bytes(&self) -> usize {
        let bitmaps = self.value_bitmaps.read();
        let mut total = 0usize;
        for bitmap in bitmaps.values() {
            total += bitmap.serialized_size();
        }
        total += self.exists_bitmap.read().serialized_size();
        total
    }
}

/// Immutable per-column snapshot used by `persist_to_disk` so guards are
/// never held across blocking I/O. Fields mirror `BitmapColumn` but everything
/// is already cloned out from under the locks.
struct ColumnSnapshot {
    field_path: String,
    disabled: bool,
    value_bitmaps: HashMap<String, RoaringBitmap>,
    exists_bitmap: RoaringBitmap,
}

/// A snapshot as it was read from the disk, whole.
struct Snapshot {
    next_pos: u32,
    pos_to_id: Vec<Option<Arc<str>>>,
    by_collection: HashMap<String, RoaringBitmap>,
    columns: Vec<ColumnSnapshot>,
}

// ── ScanAccelerator ─────────────────────────────────────────────────────────

/// Result of a bitmap scan: the matching positions + any residual filter.
pub struct BitmapScanResult {
    /// Bitmap of matching row positions.
    pub bitmap: RoaringBitmap,
    /// Filter conditions NOT covered by the bitmap (need post-filtering on loaded docs).
    pub residual_filter: Option<FilterNode>,
}

pub struct AcceleratorConfig {
    /// Fields to track with bitmaps.
    pub bitmap_fields: Vec<String>,
    /// Maximum distinct values per column before disabling that column.
    pub max_cardinality: u32,
    /// Maximum memory budget in bytes for all bitmap data. 0 = unlimited.
    pub max_memory_bytes: u64,
}

impl Default for AcceleratorConfig {
    fn default() -> Self {
        AcceleratorConfig {
            bitmap_fields: Vec::new(),
            max_cardinality: 1000,
            max_memory_bytes: 0,
        }
    }
}

/// One CRUD delta captured while a rebuild owns the maps (S2-1). The doc
/// values are cloned — the cost only exists during rebuild windows.
/// Fields: collection, doc id, doc value(s).
enum PendingOp {
    Insert(String, String, Value),
    Delete(String, String, Value),
    Update(String, String, Value, Value),
    /// A drop_collection that arrived while a rebuild owned the maps. The
    /// partition is already gone from storage, so the rebuild scan can't
    /// see its docs — draining this cleans up whatever the scan indexed
    /// before the drop landed (no-op when that's nothing). Drained in
    /// arrival order, so a same-name recreate's inserts replay after it.
    DropCollection(String),
}

pub struct ScanAccelerator {
    /// One BitmapColumn per tracked field.
    columns: RwLock<HashMap<String, BitmapColumn>>,
    /// Row position <-> document ID mapping.
    pub positions: RowPositionMap,
    /// True while a rebuild owns the maps: CRUD hooks queue their deltas in
    /// `pending` instead of touching state the rebuild is clearing and
    /// re-filling (S2-1 — hooks used to keep assigning positions from the
    /// live counter while `clear()` reset it, dropping or colliding
    /// positions for the whole rebuild window). Only `finish_rebuild` clears
    /// the flag, under the `pending` lock.
    rebuild_active: AtomicBool,
    /// Held for reading by a hook that changes the maps, from its look at
    /// `rebuild_active` to its last change, and for writing where a rebuild
    /// begins: a hook that was under way there would give its document a
    /// position in the maps the rebuild has just emptied, and the rebuild's
    /// scan another one.
    hooks: RwLock<()>,
    /// Deltas that arrived during the rebuild window, drained idempotently
    /// by `finish_rebuild` before the accelerator serves again.
    pending: parking_lot::Mutex<Vec<PendingOp>>,
    /// Configuration.
    config: RwLock<AcceleratorConfig>,
    /// Cached copy of `config.max_cardinality` — read on every insert/update,
    /// so the hot path takes an atomic load instead of the config lock. Kept
    /// in sync by `set_max_cardinality`.
    max_cardinality: AtomicU32,
    /// false during rebuild; queries fall back to full scan.
    ready: AtomicBool,
    /// Grows each time the positions are emptied (a rebuild, the budget). A
    /// query that finds another number after its answer than before it was
    /// answered from positions that are gone, and is asked again.
    generation: AtomicU64,
    /// Cardinality profiler for auto-detection.
    profiler: CardinalityProfiler,
    /// The memory budget was exceeded (`hold_to_budget`): nothing is held and
    /// nothing answered until the next start.
    over_budget: AtomicBool,
    /// Nothing is held, answered or profiled (`turn_off`).
    off: AtomicBool,
    /// The sequence of the snapshot on the disk (`persist_to_disk`), and
    /// `NO_SNAPSHOT` where there is none of this accelerator.
    snapshot_at: AtomicU64,
    /// Between a commit and its hook, for a test.
    #[cfg(test)]
    pub(crate) before_a_hook: super::stop::Stop,
}

/// No sequence of an engine: it counts writes from 0.
const NO_SNAPSHOT: u64 = u64::MAX;

impl ScanAccelerator {
    pub fn new(config: AcceleratorConfig) -> Self {
        let columns = RwLock::new(HashMap::new());
        // Pre-create columns for configured fields
        {
            let mut cols = columns.write();
            for field in &config.bitmap_fields {
                cols.insert(field.clone(), BitmapColumn::new(field.clone()));
            }
        }
        let has_fields = !config.bitmap_fields.is_empty();
        let max_cardinality = AtomicU32::new(config.max_cardinality);
        ScanAccelerator {
            columns,
            positions: RowPositionMap::new(),
            rebuild_active: AtomicBool::new(false),
            hooks: RwLock::new(()),
            pending: parking_lot::Mutex::new(Vec::new()),
            config: RwLock::new(config),
            max_cardinality,
            ready: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            profiler: CardinalityProfiler::new(has_fields),
            over_budget: AtomicBool::new(false),
            off: AtomicBool::new(false),
            snapshot_at: AtomicU64::new(NO_SNAPSHOT),
            #[cfg(test)]
            before_a_hook: Default::default(),
        }
    }

    /// Hold nothing from here on, answer nothing and profile nothing:
    /// `--no-bitmap`, and a rebuild that could not read what it has to hold.
    pub fn turn_off(&self) {
        // Behind the hooks under way: one that went on would hold something.
        let _hooks = self.hooks.write();
        self.off.store(true, Ordering::Release);
        self.set_ready(false);
        self.empty();
    }

    fn is_off(&self) -> bool {
        self.off.load(Ordering::Acquire)
    }

    /// The guard a hook changes the maps under, or `None` where a rebuild
    /// owns them and the change is queued for its end. The re-check under
    /// the queue lock closes the drain boundary: `finish_rebuild` drains and
    /// clears the flag while holding `pending`, so an op can neither land in
    /// a drained queue nor race the flag.
    fn change_live(&self, op: impl FnOnce() -> PendingOp) -> Option<RwLockReadGuard<'_, ()>> {
        loop {
            let live = self.hooks.read();
            if !self.rebuild_active.load(Ordering::Acquire) {
                #[cfg(test)]
                self.before_a_hook.here();
                return Some(live);
            }
            drop(live); // before the queue's lock, which a drain holds
            let mut q = self.pending.lock();
            if self.rebuild_active.load(Ordering::Acquire) {
                q.push(op());
                return None;
            }
            // The rebuild ended in between: the change is made live.
        }
    }

    /// Set the per-column cardinality cap, keeping the hot-path atomic cache
    /// in sync with the config (guard-based mutation would bypass the cache).
    pub fn set_max_cardinality(&self, v: u32) {
        self.config.write().max_cardinality = v;
        self.max_cardinality.store(v, Ordering::Relaxed);
    }

    pub fn set_max_memory_bytes(&self, v: u64) {
        self.config.write().max_memory_bytes = v;
    }

    /// Number of inserts the cardinality profiler samples before it reports
    /// its `--bitmap-fields` recommendation (`--bitmap-sample-size`).
    pub fn set_sample_size(&self, n: u32) {
        self.profiler.set_sample_target(n);
    }

    pub fn config_read(&self) -> parking_lot::RwLockReadGuard<'_, AcceleratorConfig> {
        self.config.read()
    }

    /// Total estimated memory usage across all bitmap data.
    pub fn total_memory_bytes(&self) -> usize {
        let columns = self.columns.read();
        let mut total: usize = self.positions.memory_bytes();
        for column in columns.values() {
            total += column.memory_bytes();
        }
        total
    }

    /// Hold the accelerator to its budget: past it, it lets go of everything
    /// it holds and answers nothing until the next start. To go on without
    /// the documents there is no room for would answer without them, and no
    /// answer would say so. Returns whether it is over.
    ///
    /// Asked after each batch of a rebuild and by the background task once a
    /// minute, never on the way of an insert: it takes the guards of every
    /// column.
    pub fn hold_to_budget(&self) -> bool {
        if self.is_over_budget() {
            return true;
        }
        let budget = self.config.read().max_memory_bytes;
        let used = self.total_memory_bytes() as u64;
        if budget == 0 || used <= budget {
            return false;
        }
        {
            // Behind the hooks under way, as in `turn_off`.
            let _hooks = self.hooks.write();
            self.over_budget.store(true, Ordering::Release);
            self.set_ready(false);
            self.empty();
        }
        warn!(
            used_mb = used / (1024 * 1024),
            budget_mb = budget / (1024 * 1024),
            "Bitmap memory budget exceeded: the scan accelerator is off until the next start \
             (--bitmap-memory-mb)"
        );
        true
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    pub fn is_over_budget(&self) -> bool {
        self.over_budget.load(Ordering::Acquire)
    }

    /// See the field.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Configure bitmap fields and create columns.
    pub fn configure_fields(&self, fields: Vec<String>) {
        let mut cols = self.columns.write();
        for field in &fields {
            if !cols.contains_key(field) {
                cols.insert(field.clone(), BitmapColumn::new(field.clone()));
            }
        }
        self.config.write().bitmap_fields = fields;
    }

    /// Check if the accelerator has any bitmap columns configured.
    pub fn has_columns(&self) -> bool {
        !self.columns.read().is_empty()
    }

    /// Check if position map has excessive holes from TTL deletes (>25%).
    pub fn needs_compaction(&self) -> bool {
        self.positions.hole_ratio() > 0.25
    }

    // ── CRUD Hooks ──────────────────────────────────────────────────────

    /// Called after a document insert transaction commits.
    pub fn on_insert(&self, collection: &str, doc_id: &str, doc: &Value) {
        let Some(_live) = self.change_live(|| {
            PendingOp::Insert(collection.to_string(), doc_id.to_string(), doc.clone())
        }) else {
            return;
        };
        self.insert_live(collection, doc_id, doc);
    }

    /// A document takes a position only where there is a column for it to be
    /// in: without one it would be held for nothing.
    fn insert_live(&self, collection: &str, doc_id: &str, doc: &Value) {
        if self.is_off() || self.is_over_budget() {
            return;
        }
        if !self.has_columns() {
            self.profile(doc);
            return;
        }
        let Some(pos) = self.positions.assign(doc_id, collection) else {
            return;
        };
        let max_card = self.max_cardinality.load(Ordering::Relaxed);
        for (field_path, column) in self.columns.read().iter() {
            if let Some(value) = resolve_json_path(doc, field_path) {
                column.change(pos, None, Some(value_to_string_key(value)), max_card);
            }
        }
        self.positions.publish(pos, collection);
    }

    /// Feed the profiler while it samples, and say what it found once it is
    /// done.
    fn profile(&self, doc: &Value) {
        if self.profiler.is_done() {
            return;
        }
        self.profiler.observe(doc);
        if !self.profiler.is_done() {
            return;
        }
        let max_card = self.max_cardinality.load(Ordering::Relaxed);
        let detected = self.profiler.analyze(max_card);
        if !detected.is_empty() {
            let field_info: Vec<String> = detected
                .iter()
                .map(|(f, c)| format!("{f} ({c} values)"))
                .collect();
            let flag_value: Vec<String> = detected.iter().map(|(f, _)| f.clone()).collect();
            // Recommendation ONLY — never create columns here. Docs inserted
            // before detection were only profiled, so columns born now would
            // be missing them forever: silent false negatives. Activation
            // requires --bitmap-fields at startup, which rebuilds from
            // storage before serving.
            info!(
                fields = %field_info.join(", "),
                flag = %format!("--bitmap-fields {}", flag_value.join(",")),
                "Scan accelerator: low-cardinality fields detected — \
                 inactive; restart with the suggested flag to enable"
            );
        }
        self.profiler.finish();
    }

    /// Called after a document delete transaction commits.
    pub fn on_delete(&self, collection: &str, doc_id: &str, doc: &Value) {
        let Some(_live) = self.change_live(|| {
            PendingOp::Delete(collection.to_string(), doc_id.to_string(), doc.clone())
        }) else {
            return;
        };
        self.delete_live(collection, doc_id, doc);
    }

    fn delete_live(&self, collection: &str, doc_id: &str, doc: &Value) {
        let pos = match self.positions.get_position(doc_id, collection) {
            Some(p) => p,
            None => return,
        };

        // Positions BEFORE columns — the one lock order every path uses
        // (insert/update/persist all touch positions first), so no
        // columns→positions hold can form an ABBA cycle against the
        // persist snapshot. A reader between the two steps sees column bits
        // for a position with no id, which `resolve_window` skips — the
        // benign direction.
        self.positions.remove(doc_id, collection);

        let max_card = self.max_cardinality.load(Ordering::Relaxed);
        for (field_path, column) in self.columns.read().iter() {
            // Only a column whose field the document had is touched: the
            // exists bitmap holds no position of a document without it.
            if let Some(value) = resolve_json_path(doc, field_path) {
                column.change(pos, Some(&value_to_string_key(value)), None, max_card);
            }
        }
    }

    /// Called after a document update transaction commits. An update keeps
    /// the document's position; one whose document the rebuild scan never saw
    /// drains as an insert.
    pub fn on_update(&self, collection: &str, doc_id: &str, old_doc: &Value, new_doc: &Value) {
        let Some(_live) = self.change_live(|| {
            PendingOp::Update(
                collection.to_string(),
                doc_id.to_string(),
                old_doc.clone(),
                new_doc.clone(),
            )
        }) else {
            return;
        };
        self.update_live(collection, doc_id, old_doc, new_doc);
    }

    fn update_live(&self, collection: &str, doc_id: &str, old_doc: &Value, new_doc: &Value) {
        let pos = match self.positions.get_position(doc_id, collection) {
            Some(p) => p,
            None => return,
        };

        let max_card = self.max_cardinality.load(Ordering::Relaxed);
        for (field_path, column) in self.columns.read().iter() {
            // Compare the resolved values first: an update that doesn't touch
            // this column costs zero allocations. Only genuine changes pay
            // for the string keys (whose comparison stays authoritative:
            // equal keys must keep no-oping).
            let old_ref = resolve_json_path(old_doc, field_path);
            let new_ref = resolve_json_path(new_doc, field_path);
            if old_ref == new_ref {
                continue;
            }
            let old_val = old_ref.map(value_to_string_key);
            let new_val = new_ref.map(value_to_string_key);
            if old_val != new_val {
                column.change(pos, old_val.as_deref(), new_val, max_card);
            }
        }
    }

    /// Called when a collection is dropped: surgically remove its positions
    /// and column bits. Acceleration for every other collection stays live
    /// — this path used to `clear()` the WHOLE accelerator and flip ready
    /// off with nothing to re-arm it until restart (F1d). During a rebuild
    /// the drop queues like any other delta.
    pub fn on_drop_collection(&self, collection: &str) {
        let Some(_live) = self.change_live(|| PendingOp::DropCollection(collection.to_string()))
        else {
            return;
        };
        self.drop_collection_live(collection);
    }

    fn drop_collection_live(&self, collection: &str) {
        // Positions before columns (the global lock order); membership goes
        // first inside remove_collection, so scoped scans exclude the
        // collection before any bits move.
        let removed = self.positions.remove_collection(collection);
        if removed.is_empty() {
            return;
        }
        for column in self.columns.read().values() {
            column.subtract(&removed);
        }
        // hole_count rose by the removed count, so a large drop naturally
        // schedules the >25%-holes compaction rebuild, which reclaims the
        // position space.
    }

    /// Reset ALL accelerator state. Only the rebuild protocol
    /// (`begin_rebuild`) uses this — collection drops go through the
    /// surgical `on_drop_collection` and never disable acceleration.
    pub fn clear(&self) {
        self.set_ready(false);
        self.empty();
        self.over_budget.store(false, Ordering::Release);
        self.profiler.reset();
    }

    /// Let go of every position and every bitmap. `ready` is false by now:
    /// a query that asks from here on is told no, and one that asked before
    /// sees the generation move.
    fn empty(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.positions.clear();
        for column in self.columns.read().values() {
            column.clear();
        }
    }

    /// Enter rebuild mode: queries already fall back (ready flips false),
    /// CRUD hooks switch to the pending queue once those under way are
    /// through, and only then are the maps cleared — nothing can assign a
    /// position against a counter that is about to reset (S2-1).
    pub fn begin_rebuild(&self) {
        self.set_ready(false);
        {
            let _hooks = self.hooks.write();
            let mut q = self.pending.lock();
            q.clear();
            self.rebuild_active.store(true, Ordering::Release);
        }
        self.clear();
    }

    /// Drain the deltas that arrived during the rebuild window
    /// (idempotently — the scan may have already indexed some of them),
    /// leave rebuild mode, and start serving. The drain holds the queue
    /// lock, so hooks block for its (bounded) duration and then observe
    /// `rebuild_active == false`; nothing can slip between drain and flag.
    pub fn finish_rebuild(&self) {
        let mut q = self.pending.lock();
        for op in q.drain(..) {
            match op {
                PendingOp::Insert(coll, id, doc) => {
                    // The scan indexes any doc committed before it visited
                    // the doc's key; one that has a position keeps it.
                    self.insert_live(&coll, &id, &doc);
                }
                // delete_live no-ops when the scan never saw the doc.
                PendingOp::Delete(coll, id, doc) => self.delete_live(&coll, &id, &doc),
                PendingOp::Update(coll, id, old, new) => {
                    if self.positions.get_position(&id, &coll).is_some() {
                        // Bitmap ops are idempotent, so this is safe whether
                        // the scan saw the old or the new value.
                        self.update_live(&coll, &id, &old, &new);
                    } else {
                        // The scan never saw the doc (inserted mid-scan past
                        // its region, then updated) — index its new state.
                        self.insert_live(&coll, &id, &new);
                    }
                }
                // Idempotent: no-ops on an absent membership entry.
                PendingOp::DropCollection(coll) => self.drop_collection_live(&coll),
            }
        }
        self.rebuild_active.store(false, Ordering::Release);
        drop(q);
        self.set_ready(!self.is_off() && !self.is_over_budget());
    }

    /// Rebuild the accelerator from one collection's documents (used by
    /// benchmarks; the server's batched rebuild loop lives in main.rs).
    #[allow(dead_code)]
    pub fn rebuild_from_storage(&self, collection: &str, docs: &[(String, Value)]) {
        self.begin_rebuild();

        let start = std::time::Instant::now();
        self.rebuild_batch(collection, docs);

        let elapsed = start.elapsed();
        let count = docs.len();
        {
            let cols = self.columns.read();
            let col_names: Vec<&str> = cols.keys().map(|s| s.as_str()).collect();
            info!(
                docs = count,
                elapsed_ms = elapsed.as_millis(),
                fields = ?col_names,
                "Scan accelerator rebuilt"
            );
        }

        self.finish_rebuild();
    }

    /// Process one collection's batch during incremental rebuild. Applies
    /// LIVE (this is the rebuild's own feed — it must not queue against
    /// itself), and holds what there is by then to the budget: over it, the
    /// caller ends the rebuild (`is_over_budget`).
    pub fn rebuild_batch(&self, collection: &str, docs: &[(String, Value)]) {
        for (doc_id, doc) in docs {
            self.insert_live(collection, doc_id, doc);
        }
        self.hold_to_budget();
    }

    // ── Query (bitmap_scan) ─────────────────────────────────────────────

    /// Attempt to resolve a filter entirely or partially via bitmaps,
    /// scoped to `collection`. Returns None if the filter cannot be handled
    /// by bitmaps at all. The position space and value bitmaps are GLOBAL
    /// across collections; the final membership intersection is what keeps
    /// counts, bare-page windows, and aggregate inputs collection-correct
    /// (F1 — un-scoped answers counted and paged other collections' docs).
    pub fn bitmap_scan(&self, collection: &str, filter: &FilterNode) -> Option<BitmapScanResult> {
        if !self.is_ready() {
            return None;
        }
        let mut result = self.bitmap_scan_inner(filter)?;
        self.positions
            .scope_to_collection(&mut result.bitmap, collection);
        Some(result)
    }

    fn bitmap_scan_inner(&self, filter: &FilterNode) -> Option<BitmapScanResult> {
        match filter {
            FilterNode::Comparison {
                field,
                op: FilterOp::Eq,
                value,
            } => {
                let columns = self.columns.read();
                let column = columns.get(field)?;
                let key = value_to_string_key(value);
                let bitmap = column.values()?.get(&key).cloned().unwrap_or_default();
                Some(BitmapScanResult {
                    bitmap,
                    residual_filter: None,
                })
            }

            FilterNode::Comparison {
                field,
                op: FilterOp::Ne,
                value,
            } => {
                let columns = self.columns.read();
                let column = columns.get(field)?;
                let key = value_to_string_key(value);
                let bitmaps = column.values()?;
                // The difference is a fresh bitmap, so the exists bitmap is
                // read in place; only the no-such-value arm needs its own
                // copy (the exists bitmap can be the column's largest).
                let bitmap = match bitmaps.get(&key) {
                    Some(eq_bitmap) => &*column.exists_bitmap.read() - eq_bitmap,
                    None => column.exists_bitmap.read().clone(),
                };
                Some(BitmapScanResult {
                    bitmap,
                    residual_filter: None,
                })
            }

            FilterNode::Comparison {
                field,
                op: FilterOp::In,
                value,
            } => {
                let columns = self.columns.read();
                let column = columns.get(field)?;
                let values = value.as_array()?;
                let bitmaps = column.values()?;
                let mut result = RoaringBitmap::new();
                for v in values {
                    let key = value_to_string_key(v);
                    if let Some(bitmap) = bitmaps.get(&key) {
                        result |= bitmap;
                    }
                }
                Some(BitmapScanResult {
                    bitmap: result,
                    residual_filter: None,
                })
            }

            FilterNode::Comparison {
                field,
                op: FilterOp::Exists,
                value,
            } => {
                let should_exist = value.as_bool().unwrap_or(true);
                let columns = self.columns.read();
                let column = columns.get(field)?;
                let exists = column.exists()?.clone();
                if should_exist {
                    Some(BitmapScanResult {
                        bitmap: exists,
                        residual_filter: None,
                    })
                } else {
                    // $exists: false — need all positions minus exists bitmap.
                    // We don't have a "universe" bitmap, so fall back.
                    None
                }
            }

            FilterNode::And(children) => {
                let mut result: Option<RoaringBitmap> = None;
                let mut residual_children: Vec<FilterNode> = Vec::new();

                for child in children {
                    match self.bitmap_scan_inner(child) {
                        Some(BitmapScanResult {
                            bitmap,
                            residual_filter,
                        }) => {
                            result = Some(match result {
                                Some(existing) => existing & &bitmap,
                                None => bitmap,
                            });
                            if let Some(residual) = residual_filter {
                                residual_children.push(residual);
                            }
                        }
                        None => {
                            residual_children.push(child.clone());
                        }
                    }
                }

                let bitmap = result?; // At least one child must be bitmap-resolvable

                let residual = match residual_children.len() {
                    0 => None,
                    1 => Some(residual_children.into_iter().next().unwrap()),
                    _ => Some(FilterNode::And(residual_children)),
                };

                Some(BitmapScanResult {
                    bitmap,
                    residual_filter: residual,
                })
            }

            FilterNode::Or(children) => {
                // A $or is bitmap-servable ONLY with full coverage: the plan's
                // residual_filter is applied as a CONJUNCTION over bitmap-matched
                // docs, so a partially-covered $or would execute as an intersection
                // (covered-arm docs post-filtered by the uncovered arm; uncovered-arm
                // docs never loaded). Partial coverage bails to the fallback
                // strategies; per-arm union planning is H-P3.1 territory.
                if children.is_empty() {
                    return None;
                }
                let mut bitmap_result = RoaringBitmap::new();
                for child in children {
                    match self.bitmap_scan_inner(child) {
                        Some(BitmapScanResult {
                            bitmap,
                            residual_filter: None,
                        }) => {
                            bitmap_result |= &bitmap;
                        }
                        _ => return None,
                    }
                }
                Some(BitmapScanResult {
                    bitmap: bitmap_result,
                    residual_filter: None,
                })
            }

            // $not and other ops — not bitmap-eligible
            _ => None,
        }
    }

    // ── Aggregation helpers ─────────────────────────────────────────────

    /// Count the documents of `collection` per value of a bitmap field, or
    /// those of them in `matched` (for $group + $count aggregation, without
    /// and with a $match). A value none of them has is left out: its bits
    /// are other collections'. One without the field is counted under
    /// `null`, where the group stage puts it when it reads the document.
    /// Returns None if the field doesn't have a bitmap column that answers.
    pub fn count_by_field(
        &self,
        collection: &str,
        field: &str,
        matched: Option<&RoaringBitmap>,
    ) -> Option<Vec<(String, u64)>> {
        let columns = self.columns.read();
        // Held until everything is counted: a document that is a member by
        // now has its bit in this column, or lacks the field.
        let bitmaps = columns.get(field)?.values()?;
        let mut members = self.positions.members(collection);
        if let Some(matched) = matched {
            members &= matched;
        }
        let mut without = members.len();
        let mut result = Vec::new();
        for (value, bitmap) in bitmaps.iter() {
            let count = bitmap.intersection_len(&members);
            if count > 0 {
                without = without.saturating_sub(count);
                result.push((value.clone(), count));
            }
        }
        if without > 0 {
            let null = value_to_string_key(&Value::Null);
            match result.iter_mut().find(|(value, _)| *value == null) {
                Some((_, count)) => *count += without,
                None => result.push((null, without)),
            }
        }
        Some(result)
    }

    /// Whether the field has a bitmap column that answers.
    pub fn has_column(&self, field: &str) -> bool {
        self.columns
            .read()
            .get(field)
            .is_some_and(|column| !column.is_disabled())
    }

    // ── Stats ───────────────────────────────────────────────────────────

    pub fn stats(&self) -> AcceleratorStats {
        // Single `columns` guard scope: calling total_memory_bytes() while
        // holding it re-acquires `columns.read()`, and parking_lot readers
        // queued behind a waiting writer (configure_fields / auto-detect /
        // clear / load_from_disk) deadlock on re-entry. Sum column memory in
        // the same pass instead and touch every other lock after the guard
        // drops.
        let mut column_stats = Vec::new();
        let mut columns_memory = 0usize;
        {
            let columns = self.columns.read();
            for (field, column) in columns.iter() {
                let memory_bytes = column.memory_bytes();
                columns_memory += memory_bytes;
                column_stats.push(ColumnStat {
                    field: field.clone(),
                    cardinality: column.cardinality.load(Ordering::Relaxed),
                    memory_bytes,
                    disabled: column.is_disabled(),
                });
            }
        }
        let mut collection_positions: Vec<CollectionPositions> = self
            .positions
            .by_collection
            .read()
            .iter()
            .map(|(name, bm)| CollectionPositions {
                collection: name.clone(),
                positions: bm.len(),
            })
            .collect();
        collection_positions.sort_by(|a, b| a.collection.cmp(&b.collection));
        AcceleratorStats {
            ready: self.is_ready(),
            total_positions: self.positions.len(),
            collections: collection_positions,
            columns: column_stats,
            memory_bytes: columns_memory + self.positions.memory_bytes(),
            memory_budget_bytes: self.config.read().max_memory_bytes,
            over_budget: self.is_over_budget(),
        }
    }

    #[allow(dead_code)]
    pub fn profiler(&self) -> &CardinalityProfiler {
        &self.profiler
    }

    // ── Disk Persistence ────────────────────────────────────────────────

    /// Write what the accelerator holds beside the data, for the next start.
    /// `sequence` is the last write it holds (`Storage::sequence`), and a
    /// start takes the snapshot only where that is still the last write there
    /// is (`load_from_disk`). So the caller asks for one when nothing was
    /// written for a while: every hook of those writes has run by then.
    /// `last_write` is asked once more when everything is in hand, since a
    /// write in that moment is in it under the number before its own. And
    /// `has_room` is asked for the snapshot's size before a byte is written:
    /// it is beside the one there is until it takes its place.
    pub fn persist_to_disk(
        &self,
        data_dir: &Path,
        name: &str,
        sequence: u64,
        last_write: &dyn Fn() -> u64,
        has_room: &dyn Fn(u64) -> bool,
    ) -> Result<(), std::io::Error> {
        if !self.is_ready()
            || !self.has_columns()
            || self.snapshot_at.load(Ordering::Relaxed) == sequence
        {
            return Ok(());
        }

        // Snapshot everything we need under the shortest possible guard scopes,
        // then drop all guards before any blocking I/O. Earlier revisions held
        // reader guards on `pos_to_id` + `id_to_pos` + `columns` + per-column
        // `value_bitmaps` + `exists_bitmap` across `fs::write` calls. Under
        // parking_lot writer-fairness, a queued writer from `on_insert` /
        // `on_update` would cause every subsequent reader in this function to
        // block, producing a hard process-wide deadlock under sustained ingest.
        //
        // Peak transient allocation at 2M docs × ~11 fields: ~300-400 MB
        // (dominated by the positions Vec clone). Budget for this if pushing
        // past 10M docs on small hosts.
        let before = self.generation();
        let pos_to_id = self.positions.pos_to_id.read().clone();
        let next_pos = self.positions.next_pos.load(Ordering::Relaxed);
        let by_collection = self.positions.by_collection.read().clone();
        let columns: Vec<ColumnSnapshot> = self
            .columns
            .read()
            .iter()
            .map(|(field, column)| ColumnSnapshot {
                field_path: field.clone(),
                disabled: column.is_disabled(),
                value_bitmaps: column.value_bitmaps.read().clone(),
                exists_bitmap: column.exists_bitmap.read().clone(),
            })
            .collect();
        if !self.is_ready() || self.generation() != before || last_write() != sequence {
            return Ok(());
        }

        // From here on, no RwLock guards are held. All I/O runs lock-free.
        let dir = data_dir.join("bitmap").join(name);
        let making = being_made(data_dir, name);
        remove_if_there(&making)?;

        // An id takes itself, its quotes and a comma.
        let ids: usize = pos_to_id
            .iter()
            .map(|slot| slot.as_ref().map_or(5, |id| id.len() + 3))
            .sum();
        let bitmaps: usize = by_collection
            .iter()
            .chain(columns.iter().flat_map(|column| {
                std::iter::once((&column.field_path, &column.exists_bitmap))
                    .chain(&column.value_bitmaps)
            }))
            .map(|(named, bitmap)| bitmap.serialized_size() + FILE_OF_A_BITMAP + 2 * named.len())
            .sum();
        if !has_room((ids + bitmaps) as u64) {
            return Ok(());
        }

        let written = Self::write_snapshot(&making, &pos_to_id, next_pos, &by_collection, &columns)
            .and_then(|mut meta| {
                meta["sequence"] = sequence.into();
                meta["max_cardinality"] = self.max_cardinality.load(Ordering::Relaxed).into();
                fs::write(making.join("snapshot.json"), serde_json::to_vec(&meta)?)
            });
        if let Err(e) = written {
            // A disk that filled up is not kept full by it.
            remove_if_there(&making)?;
            return Err(e);
        }

        // Beside the one there was, and in its place now that it is whole.
        self.snapshot_at.store(NO_SNAPSHOT, Ordering::Relaxed);
        remove_if_there(&dir)?;
        fs::rename(&making, &dir)?;
        self.snapshot_at.store(sequence, Ordering::Relaxed);
        Ok(())
    }

    /// Write a snapshot's bitmaps into `making`, and say what its
    /// `snapshot.json` holds of them.
    fn write_snapshot(
        making: &Path,
        pos_to_id: &[Option<Arc<str>>],
        next_pos: u32,
        by_collection: &HashMap<String, RoaringBitmap>,
        columns: &[ColumnSnapshot],
    ) -> Result<Value, std::io::Error> {
        fs::create_dir_all(making)?;
        let write = |file: String, bitmap: &RoaringBitmap| -> Result<Value, std::io::Error> {
            let mut bytes = Vec::with_capacity(bitmap.serialized_size());
            bitmap.serialize_into(&mut bytes)?;
            fs::write(making.join(&file), &bytes)?;
            Ok(serde_json::json!({"file": file, "len": bitmap.len()}))
        };

        let mut memberships = Vec::new();
        for (i, (collection, members)) in by_collection.iter().enumerate() {
            let bitmap = write(format!("membership_{i}.roaring"), members)?;
            memberships.push(serde_json::json!({"collection": collection, "bitmap": bitmap}));
        }
        let mut columns_meta = Vec::new();
        for (i, column) in columns.iter().enumerate() {
            let mut values = Vec::new();
            for (v, (key, bitmap)) in column.value_bitmaps.iter().enumerate() {
                let bitmap = write(format!("column_{i}_value_{v}.roaring"), bitmap)?;
                values.push(serde_json::json!({"key": key, "bitmap": bitmap}));
            }
            columns_meta.push(serde_json::json!({
                "field": column.field_path,
                "disabled": column.disabled,
                "exists": write(format!("column_{i}_exists.roaring"), &column.exists_bitmap)?,
                "values": values,
            }));
        }
        // Serde's `Arc<T>` Serialize impl is gated behind the `rc` feature,
        // which we don't enable: borrowed `&str` references instead.
        let ids: Vec<Option<&str>> = pos_to_id.iter().map(|slot| slot.as_deref()).collect();
        Ok(serde_json::json!({
            "format": BITMAP_SNAPSHOT_FORMAT,
            "next_pos": next_pos,
            "ids": ids,
            "memberships": memberships,
            "columns": columns_meta,
        }))
    }

    /// S2-2 restart reconciliation, beside the sequence a snapshot is held
    /// to (`load_from_disk`): what was loaded agrees with storage's counts,
    /// checked PER COLLECTION (a total that happens to balance across
    /// collections would mask a skew), and it carries no membership for a
    /// collection that is gone. On any mismatch the caller must rebuild from
    /// storage instead of serving.
    pub fn snapshot_matches(&self, expected: &HashMap<String, u64>) -> bool {
        let members = self.positions.by_collection.read();
        for (coll, want) in expected {
            let have = members.get(coll.as_str()).map(|m| m.len()).unwrap_or(0);
            if have != *want {
                return false;
            }
        }
        members
            .iter()
            .all(|(coll, m)| m.is_empty() || expected.contains_key(coll))
    }

    /// Take the snapshot that an earlier run left, if it is of this very
    /// state: `sequence` is the last write there is, so nothing was written
    /// after the snapshot (an update would show in no count), and it was made
    /// for the same fields under the same cap. Returns whether it was taken.
    /// One that is not is removed, and the caller rebuilds from storage.
    pub fn load_from_disk(&self, data_dir: &Path, name: &str, sequence: u64) -> bool {
        // One whose writing was cut short is of no use to anybody.
        if let Err(e) = remove_if_there(&being_made(data_dir, name)) {
            warn!(error = %e, "What was left of a bitmap snapshot could not be removed");
        }
        let dir = data_dir.join("bitmap").join(name);
        if !dir.exists() {
            return false;
        }
        match self.read_snapshot(&dir, sequence) {
            Ok(snapshot) => {
                info!(
                    positions = snapshot.next_pos,
                    columns = snapshot.columns.len(),
                    "Scan accelerator loaded from disk"
                );
                self.install(snapshot);
                self.snapshot_at.store(sequence, Ordering::Relaxed);
                true
            }
            Err(why) => {
                info!(%why, "The scan accelerator's snapshot is not taken; rebuilding from storage");
                if let Err(e) = remove_if_there(&dir) {
                    warn!(error = %e, "The scan accelerator's snapshot could not be removed");
                }
                false
            }
        }
    }

    /// The snapshot in `dir`, whole, or why it is not taken.
    fn read_snapshot(&self, dir: &Path, sequence: u64) -> Result<Snapshot, String> {
        // An older format has no such file.
        let text =
            fs::read(dir.join("snapshot.json")).map_err(|e| format!("it is not read: {e}"))?;
        let meta: Value =
            serde_json::from_slice(&text).map_err(|e| format!("it is not read: {e}"))?;
        let number = |name: &str| meta.get(name).and_then(Value::as_u64);
        if number("format") != Some(BITMAP_SNAPSHOT_FORMAT) {
            return Err("it is of another format".to_string());
        }
        if number("sequence") != Some(sequence) {
            return Err("it is of another state of the data".to_string());
        }
        if number("max_cardinality") != Some(self.max_cardinality.load(Ordering::Relaxed).into()) {
            return Err("it was made under another --bitmap-max-cardinality".to_string());
        }

        let part = |of: &Value, name: &str| {
            of.get(name)
                .cloned()
                .ok_or_else(|| format!("it lacks '{name}'"))
        };
        let list = |of: &Value, name: &str| match part(of, name)? {
            Value::Array(items) => Ok(items),
            _ => Err(format!("its '{name}' is no list")),
        };
        let text = |of: &Value, name: &str| match part(of, name)? {
            Value::String(text) => Ok(text),
            _ => Err(format!("its '{name}' is no text")),
        };
        let bitmap = |of: &Value, name: &str| -> Result<RoaringBitmap, String> {
            let entry = part(of, name)?;
            let file = text(&entry, "file")?;
            let bytes = fs::read(dir.join(&file)).map_err(|e| format!("{file}: {e}"))?;
            let bitmap =
                RoaringBitmap::deserialize_from(&bytes[..]).map_err(|e| format!("{file}: {e}"))?;
            if entry.get("len").and_then(Value::as_u64) != Some(bitmap.len()) {
                return Err(format!("{file} is not the one that was written"));
            }
            Ok(bitmap)
        };

        let mut columns = Vec::new();
        for column in list(&meta, "columns")? {
            let mut value_bitmaps = HashMap::new();
            for value in list(&column, "values")? {
                value_bitmaps.insert(text(&value, "key")?, bitmap(&value, "bitmap")?);
            }
            columns.push(ColumnSnapshot {
                field_path: text(&column, "field")?,
                disabled: part(&column, "disabled")? == Value::Bool(true),
                value_bitmaps,
                exists_bitmap: bitmap(&column, "exists")?,
            });
        }
        let made_for: HashSet<&str> = columns.iter().map(|c| c.field_path.as_str()).collect();
        let asked: HashSet<String> = self.columns.read().keys().cloned().collect();
        if made_for.len() != asked.len() || !made_for.iter().all(|field| asked.contains(*field)) {
            return Err("it was made for other --bitmap-fields".to_string());
        }

        let mut by_collection = HashMap::new();
        for membership in list(&meta, "memberships")? {
            by_collection.insert(
                text(&membership, "collection")?,
                bitmap(&membership, "bitmap")?,
            );
        }
        let pos_to_id: Vec<Option<Arc<str>>> = list(&meta, "ids")?
            .into_iter()
            .map(|id| match id {
                Value::String(id) => Some(Arc::from(id)),
                _ => None,
            })
            .collect();
        let has_id = |pos: u32| matches!(pos_to_id.get(pos as usize), Some(Some(_)));
        if !by_collection
            .values()
            .all(|members| members.iter().all(has_id))
        {
            return Err("it lacks the id of a document it holds".to_string());
        }
        Ok(Snapshot {
            next_pos: number("next_pos").ok_or("it lacks 'next_pos'")? as u32,
            pos_to_id,
            by_collection,
            columns,
        })
    }

    /// Put a snapshot in place of what the accelerator holds (nothing yet:
    /// this runs before anything is served).
    fn install(&self, snapshot: Snapshot) {
        let mut ids: HashMap<String, HashMap<Arc<str>, u32>> = HashMap::new();
        let mut id_bytes = 0;
        for (collection, members) in &snapshot.by_collection {
            let of = ids.entry(collection.clone()).or_default();
            for pos in members {
                if let Some(Some(id)) = snapshot.pos_to_id.get(pos as usize) {
                    id_bytes += entry_bytes(id);
                    of.insert(Arc::clone(id), pos);
                }
            }
        }
        let held: usize = ids.values().map(HashMap::len).sum();
        let holes = (snapshot.next_pos as usize).saturating_sub(held);
        self.positions.id_bytes.store(id_bytes, Ordering::Relaxed);
        self.positions
            .hole_count
            .store(holes as u32, Ordering::Relaxed);
        self.positions
            .next_pos
            .store(snapshot.next_pos, Ordering::Relaxed);
        *self.positions.id_to_pos.write() = ids;
        *self.positions.pos_to_id.write() = snapshot.pos_to_id;
        *self.positions.by_collection.write() = snapshot.by_collection;

        let columns = self.columns.read();
        for from in snapshot.columns {
            let Some(column) = columns.get(&from.field_path) else {
                continue; // `read_snapshot` compared the fields
            };
            let cardinality = match from.disabled {
                true => self.max_cardinality.load(Ordering::Relaxed),
                false => from.value_bitmaps.len() as u32,
            };
            *column.value_bitmaps.write() = from.value_bitmaps;
            *column.exists_bitmap.write() = from.exists_bitmap;
            column.cardinality.store(cardinality, Ordering::Relaxed);
            column.disabled.store(from.disabled, Ordering::Release);
        }
    }
}

/// Remove a directory of the snapshot's, which may not be there.
/// Where a snapshot is written before it takes the place of the last one.
fn being_made(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("bitmap").join(format!("{name}.new"))
}

/// What a bitmap's file takes beside its bytes and its name, at the most: the
/// rest of its last block, and its line in `snapshot.json`.
const FILE_OF_A_BITMAP: usize = 4096 + 128;

fn remove_if_there(dir: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ── AcceleratorStats ────────────────────────────────────────────────────────

pub struct AcceleratorStats {
    pub ready: bool,
    pub total_positions: u32,
    /// Live positions per collection (the F1 scoping data, surfaced so a
    /// deployment can verify per-collection counts against `/_collections`).
    pub collections: Vec<CollectionPositions>,
    pub columns: Vec<ColumnStat>,
    pub memory_bytes: usize,
    pub memory_budget_bytes: u64,
    pub over_budget: bool,
}

pub struct CollectionPositions {
    pub collection: String,
    pub positions: u64,
}

pub struct ColumnStat {
    pub field: String,
    pub cardinality: u32,
    pub memory_bytes: usize,
    /// More distinct values than the cap: the column answers nothing.
    pub disabled: bool,
}

// ── CardinalityProfiler ─────────────────────────────────────────────────────

/// Profiles field cardinality during the first N inserts to auto-detect
/// which fields are suitable for bitmap tracking.
pub struct CardinalityProfiler {
    /// field_path -> set of observed distinct values
    observed: RwLock<HashMap<String, HashSet<String>>>,
    sample_count: AtomicU32,
    sample_target: AtomicU32,
    done: AtomicBool,
    /// If true, skip profiling (fields were explicitly configured)
    skip: bool,
}

impl CardinalityProfiler {
    pub fn new(skip: bool) -> Self {
        CardinalityProfiler {
            observed: RwLock::new(HashMap::new()),
            sample_count: AtomicU32::new(0),
            sample_target: AtomicU32::new(10_000),
            done: AtomicBool::new(skip),
            skip,
        }
    }

    /// Set how many inserts to profile before detection completes
    /// (`--bitmap-sample-size`). Was a no-op placeholder until the flag was
    /// wired up; a zero target is clamped to 1 so detection still terminates.
    pub fn set_sample_target(&self, target: u32) {
        self.sample_target.store(target.max(1), Ordering::Relaxed);
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn reset(&self) {
        if !self.skip {
            self.observed.write().clear();
            self.sample_count.store(0, Ordering::Relaxed);
            self.done.store(false, Ordering::Relaxed);
        }
    }

    /// Observe a document during the profiling phase.
    fn observe(&self, doc: &Value) {
        if self.done.load(Ordering::Relaxed) {
            return;
        }

        let count = self.sample_count.fetch_add(1, Ordering::Relaxed) + 1;

        if let Some(obj) = doc.as_object() {
            let mut observed = self.observed.write();
            for (key, value) in obj {
                // Skip system fields
                if key.starts_with('_') {
                    continue;
                }

                // Top-level field
                let val_key = value_to_string_key(value);
                observed.entry(key.clone()).or_default().insert(val_key);

                // One level of nesting
                if let Value::Object(inner) = value {
                    for (inner_key, inner_value) in inner {
                        if inner_key.starts_with('_') {
                            continue;
                        }
                        let path = format!("{key}.{inner_key}");
                        let val_key = value_to_string_key(inner_value);
                        observed.entry(path).or_default().insert(val_key);
                    }
                }
            }
        }

        if count >= self.sample_target.load(Ordering::Relaxed) {
            self.done.store(true, Ordering::Relaxed);
        }
    }

    /// Analyze profiled data and return fields suitable for bitmap tracking.
    pub fn analyze(&self, max_cardinality: u32) -> Vec<(String, u32)> {
        let observed = self.observed.read();
        let mut results: Vec<(String, u32)> = Vec::new();

        for (field, values) in observed.iter() {
            let card = values.len() as u32;
            if card > 0 && card < max_cardinality {
                results.push((field.clone(), card));
            } else if card >= max_cardinality {
                info!(
                    field = field,
                    cardinality = card,
                    "Skipping bitmap for high-cardinality field"
                );
            }
        }

        // Sort by cardinality ascending (most selective first)
        results.sort_by_key(|(_, c)| *c);
        results
    }

    /// Consume the profiler's observed data (frees memory).
    pub fn finish(&self) {
        self.observed.write().clear();
        self.done.store(true, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn sample_count(&self) -> u32 {
        self.sample_count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn accel(fields: &[&str]) -> ScanAccelerator {
        let a = ScanAccelerator::new(AcceleratorConfig {
            bitmap_fields: fields.iter().map(|s| s.to_string()).collect(),
            max_cardinality: 1000,
            max_memory_bytes: 0,
        });
        a.set_ready(true);
        a
    }

    fn exists_len(a: &ScanAccelerator, field: &str) -> u64 {
        a.columns
            .read()
            .get(field)
            .unwrap()
            .exists_bitmap
            .read()
            .len()
    }

    fn eq_filter(field: &str, value: Value) -> crate::query::filter::FilterNode {
        crate::query::filter::FilterNode::Comparison {
            field: field.to_string(),
            op: crate::query::filter::FilterOp::Eq,
            value,
        }
    }

    /// A document is a member of its collection once its bits are in every
    /// column. It was one before, and a group asked in between found a
    /// document without a field that every document has.
    #[test]
    fn a_document_is_seen_with_all_of_its_fields_or_not_at_all() {
        const DOCS: usize = 40_000;
        let a = accel(&["kind"]);
        let null = value_to_string_key(&Value::Null);
        let inserted = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for i in 0..DOCS {
                    a.on_insert("c", &format!("d{i}"), &json!({"kind": "x"}));
                }
                inserted.store(true, Ordering::Release);
            });
            let mut without = 0;
            while !inserted.load(Ordering::Acquire) && !writer.is_finished() {
                let groups = a.count_by_field("c", "kind", None).unwrap();
                without += groups.iter().filter(|(value, _)| *value == null).count();
            }
            assert_eq!(without, 0, "answers with a document that lacks the field");
        });
        let groups = a.count_by_field("c", "kind", None).unwrap();
        assert_eq!(groups.iter().map(|(_, n)| n).sum::<u64>(), DOCS as u64);
    }

    /// A write's hook gives its document no second position, wherever a
    /// rebuild that finds the document in the storage falls: the rebuild
    /// begins behind a hook that is under way, and one that comes once the
    /// rebuild is over finds the position there. The document was counted
    /// twice until the next rebuild.
    #[test]
    fn a_hook_beside_a_rebuild_leaves_its_document_one_position() {
        const ROUNDS: usize = 3_000;
        let fields: Vec<String> = (0..40).map(|i| format!("f{i}")).collect();
        let doc = Value::Object(fields.iter().map(|f| (f.clone(), json!(1))).collect());
        let a = accel(&fields.iter().map(String::as_str).collect::<Vec<_>>());
        let (written, hooked) = (AtomicU32::new(0), AtomicU32::new(0));
        let wait_for = |what: &AtomicU32, round: usize| {
            while (what.load(Ordering::Acquire) as usize) < round {
                std::hint::spin_loop();
            }
        };
        // Counted, and asserted once both threads are through.
        let mut other_than_one = 0;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    wait_for(&written, round);
                    a.on_insert("c", &format!("d{round}"), &doc);
                    hooked.store(round as u32, Ordering::Release);
                }
            });
            for round in 1..=ROUNDS {
                let stored = [(format!("d{round}"), doc.clone())];
                written.store(round as u32, Ordering::Release);
                for _ in 0..round % 300 {
                    std::hint::spin_loop();
                }
                a.begin_rebuild();
                a.rebuild_batch("c", &stored);
                a.finish_rebuild();
                wait_for(&hooked, round);
                let held = (a.positions.len(), a.positions.members("c").len());
                other_than_one += u32::from(held != (1, 1));
            }
        });
        assert_eq!(other_than_one, 0, "rounds of {ROUNDS}");
    }

    /// S2-1: CRUD hooks firing during a rebuild land in the pending queue —
    /// never in the maps the rebuild is clearing — and the drain applies
    /// them idempotently before the accelerator serves again.
    #[test]
    fn rebuild_queues_hooks_and_drains_idempotently() {
        let a = accel(&["f"]);
        a.on_insert("c1", "a", &json!({"f": "x"}));
        a.on_insert("c1", "b", &json!({"f": "y"}));

        a.begin_rebuild();
        assert!(!a.is_ready());

        // Concurrent-writer stand-ins while the rebuild owns the maps:
        // a brand-new doc the scan will never see, a delete of a doc the
        // scan WILL see, and an update of a doc the scan sees (new value).
        a.on_insert("c1", "c", &json!({"f": "x"}));
        a.on_delete("c1", "b", &json!({"f": "y"}));
        a.on_update("c1", "a", &json!({"f": "x"}), &json!({"f": "z"}));
        assert_eq!(
            a.positions.len(),
            0,
            "hooks must not touch the cleared maps mid-rebuild"
        );

        // The "scan": storage at visit time still shows a (already updated
        // to z — scans read post-commit state) and b (its delete raced in
        // after the scan passed it).
        a.rebuild_batch(
            "c1",
            &[
                ("a".to_string(), json!({"f": "z"})),
                ("b".to_string(), json!({"f": "y"})),
            ],
        );
        a.finish_rebuild();
        assert!(a.is_ready());

        // a: seen by scan, update drained idempotently (stays at z, once).
        // b: drained delete removed it. c: drained insert added it.
        assert_eq!(a.positions.len(), 2);
        assert!(a.positions.get_position("a", "c1").is_some());
        assert!(a.positions.get_position("b", "c1").is_none());
        assert!(a.positions.get_position("c", "c1").is_some());

        let z = a.bitmap_scan("c1", &eq_filter("f", json!("z"))).unwrap();
        assert_eq!(z.bitmap.len(), 1, "a counted exactly once under z");
        let x = a.bitmap_scan("c1", &eq_filter("f", json!("x"))).unwrap();
        assert_eq!(x.bitmap.len(), 1, "c counted exactly once under x");
        let y = a.bitmap_scan("c1", &eq_filter("f", json!("y"))).unwrap();
        assert_eq!(y.bitmap.len(), 0, "b fully gone");
    }

    /// S2-1 dedup: a doc whose insert-hook fired mid-rebuild AND was seen by
    /// the scan (committed before the scan reached it) gets exactly one
    /// position — the drain inserts only if absent.
    #[test]
    fn rebuild_drain_dedups_scan_seen_insert() {
        let a = accel(&["f"]);
        a.begin_rebuild();
        a.on_insert("c1", "dup", &json!({"f": "x"}));
        a.rebuild_batch("c1", &[("dup".to_string(), json!({"f": "x"}))]);
        a.finish_rebuild();

        assert_eq!(a.positions.len(), 1);
        let x = a.bitmap_scan("c1", &eq_filter("f", json!("x"))).unwrap();
        assert_eq!(x.bitmap.len(), 1, "one position, one bit");
    }

    /// S2-4: value keys are collision-free across types and decode back
    /// exactly. The old untagged keys collapsed number 123 onto string
    /// "123" (and null onto the string "__null__"), cross-matching bitmap
    /// eq scans and re-typing aggregate group keys.
    #[test]
    fn value_keys_round_trip_and_stay_type_disjoint() {
        let corpus = [
            json!(null),
            json!(true),
            json!(false),
            json!(123),
            json!(-1.5),
            json!("123"),
            json!("__null__"),
            json!("true"),
            json!(""),
            json!([1, 2]),
            json!({"k": "v"}),
        ];
        let mut keys = std::collections::HashSet::new();
        for v in &corpus {
            let key = value_to_string_key(v);
            assert!(keys.insert(key.clone()), "key collision for {v}: {key}");
            assert_eq!(&string_key_to_value(&key), v, "round trip for {v}");
        }
    }

    /// S2-4 (live half): a bitmap eq scan on the string "123" must not
    /// match documents holding the number 123, and vice versa.
    #[test]
    fn bitmap_eq_does_not_cross_match_types() {
        let a = accel(&["f"]);
        a.on_insert("c1", "num", &json!({"f": 123}));
        a.on_insert("c1", "str", &json!({"f": "123"}));
        a.on_insert("c1", "nul", &json!({"f": null}));
        a.on_insert("c1", "marker", &json!({"f": "__null__"}));

        let s = a.bitmap_scan("c1", &eq_filter("f", json!("123"))).unwrap();
        assert_eq!(s.bitmap.len(), 1, "string eq matches only the string doc");
        let n = a.bitmap_scan("c1", &eq_filter("f", json!(123))).unwrap();
        assert_eq!(n.bitmap.len(), 1, "number eq matches only the number doc");
        let z = a.bitmap_scan("c1", &eq_filter("f", json!(null))).unwrap();
        assert_eq!(z.bitmap.len(), 1, "null eq matches only the null doc");
        let m = a
            .bitmap_scan("c1", &eq_filter("f", json!("__null__")))
            .unwrap();
        assert_eq!(
            m.bitmap.len(),
            1,
            "the old sentinel string is just a string"
        );
    }

    /// S2-2: beside its sequence, a reloaded snapshot is held to storage's
    /// count of each collection's documents.
    #[test]
    fn stale_snapshot_fails_reconciliation_on_load() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = accel(&["f"]);
        a.on_insert("c1", "a", &json!({"f": "x"}));
        a.on_insert("c1", "b", &json!({"f": "y"}));
        a.persist_to_disk(tmp.path(), "_all", 7, &|| 7, &|_| true)
            .unwrap();
        // Written after the persist — the snapshot no longer covers storage.
        a.on_insert("c1", "c", &json!({"f": "x"}));

        let restarted = accel(&["f"]);
        assert!(restarted.load_from_disk(tmp.path(), "_all", 7));
        let expect = |n: u64| HashMap::from([("c1".to_string(), n)]);
        assert!(
            restarted.snapshot_matches(&expect(2)),
            "snapshot agrees with its own era"
        );
        assert!(
            !restarted.snapshot_matches(&expect(3)),
            "snapshot must fail reconciliation against post-persist storage"
        );
        assert!(
            !restarted.snapshot_matches(&HashMap::new()),
            "membership for a since-dropped collection must fail reconciliation"
        );
    }

    /// The invariant that lets on_delete keep the exists write lock inside
    /// the field-present guard: exists_bitmap never contains positions of
    /// docs lacking the field, so absent fields have nothing to remove.
    #[test]
    fn on_delete_missing_field_leaves_other_columns_alone() {
        let a = accel(&["kind", "tier"]);
        a.on_insert("c1", "doc-1", &json!({"kind": "a"})); // no tier
        a.on_insert("c1", "doc-2", &json!({"kind": "b", "tier": "x"}));
        assert_eq!(exists_len(&a, "kind"), 2);
        assert_eq!(exists_len(&a, "tier"), 1);

        a.on_delete("c1", "doc-1", &json!({"kind": "a"}));
        assert_eq!(exists_len(&a, "kind"), 1);
        assert_eq!(exists_len(&a, "tier"), 1); // untouched — doc-1 had none
    }

    /// An update that doesn't change a column's value must leave its bitmaps
    /// byte-identical (the zero-allocation fast path is a pure no-op).
    #[test]
    fn on_update_unchanged_column_is_noop() {
        let a = accel(&["kind", "tier"]);
        a.on_insert("c1", "doc-1", &json!({"kind": "a", "tier": "x"}));
        a.on_insert("c1", "doc-2", &json!({"kind": "a", "tier": "y"}));

        // Same values on both sides for kind; only tier changes.
        a.on_update(
            "c1",
            "doc-1",
            &json!({"kind": "a", "tier": "x"}),
            &json!({"kind": "a", "tier": "z"}),
        );

        let key = |v: &str| value_to_string_key(&json!(v));
        let cols = a.columns.read();
        let kind = cols.get("kind").unwrap();
        assert_eq!(kind.cardinality.load(Ordering::Relaxed), 1);
        assert_eq!(kind.value_bitmaps.read().get(&key("a")).unwrap().len(), 2);
        let tier = cols.get("tier").unwrap();
        let tiers = tier.value_bitmaps.read();
        assert!(!tiers.contains_key(&key("x")));
        assert_eq!(tiers.get(&key("z")).unwrap().len(), 1);
        assert_eq!(tiers.get(&key("y")).unwrap().len(), 1);
    }

    /// resolve_window windows over resolved ids (holes from deletes are
    /// skipped without consuming the window) in ascending position order.
    #[test]
    fn resolve_window_skips_holes_without_consuming_window() {
        let a = accel(&["kind"]);
        for i in 0..5 {
            a.on_insert("c1", &format!("doc-{i}"), &json!({"kind": "a"}));
        }
        a.on_delete("c1", "doc-2", &json!({"kind": "a"})); // hole at position 2

        let all: RoaringBitmap = (0u32..5).collect();
        let ids = a.positions.resolve_window(&all, 0, usize::MAX);
        assert_eq!(
            ids.iter().map(|s| s.as_ref()).collect::<Vec<_>>(),
            ["doc-0", "doc-1", "doc-3", "doc-4"]
        );

        let ids = a.positions.resolve_window(&all, 1, 2);
        assert_eq!(
            ids.iter().map(|s| s.as_ref()).collect::<Vec<_>>(),
            ["doc-1", "doc-3"]
        );
    }

    /// F1: the position space and value bitmaps are global across
    /// collections, so every answer must be intersected with the queried
    /// collection's membership — un-scoped answers counted (and bare pages
    /// ghosted) other collections' documents.
    #[test]
    fn bitmap_scan_is_collection_scoped() {
        let a = accel(&["kind"]);
        a.on_insert("c1", "a1", &json!({"kind": "x"}));
        a.on_insert("c1", "a2", &json!({"kind": "x"}));
        a.on_insert("c2", "b1", &json!({"kind": "x"}));

        let c1 = a.bitmap_scan("c1", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c1.bitmap.len(), 2);
        let c2 = a.bitmap_scan("c2", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c2.bitmap.len(), 1);
        let none = a
            .bitmap_scan("absent", &eq_filter("kind", json!("x")))
            .unwrap();
        assert_eq!(none.bitmap.len(), 0, "unknown collection scopes to empty");

        // Deletes maintain membership, not just the value bitmaps.
        a.on_delete("c1", "a2", &json!({"kind": "x"}));
        let c1 = a.bitmap_scan("c1", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c1.bitmap.len(), 1);
    }

    /// F1c: aggregate group counts are per-collection; values with no
    /// documents in the queried collection are omitted entirely.
    #[test]
    fn count_by_field_is_collection_scoped() {
        let a = accel(&["kind"]);
        a.on_insert("c1", "a1", &json!({"kind": "x"}));
        a.on_insert("c2", "b1", &json!({"kind": "x"}));
        a.on_insert("c2", "b2", &json!({"kind": "y"}));

        let mut c2 = a.count_by_field("c2", "kind", None).unwrap();
        c2.sort();
        assert_eq!(c2, vec![("sx".to_string(), 1), ("sy".to_string(), 1)]);
        let c1 = a.count_by_field("c1", "kind", None).unwrap();
        assert_eq!(
            c1,
            vec![("sx".to_string(), 1)],
            "y omitted — zero docs in c1"
        );
    }

    /// F1d: dropping a collection removes exactly its positions and bits —
    /// other collections stay accelerated and ready never flips.
    #[test]
    fn drop_collection_is_surgical() {
        let a = accel(&["kind"]);
        a.on_insert("c1", "a1", &json!({"kind": "x"}));
        a.on_insert("c2", "b1", &json!({"kind": "x"}));
        a.on_insert("c2", "b2", &json!({"kind": "y"}));

        a.on_drop_collection("c2");

        assert!(a.is_ready(), "drop must not disable acceleration");
        assert_eq!(a.positions.len(), 1, "only c1's position survives");
        assert!(a.positions.get_position("b1", "c2").is_none());
        let c2 = a.bitmap_scan("c2", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c2.bitmap.len(), 0, "dropped collection scans empty");
        let c1 = a.bitmap_scan("c1", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c1.bitmap.len(), 1, "surviving collection intact");

        // "y" existed only in c2: its bitmap emptied and was removed, so
        // cardinality reflects live values only.
        let cols = a.columns.read();
        let kind = cols.get("kind").unwrap();
        assert_eq!(kind.cardinality.load(Ordering::Relaxed), 1);
        drop(cols);

        // Idempotent.
        a.on_drop_collection("c2");
        assert_eq!(a.positions.len(), 1);
    }

    /// A drop_collection landing mid-rebuild queues like any other delta
    /// and drains after the scan — cleaning up whatever the scan indexed
    /// for the dropped collection before the drop arrived.
    #[test]
    fn drop_during_rebuild_queues_and_drains() {
        let a = accel(&["kind"]);
        a.begin_rebuild();
        a.rebuild_batch("c1", &[("a1".to_string(), json!({"kind": "x"}))]);
        a.rebuild_batch("c2", &[("b1".to_string(), json!({"kind": "x"}))]);
        a.on_drop_collection("c1"); // queued — not applied yet
        assert_eq!(a.positions.len(), 2, "drop is queued during rebuild");
        a.finish_rebuild();

        assert!(a.is_ready());
        assert_eq!(a.positions.len(), 1);
        assert!(a.positions.get_position("a1", "c1").is_none());
        let c2 = a.bitmap_scan("c2", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c2.bitmap.len(), 1);
    }

    /// A snapshot round-trips the membership map: scoped answers and the
    /// per-collection reconcile both work on a freshly loaded accelerator.
    #[test]
    fn membership_persists_and_reloads() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = accel(&["kind"]);
        a.on_insert("c1", "a1", &json!({"kind": "x"}));
        a.on_insert("c2", "b1", &json!({"kind": "x"}));
        a.on_insert("c2", "b2", &json!({"kind": "y"}));
        a.persist_to_disk(tmp.path(), "_all", 7, &|| 7, &|_| true)
            .unwrap();

        let r = accel(&["kind"]);
        assert!(r.load_from_disk(tmp.path(), "_all", 7));
        let c1 = r.bitmap_scan("c1", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c1.bitmap.len(), 1);
        let c2 = r.bitmap_scan("c2", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(c2.bitmap.len(), 1);
        let expected = HashMap::from([("c1".to_string(), 1u64), ("c2".to_string(), 2u64)]);
        assert!(r.snapshot_matches(&expected));
    }

    /// A snapshot of another format is refused on load, and removed: startup
    /// goes through a storage rebuild. The formats before the fourth have no
    /// `snapshot.json` at all.
    #[test]
    fn a_snapshot_of_another_format_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let a = accel(&["kind"]);
        a.on_insert("c1", "a1", &json!({"kind": "x"}));
        a.persist_to_disk(tmp.path(), "_all", 7, &|| 7, &|_| true)
            .unwrap();

        let dir = tmp.path().join("bitmap").join("_all");
        let meta_path = dir.join("snapshot.json");
        let mut meta: Value =
            serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
        meta["format"] = json!(3);
        fs::write(&meta_path, serde_json::to_string(&meta).unwrap()).unwrap();

        let r = accel(&["kind"]);
        assert!(!r.load_from_disk(tmp.path(), "_all", 7), "it is rebuilt");
        assert!(!dir.exists(), "and of no use to a later start");

        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("positions.meta.json"), r#"{"format": 3}"#).unwrap();
        assert!(!r.load_from_disk(tmp.path(), "_all", 7));
        assert!(!dir.exists());
    }

    /// A snapshot is taken only where it is of this very state: an update
    /// after it shows in no count, a field it was not made for would be a
    /// column that answers nothing, and another cap another set of values.
    #[test]
    fn a_snapshot_is_of_one_state_one_set_of_fields_and_one_cap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("bitmap").join("_all");
        let a = accel(&["kind"]);
        a.set_max_cardinality(3);
        a.on_insert("c1", "a1", &json!({"kind": "x", "tier": 1}));
        a.on_insert("c1", "a2", &json!({"kind": "x"}));
        a.on_delete("c1", "a2", &json!({"kind": "x"}));
        let written = |sequence| {
            a.persist_to_disk(tmp.path(), "_all", sequence, &|| sequence, &|_| true)
                .unwrap();
            dir.exists()
        };
        let restarted = |fields: &[&str], cap| {
            let r = ScanAccelerator::new(AcceleratorConfig {
                bitmap_fields: fields.iter().map(|f| f.to_string()).collect(),
                max_cardinality: cap,
                max_memory_bytes: 0,
            });
            (r.load_from_disk(tmp.path(), "_all", 7), r)
        };

        assert!(written(7));
        let (taken, r) = restarted(&["kind"], 3);
        assert!(taken);
        r.set_ready(true);
        let x = r.bitmap_scan("c1", &eq_filter("kind", json!("x"))).unwrap();
        assert_eq!(x.bitmap.len(), 1);
        assert_eq!(r.positions.memory_bytes(), a.positions.memory_bytes());
        assert_eq!(r.positions.hole_ratio(), a.positions.hole_ratio());
        // It is on the disk already: nothing is written again.
        fs::remove_dir_all(&dir).unwrap();
        r.persist_to_disk(tmp.path(), "_all", 7, &|| 7, &|_| true)
            .unwrap();
        assert!(!dir.exists());

        // One there is no room for is not begun, nor one that a write came
        // into, and what is left of one that was cut short goes.
        let left = tmp.path().join("bitmap").join("_all.new");
        for (last, room, why) in [(9, u64::MAX, "a write came"), (8, 100, "no room")] {
            fs::create_dir_all(&left).unwrap();
            let asked = std::cell::Cell::new(0);
            let has_room = |bytes: u64| {
                asked.set(bytes);
                bytes <= room
            };
            r.persist_to_disk(tmp.path(), "_all", 8, &|| last, &has_room)
                .unwrap();
            assert!(!dir.exists(), "{why}");
            assert_eq!(asked.get() > 0, last == 8, "{why}");
            assert_eq!(left.exists(), last == 9, "{why}");
        }
        fs::create_dir_all(&left).unwrap();
        assert!(!restarted(&["kind"], 3).0 && !left.exists());
        // What it asks for is what it takes, and no less.
        let asked = std::cell::Cell::new(0);
        r.persist_to_disk(tmp.path(), "_all", 8, &|| 8, &|bytes| {
            asked.set(bytes);
            true
        })
        .unwrap();
        let taken: u64 = fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum();
        assert!(asked.get() >= taken, "{} for {taken}", asked.get());
        fs::remove_dir_all(&dir).unwrap();

        for (sequence, fields, cap, why) in [
            (8, &["kind"][..], 3, "written after"),
            (7, &["kind", "tier"][..], 3, "a field more"),
            (7, &["tier"][..], 3, "another field"),
            (7, &["kind"][..], 4, "another cap"),
        ] {
            assert!(written(6) && written(sequence), "{why}");
            assert!(!restarted(fields, cap).0, "{why}");
            assert!(!dir.exists(), "{why}: it is removed");
        }

        // And a file of it that is not the one that was written.
        assert!(written(5) && written(7));
        let other = {
            let mut bytes = Vec::new();
            RoaringBitmap::from_iter([0u32, 1])
                .serialize_into(&mut bytes)
                .unwrap();
            bytes
        };
        fs::write(dir.join("column_0_value_0.roaring"), other).unwrap();
        assert!(!restarted(&["kind"], 3).0);
    }

    /// A field with more values than the cap answers nothing from then on:
    /// not for the values it had, not for "every other one", not in groups.
    /// The other columns go on, and a rebuild starts it over.
    #[test]
    fn a_column_past_its_cap_answers_nothing() {
        let a = accel(&["kind", "tier"]);
        a.set_max_cardinality(2);
        let ask = |op, value| {
            let filter = FilterNode::Comparison {
                field: "kind".to_string(),
                op,
                value,
            };
            a.bitmap_scan("c1", &filter).map(|r| r.bitmap.len())
        };
        a.on_insert("c1", "d1", &json!({"kind": "a", "tier": 1}));
        a.on_insert("c1", "d2", &json!({"kind": "b", "tier": 1}));
        assert_eq!(ask(FilterOp::Ne, json!("a")), Some(1));
        assert!(a.has_column("kind"));

        a.on_insert("c1", "d3", &json!({"kind": "c", "tier": 1}));
        assert!(!a.has_column("kind"));
        for (op, value) in [
            (FilterOp::Eq, json!("a")),
            (FilterOp::Ne, json!("a")),
            (FilterOp::In, json!(["a", "c"])),
            (FilterOp::Exists, json!(true)),
        ] {
            assert_eq!(ask(op, value), None);
        }
        assert!(a.count_by_field("c1", "kind", None).is_none());
        assert_eq!(
            a.count_by_field("c1", "tier", None),
            Some(vec![("n1".to_string(), 3)])
        );
        let kind = |a: &ScanAccelerator| {
            let stats = a.stats();
            let kind = stats.columns.iter().find(|c| c.field == "kind").unwrap();
            (kind.disabled, kind.cardinality)
        };
        assert_eq!(kind(&a), (true, 2));

        // Room again under the cap brings none of what was left out.
        a.on_delete("c1", "d3", &json!({"kind": "c", "tier": 1}));
        a.on_update("c1", "d2", &json!({"kind": "b"}), &json!({"kind": "a"}));
        assert_eq!(ask(FilterOp::Eq, json!("a")), None);

        // It stays so over a restart, until a rebuild.
        let tmp = tempfile::TempDir::new().unwrap();
        a.persist_to_disk(tmp.path(), "_all", 1, &|| 1, &|_| true)
            .unwrap();
        let r = accel(&["kind", "tier"]);
        r.set_max_cardinality(2);
        assert!(r.load_from_disk(tmp.path(), "_all", 1));
        assert_eq!(kind(&r), (true, 2));
        a.begin_rebuild();
        a.rebuild_batch("c1", &[("d1".to_string(), json!({"kind": "a"}))]);
        a.finish_rebuild();
        assert_eq!(ask(FilterOp::Eq, json!("a")), Some(1));
        assert_eq!(kind(&a), (false, 1));
    }

    /// Over its budget the accelerator holds nothing and answers nothing,
    /// for an insert after it as well, and in the middle of a rebuild: an
    /// answer from what there was room for would leave the rest out.
    #[test]
    fn over_its_budget_the_accelerator_lets_go_of_everything() {
        let docs: Vec<(String, Value)> = (0..100)
            .map(|i| (format!("doc-{i:03}"), json!({"kind": "a"})))
            .collect();
        let whole = accel(&["kind"]);
        whole.rebuild_from_storage("c1", &docs);
        let used = whole.total_memory_bytes() as u64;
        whole.set_max_memory_bytes(used);
        assert!(!whole.hold_to_budget(), "at the budget is within it");

        let ask = |a: &ScanAccelerator| a.bitmap_scan("c1", &eq_filter("kind", json!("a")));
        whole.set_max_memory_bytes(used - 1);
        let before = whole.generation();
        assert!(whole.hold_to_budget() && whole.is_over_budget());
        let during = accel(&["kind"]);
        during.set_max_memory_bytes(used - 1);
        during.rebuild_from_storage("c1", &docs);
        assert_ne!(whole.generation(), before, "a query under way asks again");
        for a in [&whole, &during] {
            a.on_insert("c1", "late", &json!({"kind": "a"}));
            assert!(!a.is_ready() && ask(a).is_none());
            assert_eq!((a.positions.len(), a.positions.memory_bytes()), (0, 0));
            assert!(a.stats().over_budget);
        }
    }

    /// Without a column no document takes a place, and turned off the
    /// accelerator does not look at one either.
    #[test]
    fn without_a_column_nothing_is_held() {
        let a = accel(&[]);
        a.set_sample_size(2);
        a.on_insert("c1", "d1", &json!({"kind": "a"}));
        assert_eq!((a.positions.len(), a.positions.memory_bytes()), (0, 0));
        assert_eq!(a.profiler().sample_count(), 1);
        a.on_insert("c1", "d2", &json!({"kind": "a"}));
        assert!(
            a.profiler().is_done(),
            "the recommendation is made as before"
        );
        assert!(!a.has_columns());

        let off = accel(&[]);
        off.turn_off();
        off.on_insert("c1", "d1", &json!({"kind": "a"}));
        off.on_update("c1", "d1", &json!({"kind": "a"}), &json!({"kind": "b"}));
        off.on_delete("c1", "d1", &json!({"kind": "b"}));
        assert_eq!((off.positions.len(), off.profiler().sample_count()), (0, 0));

        // Turned off by a rebuild that could not read a collection: it does
        // not go on with the ones it had read.
        let half = accel(&["kind"]);
        half.begin_rebuild();
        half.rebuild_batch("c1", &[("d1".to_string(), json!({"kind": "a"}))]);
        half.on_insert("c1", "d2", &json!({"kind": "a"}));
        half.turn_off();
        half.finish_rebuild();
        assert!(!half.is_ready());
        assert_eq!(
            (half.positions.len(), half.positions.memory_bytes()),
            (0, 0)
        );
    }

    /// An id names a document within its collection: two collections may
    /// each hold one of the same id, and a change of the one is none of the
    /// other's.
    #[test]
    fn two_collections_may_hold_a_document_of_the_same_id() {
        let a = accel(&["kind"]);
        let ask = |collection, value| {
            let found = a.bitmap_scan(collection, &eq_filter("kind", json!(value)));
            found.unwrap().bitmap.len()
        };
        a.on_insert("c1", "same", &json!({"kind": "x"}));
        a.on_insert("c2", "same", &json!({"kind": "x"}));
        a.on_update("c1", "same", &json!({"kind": "x"}), &json!({"kind": "y"}));
        assert_eq!((ask("c1", "x"), ask("c1", "y")), (0, 1));
        assert_eq!((ask("c2", "x"), ask("c2", "y")), (1, 0));
        a.on_delete("c1", "same", &json!({"kind": "y"}));
        assert_eq!(
            (ask("c1", "y"), ask("c2", "x"), a.positions.len()),
            (0, 1, 1)
        );
        a.on_drop_collection("c2");
        assert_eq!((ask("c2", "x"), a.positions.len()), (0, 0));
        assert!(a.positions.is_empty());
    }
}
