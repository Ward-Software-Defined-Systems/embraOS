//! What the service keeps, under its own directory (`embra_boot::qnm::STORE_DIR`).
//!
//! Each soul has a directory of its own there, named by the soul's hash
//! ([`soul_dir`]): nothing that was learned under one soul is read under
//! another, whatever the files say of themselves. The directory of the soul
//! used before the current one is kept, older ones go ([`give_up_older_souls`]).
//!
//! In a soul's directory:
//! - Symlink-refusing `0700` directory initialization (strictly isolated from `soul.sha256` and
//!   `soul.invariant` per Hard Engineering Rule #3).
//! - SHA-256-manifested CBOR checkpoints (`checkpoints/{active,previous,shadow}.cbor`) with
//!   atomic temp-write + `sync_all` + `rename` rotation and automatic corrupt-checkpoint fallback.
//! - CRC32-framed bounded circular transition ring (`replay.ring`) resilient to truncated tail writes.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use burn_ndarray::NdArrayDevice;
use burn_tensor::backend::Backend;
use embra_qnm::{
    CouplingConfig, EmaTargetEncoder,EpochGateState, GraphPoissonAlgebra, QnmModelCheckpointDto,
    QnmWorldModel, SlimTransitionSampleDto, TransitionSample, TransitionSampleDto,
};
use nalgebra::DVector;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

/// Legacy 4-byte record magic for `"QNR1"` `replay.ring` frames.
const REPLAY_MAGIC_V1: [u8; 4] = *b"QNR1";

/// Compact, bit-exact 4-byte record magic for `"QNR2"` `replay.ring` frames (`SlimTransitionSampleDto`).
const REPLAY_MAGIC_V2: [u8; 4] = *b"QNR2";

/// Schema format version for `/embra/data/qnm/<soul>/state.cbor` arena & epoch-gate persistence (`F4`).
pub const QNM_ARENA_STATE_FORMAT_VERSION: u32 = 1;

/// Validated-bound arena trajectory & epoch-gate snapshot persisted at `/embra/data/qnm/<soul>/state.cbor`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedArenaStateDto {
    pub format_version: u32,
    pub soul_sha256: String,
    pub n_generators: usize,
    pub m_edges: usize,
    pub model_generation: u64,
    pub x_t: Vec<f64>,
    pub psi_ker_initial: Vec<f64>,
    pub epoch_gate: EpochGateState,
}

/// Maximum single serialized transition frame size (`4 MiB` guard against corrupt length headers).
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Hard byte ceiling (`16 MiB`) on `/embra/data/qnm/<soul>/replay.ring`, so that what the service
/// keeps under a soul (with the files a compaction writes beside the ring and the model
/// checkpoints) stays small beside what else is on DATA.
pub const MAX_REPLAY_RING_BYTES: u64 = 16 * 1024 * 1024;

/// Post-compaction target byte watermark (`12 MiB`) when byte-budget eviction triggers.
const COMPACT_TARGET_RING_BYTES: usize = (MAX_REPLAY_RING_BYTES as usize * 3) / 4;

/// Outcome of loading `/embra/data/qnm/<soul>/checkpoints/` at daemon startup or rollback.
pub enum CheckpointLoadOutcome<B: Backend> {
    LoadedActive {
        model: QnmWorldModel<B>,
        ema: EmaTargetEncoder<B>,
    },
    RolledBackToPrevious {
        model: QnmWorldModel<B>,
        ema: EmaTargetEncoder<B>,
        active_error: String,
    },
    ColdBaseline {
        degraded_due_to_corruption: bool,
        reason: Option<String>,
    },
}

/// Persistent checkpoint and `replay.ring` manager rooted at `/embra/data/qnm/<soul>`.
pub struct QnmStore {
    state_dir: PathBuf,
    checkpoints_dir: PathBuf,
    replay_path: PathBuf,
    replay_capacity: usize,
    next_seq: u64,
    records_on_disk: usize,
    bytes_on_disk: u64,
    append_file: File,
    /// What DATA keeps free beside what the service writes: below it nothing is written.
    floor_bytes: u64,
}

