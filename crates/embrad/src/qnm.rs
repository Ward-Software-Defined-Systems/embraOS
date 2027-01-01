//! Keeper for `embra-qnmd` (`127.0.0.1:50004`, `QNM-BRIDGE-SPEC.md` §5):
//! - Non-blocking supervision after `embra-trustd` and `wardsondb` soul verification succeed.
//! - 5-second `GetHealthAndInvariants` reconciliation with automatic atomic rollback of
//!   `/embra/state/qnm/checkpoints/active` to `previous` (or pure `H_0` baseline) and daemon
//!   restart whenever `psi_residual > 1e-7`.
//! - `STRATUM_SOMATIC` service, sleep-safe GPU (`gpu_meter`), network lease (`net_lease`), and
//!   storage-slot delta emission authenticated with `embra-qnmd`'s boot token.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use embra_boot::{gpu_meter, net_lease};
use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
use embra_common::proto::qnm::v1::{
    EdgeDelta, HealthRequest, HealthResponse, NodeDelta, PushWorldDeltasRequest, Stratum,
};
use embra_common::tls;
use sha2::{Digest, Sha256};
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// Installed binary path for `embra-qnmd`.
pub const PROGRAM: &str = "/usr/bin/embra-qnmd";
/// Ephemeral tmpfs log file for `embra-qnmd`.
pub const LOG_PATH: &str = "/embra/ephemeral/embra-qnmd.log";
/// Persistent state directory owned exclusively by `embra-qnmd` (`GEMINI.md` Rule #3).
pub const STATE_DIR: &str = "/embra/state/qnm";
/// Maximum permitted Casimir drift before `embrad` rolls `active` back (`QNM-BRIDGE-SPEC.md` §5).
pub const PSI_RESIDUAL_ROLLBACK_MAX: f64 = 1e-7;

/// Per-tick RPC deadline so reconciliation never stalls on an unresponsive co-processor.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Maximum consecutive unready startup exits before holding off for the boot.
const UNREADY_EXITS_MAX: u32 = 3;
/// Periodic full somatic refresh cadence in 5-second ticks (6 ticks = 30 s).
const SOMATIC_HEARTBEAT_TICKS: u32 = 6;

/// Summary of one supervised service unit for `STRATUM_SOMATIC` telemetry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SomaticService {
    pub name: String,
    pub running: bool,
    pub restarts: u32,
}

/// Outcome of rolling `/embra/state/qnm/checkpoints/active` back after an invariant breach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RollbackOutcome {
    /// Restored verified `previous.{cbor,sha256}` into `active.{cbor,sha256}` and consumed `previous`.
    RolledBackToPrevious,
    /// Removed `active.{cbor,sha256}` so the next `embra-qnmd` start loads pure `H_0` baseline.
    ResetToBaseline,
}

/// Filesystem and endpoint paths for `qnm::Keeper` (overridden by unit tests).
#[derive(Clone, Debug)]
pub(crate) struct Paths {
    pub program: PathBuf,
    pub log: PathBuf,
    pub state_dir: PathBuf,
    pub tokens_dir: PathBuf,
    pub ca: PathBuf,
    pub port: u16,
    pub trust_addr: SocketAddr,
    pub wardsondb_url: String,
    pub wardsondb_key_file: PathBuf,
    pub net_dir: PathBuf,
    pub sysfs_drm: PathBuf,
    pub proc_root: PathBuf,
}

impl Paths {
    pub(crate) fn os() -> Self {
        Self {
            program: PathBuf::from(PROGRAM),
            log: PathBuf::from(LOG_PATH),
            state_dir: PathBuf::from(STATE_DIR),
            tokens_dir: PathBuf::from(tls::TOKENS_DIR),
            ca: PathBuf::from(tls::CA_PATH),
            port: tls::QNM_PORT,
            trust_addr: tls::TRUST_ADDRESS,
            wardsondb_url: tls::DATABASE_URL.to_string(),
            wardsondb_key_file: PathBuf::from(tls::DATABASE_API_KEY),
            net_dir: PathBuf::from(net_lease::NET_DIR),
            sysfs_drm: PathBuf::from(gpu_meter::SYSFS_DRM),
            proc_root: PathBuf::from(gpu_meter::PROC),
        }
    }
}