/// The form of what the service keeps under a soul. A directory that names another form is
/// another release's: it is left as it is, and nothing of it is read.
pub const STORE_FORMAT: u32 = 1;
const FORMAT_MARK: &str = "format";

/// A soul's directory as this release finds it.
#[derive(Debug, PartialEq, Eq)]
pub enum SoulDir {
    /// Its form is this release's: what is kept there is read and written.
    Ready(PathBuf),
    /// Another release wrote it in a form this one does not read. `found` is what the mark
    /// says, cut to a few characters.
    OtherForm { found: String },
}

/// How much room the filesystem of `dir` has left for a program that is not root.
fn free_bytes(dir: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a C string that outlives the call, and `stat` is room for one `statvfs`,
    // which the call fills when it answers 0.
    let filled = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } == 0;
    if !filled {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call answered 0, so it wrote the whole structure.
    let stat = unsafe { stat.assume_init() };
    // Both are 64 bits wide on the targets the OS is built for.
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

impl QnmStore {
    /// Opens or initializes `state_dir`, recovering valid `replay.ring` transitions.
    pub fn open(
        state_dir: &Path,
        replay_capacity: usize,
        expected_n_anchors: Option<usize>,
    ) -> Result<(Self, VecDeque<TransitionSample>)> {
        guard_sacred_soul_paths(state_dir)?;
        ensure_secure_dir(state_dir)?;
        let checkpoints_dir = state_dir.join("checkpoints");
        ensure_secure_dir(&checkpoints_dir)?;

        let replay_path = state_dir.join("replay.ring");
        reject_symlink_if_present(&replay_path)?;

        let cap = replay_capacity.max(4);
        let (mut recovered, max_seq, raw_count, had_corrupt_tail) =
            recover_replay_ring(&replay_path, cap, expected_n_anchors)?;
        let initial_bytes = std::fs::metadata(&replay_path).map_or(0, |m| m.len());

        let mut store = Self {
            state_dir: state_dir.to_path_buf(),
            checkpoints_dir,
            replay_path: replay_path.clone(),
            replay_capacity: cap,
            next_seq: max_seq + 1,
            records_on_disk: raw_count,
            bytes_on_disk: initial_bytes,
            append_file: open_append_secure(&replay_path)?,
            floor_bytes: embra_boot::layout::DATA_RESERVE_MIB * embra_boot::layout::MIB,
        };

        if had_corrupt_tail || raw_count > cap * 2 || initial_bytes > MAX_REPLAY_RING_BYTES {
            store.compact_replay_ring(&mut recovered)?;
        }

        Ok((store, recovered))
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The same store with another floor of free room, for a test of a disk that is nearly full.
    pub fn with_floor(mut self, bytes: u64) -> Self {
        self.floor_bytes = bytes;
        self
    }

    /// Whether DATA has its reserve free: the service shares the partition with the database,
    /// which needs room to go on, and writes nothing once less than the reserve is left
    /// (`embra_boot::layout::DATA_RESERVE_MIB`, as the swarm service does).
    fn room_to_write(&self) -> Result<()> {
        let free = free_bytes(&self.state_dir).with_context(|| format!("the room left at {} could not be read", self.state_dir.display()))?;
        if free < self.floor_bytes {
            bail!("less room is left than the {} MiB DATA keeps free: nothing is written", self.floor_bytes / embra_boot::layout::MIB);
        }
        Ok(())
    }

    pub fn checkpoints_dir(&self) -> &Path {
        &self.checkpoints_dir
    }

    pub fn replay_path(&self) -> &Path {
        &self.replay_path
    }

    /// Appends one closed [`TransitionSample`] to `replay.ring` and updates `in_memory_ring`,
    /// compacting the on-disk file atomically whenever historical tombstones exceed `2 * capacity`
    /// or total disk usage would exceed [`MAX_REPLAY_RING_BYTES`].
    pub fn append_transition(
        &mut self,
        in_memory_ring: &mut VecDeque<TransitionSample>,
        sample: TransitionSample,
    ) -> Result<u64> {
        self.room_to_write()?;
        let seq = self.next_seq;
        self.next_seq += 1;

        let frame = encode_replay_frame(seq, &sample)?;
        let frame_bytes = frame.len() as u64;

        if in_memory_ring.len() >= self.replay_capacity {
            in_memory_ring.pop_front();
        }
        in_memory_ring.push_back(sample);

        if self.records_on_disk + 1 > self.replay_capacity * 2
            || self.bytes_on_disk.saturating_add(frame_bytes) > MAX_REPLAY_RING_BYTES
        {
            self.compact_replay_ring(in_memory_ring)?;
            return Ok(in_memory_ring.len() as u64);
        }

        self.append_file
            .write_all(&frame)
            .context("failed to append frame to replay.ring")?;
        self.append_file
            .flush()
            .context("failed to flush replay.ring")?;
        self.records_on_disk += 1;
        self.bytes_on_disk = self.bytes_on_disk.saturating_add(frame_bytes);

        Ok(in_memory_ring.len() as u64)
    }

    /// Syncs `replay.ring` data to stable storage before clean `SIGTERM` shutdown.
    pub fn sync_replay(&self) -> Result<()> {
        self.append_file
            .sync_all()
            .context("failed to fsync replay.ring")
    }

    /// Atomically persists validated arena state `x_t` and `EpochGateState` to
    /// `/embra/data/qnm/<soul>/state.{cbor,sha256}` (`F4`).
    pub fn save_arena_state(&self, dto: &PersistedArenaStateDto) -> Result<()> {
        self.room_to_write()?;
        let mut cbor_bytes = Vec::new();
        ciborium::into_writer(dto, &mut cbor_bytes)
            .map_err(|e| anyhow::anyhow!("CBOR arena state encode failed: {e}"))?;
        let digest_hex = hex::encode(Sha256::digest(&cbor_bytes));

        let state_cbor = self.state_dir.join("state.cbor");
        let state_sha = self.state_dir.join("state.sha256");
        write_atomic_secure(&state_cbor, &cbor_bytes)?;
        write_atomic_secure(&state_sha, format!("{digest_hex}\n").as_bytes())?;
        sync_dir(&self.state_dir)?;
        Ok(())
    }

    /// Restores `/embra/data/qnm/<soul>/state.cbor` iff `active_model_generation >= 1` (`Validated`) and
    /// the stored snapshot matches `(soul_sha256, n_generators, m_edges, active_model_generation)`
    /// with finite coordinates within the Casimir tolerance (`F4`).
    pub fn load_validated_arena_state(
        &self,
        alg: &GraphPoissonAlgebra,
        soul_sha256: &str,
        active_model_generation: u64,
    ) -> Option<(DVector<f64>, DVector<f64>, EpochGateState)> {
        if active_model_generation == 0 {
            return None;
        }
        let state_cbor = self.state_dir.join("state.cbor");
        let state_sha = self.state_dir.join("state.sha256");
        if !state_cbor.exists() && !state_sha.exists() {
            return None;
        }
        let (bytes, _) = match read_and_verify_blob(&state_cbor, &state_sha) {
            Ok(ok) => ok,
            Err(e) => {
                warn!(error = %e, "ignoring invalid or corrupt state.cbor; reseeding arena from genesis");
                return None;
            }
        };
        let Ok(dto) = ciborium::from_reader::<PersistedArenaStateDto, _>(bytes.as_slice()) else {
            warn!("failed to decode state.cbor CBOR; reseeding arena from genesis");
            return None;
        };
        if dto.format_version != QNM_ARENA_STATE_FORMAT_VERSION
            || dto.soul_sha256 != soul_sha256
            || dto.n_generators != alg.vertex_dim()
            || dto.m_edges != alg.edge_dim()
            || dto.model_generation != active_model_generation
            || dto.x_t.len() != alg.vertex_dim()
            || dto.psi_ker_initial.len() != alg.vertex_casimir_dim()
            || !dto.x_t.iter().all(|v| v.is_finite())
            || !dto.psi_ker_initial.iter().all(|v| v.is_finite())
        {
            info!(
                stored_gen = dto.model_generation,
                active_gen = active_model_generation,
                "state.cbor binding does not match active validated checkpoint; reseeding arena from genesis"
            );
            return None;
        }

        let x_t = DVector::from_vec(dto.x_t);
        let psi_ker_0 = DVector::from_vec(dto.psi_ker_initial);
        if alg.vertex_casimir_dim() > 0 {
            let psi_now = alg.vertex_casimir_coords(&x_t);
            if (&psi_now - &psi_ker_0).amax() > 1e-7 {
                warn!("state.cbor vertex-Casimir drift exceeded 1e-7; reseeding arena from genesis");
                return None;
            }
        }
        Some((x_t, psi_ker_0, dto.epoch_gate))
    }

    /// Atomically writes `dto` to `shadow.{cbor,sha256}`, rotates a verified `active` to `previous`,
    /// and promotes `shadow` $\to$ `active`.
    pub fn promote_checkpoint(&self, dto: &QnmModelCheckpointDto) -> Result<()> {
        self.room_to_write()?;
        let mut cbor_bytes = Vec::new();
        ciborium::into_writer(dto, &mut cbor_bytes)
            .map_err(|e| anyhow::anyhow!("CBOR checkpoint encode failed: {e}"))?;
        let digest_hex = hex::encode(Sha256::digest(&cbor_bytes));

        let shadow_cbor = self.checkpoints_dir.join("shadow.cbor");
        let shadow_sha = self.checkpoints_dir.join("shadow.sha256");
        write_atomic_secure(&shadow_cbor, &cbor_bytes)?;
        write_atomic_secure(&shadow_sha, format!("{digest_hex}\n").as_bytes())?;

        // Rotate existing `active` -> `previous` ONLY if `active` passes SHA-256 integrity,
        // ensuring a corrupt `active` can never overwrite a healthy `previous`.
        let active_cbor = self.checkpoints_dir.join("active.cbor");
        let active_sha = self.checkpoints_dir.join("active.sha256");
        if let Ok((verified_active_bytes, verified_active_hex)) =
            read_and_verify_blob(&active_cbor, &active_sha)
        {
            let prev_cbor = self.checkpoints_dir.join("previous.cbor");
            let prev_sha = self.checkpoints_dir.join("previous.sha256");
            write_atomic_secure(&prev_cbor, &verified_active_bytes)?;
            write_atomic_secure(&prev_sha, format!("{verified_active_hex}\n").as_bytes())?;
        }

        std::fs::rename(&shadow_cbor, &active_cbor)
            .context("failed to rename shadow.cbor -> active.cbor")?;
        std::fs::rename(&shadow_sha, &active_sha)
            .context("failed to rename shadow.sha256 -> active.sha256")?;
        sync_dir(&self.checkpoints_dir)?;
        Ok(())
    }

    /// Loads `active` checkpoint if valid; on corruption, automatically rolls back to `previous`,
    /// or to cold `H_0` baseline if neither verifies.
    pub fn load_best_checkpoint<B: Backend>(
        &self,
        expected_cfg: &CouplingConfig,
        device: &B::Device,
    ) -> CheckpointLoadOutcome<B> {
        let active_cbor = self.checkpoints_dir.join("active.cbor");
        let active_sha = self.checkpoints_dir.join("active.sha256");
        let prev_cbor = self.checkpoints_dir.join("previous.cbor");
        let prev_sha = self.checkpoints_dir.join("previous.sha256");

        let active_exists = active_cbor.exists() || active_sha.exists();
        if !active_exists && !prev_cbor.exists() {
            return CheckpointLoadOutcome::ColdBaseline {
                degraded_due_to_corruption: false,
                reason: None,
            };
        }

        let active_err = match load_single_checkpoint::<B>(
            &active_cbor,
            &active_sha,
            expected_cfg,
            device,
        ) {
            Ok((model, ema)) => {
                info!(
                    generation = model.generation,
                    "restored verified active QNM checkpoint"
                );
                return CheckpointLoadOutcome::LoadedActive { model, ema };
            }
            Err(e) => format!("{e:#}"),
        };

        warn!(
            error = %active_err,
            "active QNM checkpoint failed verification; attempting rollback to previous"
        );

        match load_single_checkpoint::<B>(&prev_cbor, &prev_sha, expected_cfg, device) {
            Ok((model, ema)) => {
                // Heal `active` on disk from the verified `previous` copy
                if let Ok((bytes, sha_hex)) = read_and_verify_blob(&prev_cbor, &prev_sha) {
                    let _ = write_atomic_secure(&active_cbor, &bytes);
                    let _ = write_atomic_secure(&active_sha, format!("{sha_hex}\n").as_bytes());
                    let _ = sync_dir(&self.checkpoints_dir);
                }
                warn!(
                    generation = model.generation,
                    "rolled back to verified previous QNM checkpoint"
                );
                CheckpointLoadOutcome::RolledBackToPrevious {
                    model,
                    ema,
                    active_error: active_err,
                }
            }
            Err(prev_err) => {
                let combined = format!("active failed ({active_err}); previous failed ({prev_err:#})");
                warn!(
                    reason = %combined,
                    "no valid QNM checkpoint found; falling back to pure H_0 baseline"
                );
                CheckpointLoadOutcome::ColdBaseline {
                    degraded_due_to_corruption: true,
                    reason: Some(combined),
                }
            }
        }
    }

    fn compact_replay_ring(&mut self, ring: &mut VecDeque<TransitionSample>) -> Result<()> {
        // Encode newest-first so we retain the freshest transitions fitting under
        // `COMPACT_TARGET_RING_BYTES` (always keeping at least 4 samples for mini-batching).
        let mut newest_first_dtos: Vec<Vec<u8>> = Vec::with_capacity(ring.len());
        let mut approx_bytes = 0usize;
        for sample in ring.iter().rev() {
            let mut payload = Vec::new();
            ciborium::into_writer(&sample.to_slim_dto(), &mut payload)
                .map_err(|e| anyhow::anyhow!("failed to encode replay transition CBOR: {e}"))?;
            let frame_len = 20 + payload.len();
            if newest_first_dtos.len() >= 4 && approx_bytes + frame_len > COMPACT_TARGET_RING_BYTES
            {
                break;
            }
            approx_bytes += frame_len;
            newest_first_dtos.push(payload);
        }

        let keep_count = newest_first_dtos.len();
        while ring.len() > keep_count {
            ring.pop_front();
        }
        newest_first_dtos.reverse();

        let base_seq = self.next_seq.saturating_sub(keep_count as u64).max(1);
        let mut buf = Vec::with_capacity(approx_bytes);
        for (offset, payload) in newest_first_dtos.into_iter().enumerate() {
            let seq = base_seq + offset as u64;
            let seq_bytes = seq.to_le_bytes();
            let len_bytes = (payload.len() as u32).to_le_bytes();
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(&seq_bytes);
            hasher.update(&payload);
            let crc_bytes = hasher.finalize().to_le_bytes();

            buf.extend_from_slice(&REPLAY_MAGIC_V2);
            buf.extend_from_slice(&seq_bytes);
            buf.extend_from_slice(&len_bytes);
            buf.extend_from_slice(&crc_bytes);
            buf.extend_from_slice(&payload);
        }

        write_atomic_secure(&self.replay_path, &buf)?;
        sync_dir(&self.state_dir)?;
        self.append_file = open_append_secure(&self.replay_path)?;
        self.records_on_disk = ring.len();
        self.bytes_on_disk = buf.len() as u64;
        Ok(())
    }
}

/// What giving up the model in use came to ([`QnmStore::roll_back`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RollbackOutcome {
    /// The model before it verifies and is the one in use now. It is the
    /// only one: a second roll-back finds none.
    ToPrevious,
    /// No model before it verifies: both are gone, and the service starts
    /// from a new one.
    ToBaseline,
}

impl QnmStore {
    /// Gives up the model in use, on embrad's word that its invariant check
    /// failed (`--roll-back once`), before anything is loaded: the model
    /// before it takes its place where it verifies, otherwise both go. The
    /// arena's stored state names the generation it was kept under, so it
    /// is not read back over another model.
    pub fn roll_back(&self) -> Result<RollbackOutcome> {
        let [active_cbor, active_sha, prev_cbor, prev_sha] =
            ["active.cbor", "active.sha256", "previous.cbor", "previous.sha256"].map(|name| self.checkpoints_dir.join(name));
        let gone = |path: &Path| match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("failed to remove {}", path.display())),
        };
        if let Ok((bytes, sha_hex)) = read_and_verify_blob(&prev_cbor, &prev_sha) {
            write_atomic_secure(&active_cbor, &bytes)?;
            write_atomic_secure(&active_sha, format!("{sha_hex}\n").as_bytes())?;
            gone(&prev_cbor)?;
            gone(&prev_sha)?;
            sync_dir(&self.checkpoints_dir)?;
            return Ok(RollbackOutcome::ToPrevious);
        }
        for path in [&active_cbor, &active_sha, &prev_cbor, &prev_sha] {
            gone(path)?;
        }
        sync_dir(&self.checkpoints_dir)?;
        Ok(RollbackOutcome::ToBaseline)
    }
}

/// How many other souls' directories are kept beside the current one's.
pub const OTHER_SOULS_KEPT: usize = 1;

/// The file whose writing marks a soul's directory as the one used last.
const OPENED_MARK: &str = "opened";

/// Whether a name is a soul's hash as the seal stores it: 64 lowercase
/// hexadecimal digits. Nothing else is taken for a directory's name.
fn is_soul_hash(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The directory of one soul's files under the service's own, made ready:
/// the service's directory and the soul's, each `0700` and no link, and
/// the soul's marked as the one used last.
pub fn soul_dir(store_dir: &Path, soul_sha256: &str) -> Result<SoulDir> {
    if !is_soul_hash(soul_sha256) {
        bail!("{soul_sha256:?} is no soul's hash: no directory is named after it");
    }
    ensure_secure_dir(store_dir)?;
    let dir = store_dir.join(soul_sha256);
    ensure_secure_dir(&dir)?;
    // The form first: a directory another release wrote in another form is not marked as
    // used, not read and not written. One without a mark is of the first form, which had none.
    let mark = dir.join(FORMAT_MARK);
    reject_symlink_if_present(&mark)?;
    match std::fs::read_to_string(&mark) {
        Ok(text) if text.trim() == STORE_FORMAT.to_string() => {}
        Ok(text) => return Ok(SoulDir::OtherForm { found: text.trim().chars().filter(|c| !c.is_control()).take(24).collect() }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => write_atomic_secure(&mark, format!("{STORE_FORMAT}\n").as_bytes())?,
        Err(e) => return Err(e).with_context(|| format!("the form of {} could not be read", dir.display())),
    }
    write_atomic_secure(&dir.join(OPENED_MARK), b"")?;
    Ok(SoulDir::Ready(dir))
}

/// Removes the directories of souls other than `current` but the
/// [`OTHER_SOULS_KEPT`] used last, and says which went. Only a directory
/// that is named as a soul's hash is one: anything else in the service's
/// directory is left alone, and a directory that cannot be removed is
/// left, with a warning.
pub fn give_up_older_souls(store_dir: &Path, current: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(store_dir) else {
        return Vec::new();
    };
    let mut others: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = std::fs::symlink_metadata(entry.path()).ok()?;
            (meta.is_dir() && is_soul_hash(&name) && name != current).then(|| (meta.modified().unwrap_or(std::time::UNIX_EPOCH), name))
        })
        .collect();
    // The one used last first; the name settles two of one time.
    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut gone = Vec::new();
    for (_, name) in others.into_iter().skip(OTHER_SOULS_KEPT) {
        match std::fs::remove_dir_all(store_dir.join(&name)) {
            Ok(()) => gone.push(name),
            Err(e) => warn!(soul = %name, error = %e, "an older soul's directory could not be removed"),
        }
    }
    gone
}