/// CLI arguments passed to `embra-qnmd` when spawned by `embrad`.
pub(crate) fn qnm_args(paths: &Paths) -> Vec<String> {
    vec![
        "--grpc".to_string(),
        format!("127.0.0.1:{}", paths.port),
        "--trust-addr".to_string(),
        paths.trust_addr.to_string(),
        "--tokens-dir".to_string(),
        paths.tokens_dir.display().to_string(),
        "--state-dir".to_string(),
        paths.state_dir.display().to_string(),
        "--wardsondb-url".to_string(),
        paths.wardsondb_url.clone(),
        "--wardsondb-key-file".to_string(),
        paths.wardsondb_key_file.display().to_string(),
    ]
}

/// Spawns `embra-qnmd` with a scrubbed environment, closed parent descriptors, and `no_new_privs`.
fn qnm_program(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    embra_boot::exec::stdio_alone(command.as_std_mut());
    // SAFETY: runs between fork and exec and invokes only async-signal-safe `prctl`.
    unsafe {
        command.pre_exec(|| {
            let (set, none): (libc::c_ulong, libc::c_ulong) = (1, 0);
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, set, none, none, none) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

struct Running {
    child: Child,
    answered_once: bool,
}

pub(crate) struct Keeper {
    enabled: bool,
    paths: Paths,
    service: Option<Running>,
    unready_exits: u32,
    missing_logged: bool,
    rollbacks: u64,
    gpu_sampler: gpu_meter::Sampler,
    last_somatic_fingerprint: Option<String>,
    ticks_since_push: u32,
}

impl Keeper {
    pub(crate) fn new(enabled: bool) -> Self {
        Self::with_paths(enabled, Paths::os())
    }

    pub(crate) fn with_paths(enabled: bool, paths: Paths) -> Self {
        let gpu_sampler =
            gpu_meter::Sampler::new(paths.sysfs_drm.clone(), paths.proc_root.clone());
        Self {
            enabled,
            paths,
            service: None,
            unready_exits: 0,
            missing_logged: false,
            rollbacks: 0,
            gpu_sampler,
            last_somatic_fingerprint: None,
            ticks_since_push: 0,
        }
    }

    /// Active child PID(s) so `reconcile::reap_orphans` leaves `embra-qnmd` to tokio's `Child`.
    pub(crate) fn pids(&self) -> Vec<u32> {
        self.service
            .iter()
            .filter_map(|svc| svc.child.id())
            .collect()
    }

    pub(crate) fn is_running(&self) -> bool {
        self.service.is_some()
    }

    #[cfg(test)]
    pub(crate) fn rollbacks(&self) -> u64 {
        self.rollbacks
    }

    /// Graceful stop (`SIGTERM`, then `STOP_GRACE` before `SIGKILL`) in place.
    pub(crate) async fn stop(&mut self) {
        if let Some(svc) = self.service.as_mut() {
            info!("qnm: stopping embra-qnmd");
            crate::supervisor::stop_one(
                &mut svc.child,
                tls::QNM_SERVICE,
                crate::supervisor::STOP_GRACE,
            )
            .await;
        }
        self.service = None;
        self.last_somatic_fingerprint = None;
    }

    /// One 5-second reconciliation pass: process supervision, Casimir invariant check + rollback,
    /// and `STRATUM_SOMATIC` telemetry push.
    pub(crate) async fn tick(&mut self, services: &[SomaticService]) {
        if !self.enabled {
            if self.service.is_some() {
                self.stop().await;
            }
            return;
        }

        self.check_child();
        crate::native_model::trim_log(&self.paths.log);

        if self.service.is_none()
            && self.unready_exits < UNREADY_EXITS_MAX
            && let Err(reason) = self.start()
        {
            warn!("qnm: {reason}");
        }

        if self.service.is_none() {
            return;
        }

        let Some(health) = poll_health(self.paths.port, &self.paths.ca).await else {
            return;
        };

        if let Some(svc) = self.service.as_mut()
            && !svc.answered_once
        {
            svc.answered_once = true;
            info!(
                ready = health.ready,
                generation = health.active_model_generation,
                psi_residual = health.psi_residual,
                "qnm: embra-qnmd answers on its loopback port"
            );
        }

        // Casimir conservation check (`QNM-BRIDGE-SPEC.md` §5): roll `active` back to `previous`
        // (or pure `H_0` baseline) and restart `embra-qnmd` if `psi_residual > 1e-7`.
        if health.ready
            && (!health.psi_residual.is_finite()
                || health.psi_residual > PSI_RESIDUAL_ROLLBACK_MAX)
        {
            warn!(
                psi_residual = health.psi_residual,
                limit = PSI_RESIDUAL_ROLLBACK_MAX,
                generation = health.active_model_generation,
                "qnm: Casimir drift exceeded threshold; rolling active checkpoint back and restarting embra-qnmd"
            );
            self.stop().await;
            match rollback_active_checkpoint(&self.paths.state_dir) {
                Ok(outcome) => {
                    self.rollbacks += 1;
                    warn!(?outcome, rollbacks = self.rollbacks, "qnm: checkpoint rollback complete");
                }
                Err(e) => {
                    warn!("qnm: checkpoint rollback encountered I/O error ({e})");
                }
            }
            let _ = self.start();
            return;
        }

        if !health.ready {
            return;
        }

        let gpus = self.gpu_sampler.sample(Instant::now());
        let leases = net_lease::read_all(&self.paths.net_dir);
        let fingerprint = somatic_fingerprint(services, &gpus, &leases);
        let changed = self.last_somatic_fingerprint.as_ref() != Some(&fingerprint);
        self.ticks_since_push = self.ticks_since_push.saturating_add(1);

        if !changed && self.ticks_since_push < SOMATIC_HEARTBEAT_TICKS {
            return;
        }

        let req = build_somatic_deltas(services, &gpus, &leases, now_ms());
        if push_somatic_deltas(self.paths.port, &self.paths.ca, &self.paths.tokens_dir, req).await {
            self.last_somatic_fingerprint = Some(fingerprint);
            self.ticks_since_push = 0;
        }
    }

    fn check_child(&mut self) {
        let Some(svc) = &mut self.service else {
            return;
        };
        match svc.child.try_wait() {
            Ok(Some(status)) => {
                warn!("qnm: embra-qnmd exited ({status:?})");
                self.unready_exits = if svc.answered_once {
                    0
                } else {
                    self.unready_exits + 1
                };
                self.service = None;
                self.last_somatic_fingerprint = None;
            }
            Ok(None) => {}
            Err(e) => warn!("qnm: could not inspect embra-qnmd child ({e})"),
        }
    }

    fn start(&mut self) -> Result<(), String> {
        if !self.paths.program.exists() {
            if !self.missing_logged {
                info!(
                    "qnm: {} is not present in this rootfs; skipping start",
                    self.paths.program.display()
                );
                self.missing_logged = true;
            }
            return Ok(());
        }
        self.missing_logged = false;
        ensure_state_dir(&self.paths.state_dir)
            .map_err(|e| format!("could not prepare {}: {e}", self.paths.state_dir.display()))?;

        let log = crate::supervisor::service_log(&self.paths.log)
            .and_then(|_| crate::supervisor::log_again().append(true).open(&self.paths.log));
        let (out, err) = match log.and_then(|f| Ok((f.try_clone()?, f))) {
            Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
            Err(_) => (Stdio::null(), Stdio::null()),
        };

        let mut cmd = qnm_program(&self.paths.program);
        cmd.args(qnm_args(&self.paths))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .kill_on_drop(true);

        match cmd.spawn() {
            Ok(child) => {
                info!(
                    pid = ?child.id(),
                    program = %self.paths.program.display(),
                    "qnm: started embra-qnmd"
                );
                self.service = Some(Running {
                    child,
                    answered_once: false,
                });
                Ok(())
            }
            Err(e) => {
                self.unready_exits += 1;
                Err(format!(
                    "failed to spawn {}: {e}",
                    self.paths.program.display()
                ))
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn ensure_state_dir(dir: &Path) -> std::io::Result<()> {
    for target in [dir.to_path_buf(), dir.join("checkpoints")] {
        reject_symlink_if_present(&target)?;
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        if !std::fs::symlink_metadata(&target)?.is_dir() {
            return Err(std::io::Error::other(format!(
                "{} is not a directory",
                target.display()
            )));
        }
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn reject_symlink_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::other(format!(
            "refusing symlink at {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    reject_symlink_if_present(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent dir"))?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("checkpoint");
    let tmp = parent.join(format!(".{file_name}.embrad.tmp"));
    reject_symlink_if_present(&tmp)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Ok(dir_f) = File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}

fn verified_previous_blob(prev_cbor: &Path, prev_sha: &Path) -> Option<(Vec<u8>, String)> {
    reject_symlink_if_present(prev_cbor).ok()?;
    reject_symlink_if_present(prev_sha).ok()?;
    let expected = std::fs::read_to_string(prev_sha)
        .ok()?
        .trim()
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = std::fs::read(prev_cbor).ok()?;
    let actual = hex::encode(Sha256::digest(&bytes));
    (actual == expected).then_some((bytes, expected))
}

/// Rolls `/embra/state/qnm/checkpoints/active.{cbor,sha256}` back to `previous.{cbor,sha256}` if
/// `previous` passes SHA-256 integrity (consuming `previous` so a repeated breach falls back to
/// `H_0`), or deletes `active` so `embra-qnmd` boots on the pure `H_0` baseline.
pub(crate) fn rollback_active_checkpoint(state_dir: &Path) -> std::io::Result<RollbackOutcome> {
    let checkpoints = state_dir.join("checkpoints");
    if !checkpoints.exists() {
        return Ok(RollbackOutcome::ResetToBaseline);
    }
    if !std::fs::symlink_metadata(&checkpoints)?.is_dir() {
        return Err(std::io::Error::other(
            "checkpoints path is not a regular directory",
        ));
    }

    let active_cbor = checkpoints.join("active.cbor");
    let active_sha = checkpoints.join("active.sha256");
    let prev_cbor = checkpoints.join("previous.cbor");
    let prev_sha = checkpoints.join("previous.sha256");

    for p in [&active_cbor, &active_sha, &prev_cbor, &prev_sha] {
        reject_symlink_if_present(p)?;
    }

    if let Some((bytes, sha_hex)) = verified_previous_blob(&prev_cbor, &prev_sha) {
        write_atomic_0600(&active_cbor, &bytes)?;
        write_atomic_0600(&active_sha, format!("{sha_hex}\n").as_bytes())?;
        let _ = std::fs::remove_file(&prev_cbor);
        let _ = std::fs::remove_file(&prev_sha);
        if let Ok(dir_f) = File::open(&checkpoints) {
            let _ = dir_f.sync_all();
        }
        return Ok(RollbackOutcome::RolledBackToPrevious);
    }

    for p in [&active_cbor, &active_sha, &prev_cbor, &prev_sha] {
        let _ = std::fs::remove_file(p);
    }
    if let Ok(dir_f) = File::open(&checkpoints) {
        let _ = dir_f.sync_all();
    }
    Ok(RollbackOutcome::ResetToBaseline)
}

async fn poll_health(port: u16, ca: &Path) -> Option<HealthResponse> {
    let config = tls::Authority::from_file(ca)
        .and_then(|authority| tls::client_config(&authority, None, tls::ALPN_H2))
        .ok()?;
    let ask = async {
        let channel = tls::channel(
            config,
            SocketAddr::from(([127, 0, 0, 1], port)),
            tls::QNM_SERVICE,
            Some(PROBE_TIMEOUT),
        );
        let mut client = QnmServiceClient::new(channel).max_decoding_message_size(64 * 1024);
        Some(
            client
                .get_health_and_invariants(HealthRequest {})
                .await
                .ok()?
                .into_inner(),
        )
    };
    tokio::time::timeout(PROBE_TIMEOUT, ask).await.ok().flatten()
}

async fn push_somatic_deltas(
    port: u16,
    ca: &Path,
    tokens_dir: &Path,
    req: PushWorldDeltasRequest,
) -> bool {
    let token_path = tls::token_path(tokens_dir, tls::QNM_SERVICE);
    let Some(token) = tls::read_token(&token_path) else {
        return false;
    };
    let Ok(config) = tls::Authority::from_file(ca)
        .and_then(|authority| tls::client_config(&authority, None, tls::ALPN_H2))
    else {
        return false;
    };
    let send = async {
        let channel = tls::channel(
            config,
            SocketAddr::from(([127, 0, 0, 1], port)),
            tls::QNM_SERVICE,
            Some(PROBE_TIMEOUT),
        );
        let mut client = QnmServiceClient::new(channel).max_decoding_message_size(64 * 1024);
        client
            .push_world_deltas(tls::with_token(req, &token))
            .await
            .is_ok()
    };
    tokio::time::timeout(PROBE_TIMEOUT, send)
        .await
        .unwrap_or(false)
}

fn somatic_fingerprint(
    services: &[SomaticService],
    gpus: &[gpu_meter::Reading],
    leases: &[net_lease::Lease],
) -> String {
    let mut out = String::new();
    for s in services {
        out.push_str(&format!("svc:{}:{}:{};", s.name, s.running, s.restarts));
    }
    for g in gpus {
        // Bucket GPU busy % by 10% increments so minor idle jitter does not churn every 5s tick.
        let busy_bucket = g.busy_pct.map_or(-1i32, |b| (b / 10.0).round() as i32);
        let vram_bucket = match (g.vram_used_bytes, g.vram_total_bytes) {
            (Some(u), Some(t)) if t > 0 => ((u as f64 / t as f64) * 10.0).round() as i32,
            _ => -1,
        };
        out.push_str(&format!(
            "gpu:{}:{}:{}:{};",
            g.id, g.asleep, busy_bucket, vram_bucket
        ));
    }
    for l in leases {
        out.push_str(&format!(
            "net:{}:{}/{}:{};",
            l.interface, l.ip, l.prefix, l.source
        ));
    }
    out
}

pub(crate) fn build_somatic_deltas(
    services: &[SomaticService],
    gpus: &[gpu_meter::Reading],
    leases: &[net_lease::Lease],
    ts_ms: u64,
) -> PushWorldDeltasRequest {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();

    nodes.push(NodeDelta {
        node_id: "service:embrad".to_string(),
        stratum: Stratum::Somatic as i32,
        node_kind: "ServiceUnit".to_string(),
        removed: false,
        feature_vec: vec![1.0, 0.0],
        attrs: HashMap::from([
            ("name".to_string(), "embrad".to_string()),
            ("running".to_string(), "true".to_string()),
        ]),
        timestamp_ms: ts_ms,
    });

    for svc in services {
        let node_id = format!("service:{}", svc.name);
        nodes.push(NodeDelta {
            node_id: node_id.clone(),
            stratum: Stratum::Somatic as i32,
            node_kind: "ServiceUnit".to_string(),
            removed: false,
            feature_vec: vec![
                if svc.running { 1.0 } else { 0.0 },
                (svc.restarts as f32 / 10.0).clamp(0.0, 1.0),
            ],
            attrs: HashMap::from([
                ("name".to_string(), svc.name.clone()),
                ("running".to_string(), svc.running.to_string()),
                ("restarts".to_string(), svc.restarts.to_string()),
            ]),
            timestamp_ms: ts_ms,
        });
        if svc.name != "embrad" {
            edges.push(EdgeDelta {
                src_id: node_id,
                dst_id: "service:embrad".to_string(),
                relation: "supervised_by".to_string(),
                removed: false,
                weight: 1.0,
                timestamp_ms: ts_ms,
            });
        }
    }

    for (slot, mount, target_svc) in [
        ("storage:state", "/embra/state", "service:embra-qnmd"),
        ("storage:data", "/embra/data", "service:wardsondb"),
    ] {
        nodes.push(NodeDelta {
            node_id: slot.to_string(),
            stratum: Stratum::Somatic as i32,
            node_kind: "StorageSlot".to_string(),
            removed: false,
            feature_vec: vec![1.0],
            attrs: HashMap::from([("mount".to_string(), mount.to_string())]),
            timestamp_ms: ts_ms,
        });
        edges.push(EdgeDelta {
            src_id: slot.to_string(),
            dst_id: target_svc.to_string(),
            relation: "backs_db".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        });
    }

    for g in gpus {
        let gpu_id = format!("gpu:{}", g.id);
        let busy_norm = g
            .busy_pct
            .map_or(0.0, |b| (b as f32 / 100.0).clamp(0.0, 1.0));
        let vram_norm = match (g.vram_used_bytes, g.vram_total_bytes) {
            (Some(u), Some(t)) if t > 0 => (u as f32 / t as f32).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let mut attrs = HashMap::from([
            ("driver".to_string(), g.driver.clone()),
            ("asleep".to_string(), g.asleep.to_string()),
        ]);
        if let Some(name) = &g.name {
            attrs.insert("name".to_string(), name.clone());
        }
        if let Some(b) = g.busy_pct {
            attrs.insert("busy_pct".to_string(), format!("{b:.1}"));
        }
        nodes.push(NodeDelta {
            node_id: gpu_id.clone(),
            stratum: Stratum::Somatic as i32,
            node_kind: "ComputeDevice".to_string(),
            removed: false,
            feature_vec: vec![busy_norm, vram_norm, if g.asleep { 0.0 } else { 1.0 }],
            attrs,
            timestamp_ms: ts_ms,
        });
        if busy_norm >= 0.85 || vram_norm >= 0.90 {
            edges.push(EdgeDelta {
                src_id: gpu_id,
                dst_id: "service:embra-brain".to_string(),
                relation: "throttles".to_string(),
                removed: false,
                weight: busy_norm.max(vram_norm),
                timestamp_ms: ts_ms,
            });
        }
    }

    for lease in leases {
        let net_id = format!("net:{}", lease.interface);
        nodes.push(NodeDelta {
            node_id: net_id.clone(),
            stratum: Stratum::Somatic as i32,
            node_kind: "NetInterface".to_string(),
            removed: false,
            feature_vec: vec![1.0],
            attrs: HashMap::from([
                ("interface".to_string(), lease.interface.clone()),
                ("ip".to_string(), lease.ip.clone()),
                ("prefix".to_string(), lease.prefix.clone()),
                ("source".to_string(), lease.source.to_string()),
            ]),
            timestamp_ms: ts_ms,
        });
        edges.push(EdgeDelta {
            src_id: "service:embra-brain".to_string(),
            dst_id: net_id,
            relation: "routed_via".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        });
    }

    PushWorldDeltasRequest {
        emitter_service: "embrad".to_string(),
        nodes,
        edges,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_common::proto::qnm::v1::qnm_service_server::{QnmService, QnmServiceServer};
    use embra_common::proto::qnm::v1::{
        CognitiveFrameRequest, CognitiveFrameResponse, ConsolidationRequest, ConsolidationResponse,
        EpochStateSummary, OutcomeRecord, PreFlightRequest, PreFlightResponse, RecordAck,
    };
    use embra_common::tls::test_support::{TestCa, Usage};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tonic::{Request, Response, Status};

    #[test]
    fn qnm_flags_all_known_to_embra_qnmd_config() {
        let service = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-qnmd/src/config.rs"),
        )
        .expect("embra-qnmd/src/config.rs");
        let args = qnm_args(&Paths::os());
        let flags: Vec<&String> = args.iter().filter(|w| w.starts_with("--")).collect();
        assert_eq!(flags.len(), 6, "{flags:?}");
        for flag in flags {
            assert!(
                service.contains(&format!("\"{flag}\"")),
                "embra-qnmd knows no {flag}"
            );
        }
    }

    #[test]
    fn rollback_restores_verified_previous_once_then_resets_to_baseline() {
        let dir = std::env::temp_dir().join(format!("embrad-qnm-rb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ckpt = dir.join("checkpoints");
        std::fs::create_dir_all(&ckpt).unwrap();

        let prev_bytes = b"verified-previous-generation-1";
        let prev_hex = hex::encode(Sha256::digest(prev_bytes));
        std::fs::write(ckpt.join("previous.cbor"), prev_bytes).unwrap();
        std::fs::write(ckpt.join("previous.sha256"), format!("{prev_hex}\n")).unwrap();
        std::fs::write(ckpt.join("active.cbor"), b"drifted-generation-2").unwrap();
        std::fs::write(
            ckpt.join("active.sha256"),
            format!("{}\n", hex::encode(Sha256::digest(b"drifted-generation-2"))),
        )
        .unwrap();

        assert_eq!(
            rollback_active_checkpoint(&dir).unwrap(),
            RollbackOutcome::RolledBackToPrevious
        );
        assert_eq!(std::fs::read(ckpt.join("active.cbor")).unwrap(), prev_bytes);
        assert!(!ckpt.join("previous.cbor").exists(), "previous consumed");

        // Second breach with no remaining `previous` resets cleanly to `H_0` baseline
        assert_eq!(
            rollback_active_checkpoint(&dir).unwrap(),
            RollbackOutcome::ResetToBaseline
        );
        assert!(!ckpt.join("active.cbor").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_state_dir_initializes_0700_qnm_and_checkpoints_and_refuses_symlinks() {
        let root = std::env::temp_dir().join(format!("embrad-qnm-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let qnm_dir = root.join("qnm");
        ensure_state_dir(&qnm_dir).unwrap();
        let qnm_mode = std::fs::symlink_metadata(&qnm_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let ckpt_mode = std::fs::symlink_metadata(qnm_dir.join("checkpoints"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(qnm_mode, 0o700);
        assert_eq!(ckpt_mode, 0o700);
        assert!(!root.join("soul.sha256").exists());

        // Symlinked `checkpoints` directory is refused
        std::fs::remove_dir_all(qnm_dir.join("checkpoints")).unwrap();
        let decoy = root.join("decoy");
        std::fs::create_dir_all(&decoy).unwrap();
        std::os::unix::fs::symlink(&decoy, qnm_dir.join("checkpoints")).unwrap();
        assert!(ensure_state_dir(&qnm_dir).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[derive(Clone)]
    struct MockQnm {
        psi_bits: Arc<AtomicU64>,
        expected_token: String,
        pushed: Arc<Mutex<Vec<PushWorldDeltasRequest>>>,
    }

    #[tonic::async_trait]
    impl QnmService for MockQnm {
        async fn push_world_deltas(
            &self,
            request: Request<PushWorldDeltasRequest>,
        ) -> Result<Response<EpochStateSummary>, Status> {
            let shown = tls::token_of(&request).unwrap_or("");
            if !tls::same_token(&self.expected_token, shown) {
                return Err(Status::permission_denied("missing or invalid qnmd boot token"));
            }
            self.pushed.lock().unwrap().push(request.into_inner());
            Ok(Response::new(EpochStateSummary {
                epoch_id: 1,
                psi_residual: f64::from_bits(self.psi_bits.load(Ordering::SeqCst)),
                latest_surprise: 0.01,
                suggest_epoch_close: false,
            }))
        }

        async fn evaluate_pre_flight(
            &self,
            _: Request<PreFlightRequest>,
        ) -> Result<Response<PreFlightResponse>, Status> {
            Err(Status::unimplemented("unused in embrad test"))
        }

        async fn query_cognitive_frame(
            &self,
            _: Request<CognitiveFrameRequest>,
        ) -> Result<Response<CognitiveFrameResponse>, Status> {
            Err(Status::unimplemented("unused in embrad test"))
        }

        async fn record_outcome(
            &self,
            _: Request<OutcomeRecord>,
        ) -> Result<Response<RecordAck>, Status> {
            Err(Status::unimplemented("unused in embrad test"))
        }

        async fn get_health_and_invariants(
            &self,
            _: Request<HealthRequest>,
        ) -> Result<Response<HealthResponse>, Status> {
            let residual = f64::from_bits(self.psi_bits.load(Ordering::SeqCst));
            Ok(Response::new(HealthResponse {
                ready: true,
                degraded_baseline_only: false,
                active_model_generation: 2,
                psi_initial: 1.0,
                psi_current: 1.0 + residual,
                psi_residual: residual,
                active_graph_nodes: 12,
                replay_ring_entries: 4,
                epoch_id: 3,
                model_admitted: true,
                authored_inertia: true,
            }))
        }

        async fn trigger_consolidation(
            &self,
            _: Request<ConsolidationRequest>,
        ) -> Result<Response<ConsolidationResponse>, Status> {
            Err(Status::unimplemented("unused in embrad test"))
        }

        async fn health_check(
            &self,
            _: Request<embra_common::HealthCheckRequest>,
        ) -> Result<Response<embra_common::HealthCheckResponse>, Status> {
            Err(Status::unimplemented("unused in embrad test"))
        }
    }

    #[tokio::test]
    async fn keeper_polls_invariants_pushes_somatic_deltas_and_rolls_back_on_casimir_drift() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-qnm-keeper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tokens")).unwrap();
        std::fs::create_dir_all(dir.join("state/checkpoints")).unwrap();
        std::fs::create_dir_all(dir.join("net")).unwrap();

        let ca = TestCa::new();
        let ca_path = dir.join("tokens/ca.crt");
        std::fs::write(&ca_path, &ca.pem).unwrap();
        let token = "0123456789abcdef0123456789abcdef";
        std::fs::write(dir.join("tokens/embra-qnmd.token"), format!("{token}\n")).unwrap();

        // Stand-in executable for `embra-qnmd`
        let prog = dir.join("embra-qnmd");
        std::fs::write(&prog, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Seed `active` and verified `previous` checkpoints
        let prev_bytes = b"good-checkpoint-v1";
        let prev_hex = hex::encode(Sha256::digest(prev_bytes));
        std::fs::write(dir.join("state/checkpoints/previous.cbor"), prev_bytes).unwrap();
        std::fs::write(
            dir.join("state/checkpoints/previous.sha256"),
            format!("{prev_hex}\n"),
        )
        .unwrap();
        std::fs::write(dir.join("state/checkpoints/active.cbor"), b"bad-v2").unwrap();
        std::fs::write(
            dir.join("state/checkpoints/active.sha256"),
            format!("{}\n", hex::encode(Sha256::digest(b"bad-v2"))),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let incoming = tls::serving(
            listener,
            &ca.authority(),
            &ca.service(tls::QNM_SERVICE, Usage::Server),
            tls::Callers::OneOfOrNone(vec!["embra-brain".into(), "embra-swarmd".into()]),
        )
        .unwrap();

        let psi_bits = Arc::new(AtomicU64::new(1e-12f64.to_bits()));
        let pushed = Arc::new(Mutex::new(Vec::new()));
        let mock = MockQnm {
            psi_bits: psi_bits.clone(),
            expected_token: token.to_string(),
            pushed: pushed.clone(),
        };
        let server_task = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(QnmServiceServer::new(mock))
                .serve_with_incoming(incoming)
                .await;
        });

        let paths = Paths {
            program: prog,
            log: dir.join("embra-qnmd.log"),
            state_dir: dir.join("state"),
            tokens_dir: dir.join("tokens"),
            ca: ca_path,
            port,
            trust_addr: tls::TRUST_ADDRESS,
            wardsondb_url: tls::DATABASE_URL.to_string(),
            wardsondb_key_file: dir.join("wardsondb.key"),
            net_dir: dir.join("net"),
            sysfs_drm: dir.join("nonexistent-drm"),
            proc_root: dir.join("nonexistent-proc"),
        };
        let mut keeper = Keeper::with_paths(true, paths);
        let svcs = vec![SomaticService {
            name: "embra-brain".to_string(),
            running: true,
            restarts: 0,
        }];

        // Tick 1: spawns stand-in, polls GetHealthAndInvariants (1e-12 <= 1e-7), pushes Somatic deltas
        keeper.tick(&svcs).await;
        let first_pid = keeper.pids()[0];
        assert_eq!(keeper.rollbacks(), 0);
        {
            let batches = pushed.lock().unwrap();
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].emitter_service, "embrad");
            assert!(
                batches[0]
                    .nodes
                    .iter()
                    .any(|n| n.node_id == "service:embra-brain"
                        && n.stratum == Stratum::Somatic as i32)
            );
        }

        // Inject Casimir drift > 1e-7 and run Tick 2: rolls active back to previous & restarts child
        psi_bits.store(5e-6f64.to_bits(), Ordering::SeqCst);
        keeper.tick(&svcs).await;
        assert_eq!(keeper.rollbacks(), 1);
        assert_eq!(
            std::fs::read(dir.join("state/checkpoints/active.cbor")).unwrap(),
            prev_bytes
        );
        let second_pid = keeper.pids()[0];
        assert_ne!(first_pid, second_pid, "embra-qnmd restarted after rollback");

        keeper.stop().await;
        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