/// Convenience helper for CPU `NdArray<f32>` checkpoint loading.
pub fn load_cpu_checkpoint(
    store: &QnmStore,
    expected_cfg: &CouplingConfig,
) -> CheckpointLoadOutcome<burn_ndarray::NdArray<f32>> {
    store.load_best_checkpoint(expected_cfg, &NdArrayDevice::Cpu)
}

fn load_single_checkpoint<B: Backend>(
    cbor_path: &Path,
    sha_path: &Path,
    expected_cfg: &CouplingConfig,
    device: &B::Device,
) -> Result<(QnmWorldModel<B>, EmaTargetEncoder<B>)> {
    let (bytes, _) = read_and_verify_blob(cbor_path, sha_path)?;
    let dto: QnmModelCheckpointDto = ciborium::from_reader(bytes.as_slice())
        .map_err(|e| anyhow::anyhow!("CBOR checkpoint decode failed at {}: {e}", cbor_path.display()))?;
    QnmWorldModel::from_checkpoint_dto(&dto, expected_cfg, device)
        .map_err(|e| anyhow::anyhow!("checkpoint tensor validation failed: {e}"))
}

fn read_and_verify_blob(cbor_path: &Path, sha_path: &Path) -> Result<(Vec<u8>, String)> {
    reject_symlink_if_present(cbor_path)?;
    reject_symlink_if_present(sha_path)?;
    let expected_hex = std::fs::read_to_string(sha_path)
        .with_context(|| format!("missing or unreadable sha256 sidecar {}", sha_path.display()))?
        .trim()
        .to_ascii_lowercase();
    if expected_hex.len() != 64 || !expected_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("malformed sha256 sidecar at {}", sha_path.display());
    }
    let bytes = std::fs::read(cbor_path)
        .with_context(|| format!("missing or unreadable checkpoint {}", cbor_path.display()))?;
    let actual_hex = hex::encode(Sha256::digest(&bytes));
    if actual_hex != expected_hex {
        bail!(
            "checkpoint SHA-256 mismatch at {} (expected {}, computed {})",
            cbor_path.display(),
            expected_hex,
            actual_hex
        );
    }
    Ok((bytes, actual_hex))
}

fn encode_replay_frame(seq: u64, sample: &TransitionSample) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    ciborium::into_writer(&sample.to_slim_dto(), &mut payload)
        .map_err(|e| anyhow::anyhow!("failed to encode replay transition CBOR: {e}"))?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!(
            "transition payload {} bytes exceeds MAX_FRAME_BYTES {}",
            payload.len(),
            MAX_FRAME_BYTES
        );
    }
    let seq_bytes = seq.to_le_bytes();
    let len_bytes = (payload.len() as u32).to_le_bytes();
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&seq_bytes);
    hasher.update(&payload);
    let crc_bytes = hasher.finalize().to_le_bytes();

    let mut frame = Vec::with_capacity(20 + payload.len());
    frame.extend_from_slice(&REPLAY_MAGIC_V2);
    frame.extend_from_slice(&seq_bytes);
    frame.extend_from_slice(&len_bytes);
    frame.extend_from_slice(&crc_bytes);
    frame.extend_from_slice(&payload);
    Ok(frame)
}

fn recover_replay_ring(
    path: &Path,
    capacity: usize,
    expected_n_anchors: Option<usize>,
) -> Result<(VecDeque<TransitionSample>, u64, usize, bool)> {
    let mut ring = VecDeque::with_capacity(capacity);
    if !path.exists() {
        return Ok((ring, 0, 0, false));
    }
    let file = File::open(path)
        .with_context(|| format!("failed to open replay.ring at {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut max_seq = 0u64;
    let mut raw_count = 0usize;
    let mut had_corrupt_tail = false;

    loop {
        let mut header = [0u8; 20];
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }

        let is_v2 = if header[0..4] == REPLAY_MAGIC_V2 {
            true
        } else if header[0..4] == REPLAY_MAGIC_V1 {
            false
        } else {
            warn!("replay.ring frame magic mismatch; truncating corrupt tail");
            had_corrupt_tail = true;
            break;
        };
        let seq = u64::from_le_bytes(header[4..12].try_into().unwrap());
        let len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(header[16..20].try_into().unwrap());
        if len == 0 || len > MAX_FRAME_BYTES {
            warn!(len, "replay.ring invalid frame length; truncating corrupt tail");
            had_corrupt_tail = true;
            break;
        }

        let mut payload = vec![0u8; len];
        if reader.read_exact(&mut payload).is_err() {
            warn!("replay.ring truncated frame payload; discarding incomplete tail record");
            had_corrupt_tail = true;
            break;
        }

        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&header[4..12]);
        hasher.update(&payload);
        if hasher.finalize() != expected_crc {
            warn!(seq, "replay.ring CRC32 mismatch; truncating corrupt tail");
            had_corrupt_tail = true;
            break;
        }

        let (sample_n_anchors, decoded_sample) = if is_v2 {
            let Ok(dto) = ciborium::from_reader::<SlimTransitionSampleDto, _>(payload.as_slice())
            else {
                warn!(seq, "replay.ring QNR2 CBOR decode error; truncating corrupt tail");
                had_corrupt_tail = true;
                break;
            };
            let n_a = dto.ego_t.n_anchors;
            (n_a, TransitionSample::from_slim_dto(dto))
        } else {
            let Ok(dto) = ciborium::from_reader::<TransitionSampleDto, _>(payload.as_slice()) else {
                warn!(seq, "replay.ring QNR1 CBOR decode error; truncating corrupt tail");
                had_corrupt_tail = true;
                break;
            };
            let n_a = dto.ego_t.n_anchors;
            (n_a, TransitionSample::from_dto(dto))
        };

        if let Some(n_exp) = expected_n_anchors
            && sample_n_anchors != n_exp
        {
            warn!(
                seq,
                found = sample_n_anchors,
                expected = n_exp,
                "skipping replay.ring sample from different soul dimension"
            );
            continue;
        }
        let Ok(sample) = decoded_sample else {
            warn!(seq, "replay.ring non-finite or malformed sample; truncating tail");
            had_corrupt_tail = true;
            break;
        };

        max_seq = max_seq.max(seq);
        raw_count += 1;
        if ring.len() >= capacity {
            ring.pop_front();
        }
        ring.push_back(sample);
    }

    Ok((ring, max_seq, raw_count, had_corrupt_tail))
}

fn guard_sacred_soul_paths(state_dir: &Path) -> Result<()> {
    let text = state_dir.to_string_lossy();
    if text.contains("soul.sha256") || text.contains("soul.invariant") {
        bail!(
            "refusing QNM state_dir {} overlapping sacred soul continuity files",
            state_dir.display()
        );
    }
    Ok(())
}

fn ensure_secure_dir(dir: &Path) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("failed to create directory {}", dir.display()));
        }
    }
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("failed to stat {}", dir.display()))?;
    if !meta.is_dir() {
        bail!("{} is not a real directory (symlinks refused)", dir.display());
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to chmod 0700 {}", dir.display()))?;
    Ok(())
}

fn reject_symlink_if_present(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("refusing symlink at {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn open_append_secure(path: &Path) -> Result<File> {
    reject_symlink_if_present(path)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("failed to open {} for append", path.display()))
}

fn write_atomic_secure(path: &Path, bytes: &[u8]) -> Result<()> {
    reject_symlink_if_present(path)?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("path {} lacks filename", path.display()))?;
    let tmp_path = path.with_file_name(format!("{}.tmp", file_name.to_string_lossy()));
    let _ = std::fs::remove_file(&tmp_path);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to rename {} -> {}", tmp_path.display(), path.display()))
}

fn sync_dir(dir: &Path) -> Result<()> {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
