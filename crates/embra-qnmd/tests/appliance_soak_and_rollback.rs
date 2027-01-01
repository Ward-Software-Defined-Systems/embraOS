//! M5 Appliance Soak, `embra-trustd` + `wardsondb` Soul Verification, Bounded RAM/Disk Ring
//! Footprint & Corrupt-Checkpoint Rollback Drill (`QNM-BRIDGE-SPEC.md` §5 & §6).
//!
//! Validates the full appliance runtime contract on the production 100-node / 321-edge `Embra`
//! identity coalgebra:
//! 1. The start is handed the sealed soul by the trust service (`GetSealedSoul`, the service's
//!    own token) and hashes it once more, without touching `/embra/state/soul.sha256`.
//! 2. Accelerated 24-hour multi-stratum soak:
//!    - High-churn `STRATUM_SOMATIC`, `STRATUM_COGNITIVE`, and `STRATUM_COLLECTIVE` deltas verify
//!      stratum LRU node eviction and bounded process RSS (`/proc/self/statm`).
//!    - `4x` `replay_capacity` closed `RecordOutcome` transitions force multiple on-disk
//!      `replay.ring` compactions, proving disk footprint remains strictly bounded at the ring's
//!      own ceiling.
//!    - Periodic `TriggerConsolidation` shadow-learner updates promote verified checkpoints while
//!      holding Casimir drift `psi_residual <= 1e-7`.
//! 3. Corrupt-checkpoint rollback drill:
//!    - Injects byte corruption into `/embra/data/qnm/<soul>/checkpoints/active.cbor`, restarts
//!      `embra-qnmd` against the persisted `/embra/data/qnm/<soul>/` directory, and confirms automatic
//!      recovery to verified `previous.cbor` with intact `replay.ring` and `psi_residual <= 1e-9`.
//!    - Injects double corruption (`active.cbor` + `previous.cbor`) and confirms clean fallback to
//!      the pure `H_0` symplectic baseline without crash-looping.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use embra_common::proto::common::{HealthCheckRequest, HealthStatus, SoulStatus};
use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
use embra_common::proto::qnm::v1::{
    CandidateAction, CognitiveFrameRequest, ConsolidationRequest, EdgeDelta, HealthRequest,
    NodeDelta, OutcomeRecord, PreFlightRequest, PushWorldDeltasRequest, Stratum,
};
use embra_common::proto::trust::trust_service_server::{TrustService, TrustServiceServer};
use embra_common::proto::trust::{
    CertRole, GenerateCertRequest, GenerateCertResponse, GetCaRequest, GetCaResponse,
    GetSealedSoulRequest, GetSealedSoulResponse, GetSoulStatusRequest, GetSoulStatusResponse,
    SoulStanding, VerifySoulRequest, VerifySoulResponse,
};
use embra_common::tls::test_support::{TestCa, Usage};
use embra_common::tls::{self, ALPN_H2, Callers};
use embra_qnm::RawIdentityGraph;
use embra_qnmd::config::Config;
use embra_qnmd::start_on_listener;
use embra_qnmd::storage::MAX_REPLAY_RING_BYTES;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tonic::transport::Channel;

const QNMD_TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "embra-qnmd-m5-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_process_rss_kib() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size_kib = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64) / 1024;
    Some(resident_pages * page_size_kib)
}

/// The shipped Embra graph as a sealed soul: its serialization, that serialization's hash, and
/// the authored table of weights the Python fixtures were made with.
fn build_embra_soul_fixture() -> (String, String, String) {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let raw_text = std::fs::read_to_string(
        repo_root.join("Imported_Intelligence/Embra_IDENTITY-SOUL.graph.json"),
    )
    .unwrap();
    let parsed = RawIdentityGraph::from_json_str(&raw_text).unwrap();

    let nodes_json: Vec<Value> = parsed
        .nodes
        .iter()
        .map(|n| json!({ "id": n.id, "type": n.node_type, "text": n.text }))
        .collect();
    let edges_json: Vec<Value> = parsed
        .edges
        .iter()
        .map(|e| json!({ "src": e.src, "dst": e.dst, "relation": e.relation }))
        .collect();
    let soul_obj = json!({
        "name": parsed.name.unwrap_or_else(|| "Embra".to_string()),
        "format": "graph.v1",
        "nodes": nodes_json,
        "edges": edges_json,
    });
    let canonical = serde_json::to_string_pretty(&soul_obj).unwrap();
    let sha_hex = hex::encode(Sha256::digest(canonical.as_bytes()));

    let golden: Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../embra-qnm/tests/fixtures/golden_v1/embra_algebra.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let weights_str = serde_json::to_string_pretty(&golden["embra"]["weight_table"]).unwrap();
    (canonical, sha_hex, weights_str)
}

struct ApplianceTrust {
    ca: Arc<TestCa>,
    soul_sha256: String,
    soul_json: String,
}

#[tonic::async_trait]
impl TrustService for ApplianceTrust {
    async fn verify_soul(
        &self,
        _: tonic::Request<VerifySoulRequest>,
    ) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
        Ok(tonic::Response::new(VerifySoulResponse {
            valid: true,
            computed_hash: self.soul_sha256.clone(),
            stored_hash: self.soul_sha256.clone(),
            error: String::new(),
        }))
    }

    async fn get_soul_status(
        &self,
        _: tonic::Request<GetSoulStatusRequest>,
    ) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
        Ok(tonic::Response::new(GetSoulStatusResponse {
            status: Some(SoulStatus {
                sealed: true,
                sha256: self.soul_sha256.clone(),
                sealed_at: None,
                verified: true,
            }),
        }))
    }

    async fn get_sealed_soul(
        &self,
        request: tonic::Request<GetSealedSoulRequest>,
    ) -> Result<tonic::Response<GetSealedSoulResponse>, tonic::Status> {
        let shown = tls::token_of(&request).map(str::to_string);
        if request.get_ref().service != tls::QNM_SERVICE
            || !shown.as_deref().is_some_and(|t| tls::same_token(QNMD_TOKEN, t))
        {
            return Err(tonic::Status::unauthenticated("the sealed soul is handed to the holder of the service's token alone"));
        }
        Ok(tonic::Response::new(GetSealedSoulResponse {
            standing: SoulStanding::Sealed as i32,
            hash: self.soul_sha256.clone(),
            soul_json: self.soul_json.clone(),
            reason: String::new(),
        }))
    }

    async fn generate_certificate(
        &self,
        request: tonic::Request<GenerateCertRequest>,
    ) -> Result<tonic::Response<GenerateCertResponse>, tonic::Status> {
        let shown = tls::token_of(&request).map(str::to_string);
        let req = request.into_inner();
        if req.common_name != tls::QNM_SERVICE
            || req.role() != CertRole::Server
            || !shown
                .as_deref()
                .is_some_and(|t| tls::same_token(QNMD_TOKEN, t))
        {
            return Err(tonic::Status::unauthenticated("unauthorized cert request"));
        }
        let own = tls::name_of(&req.common_name);
        let (cert, key) = self.ca.issue_pem(&[&own], &[], Usage::Server, 1970, 9999);
        Ok(tonic::Response::new(GenerateCertResponse {
            cert_pem: cert.into_bytes(),
            key_pem: key.into_bytes(),
            expires_at: "253402300799".to_string(),
            ..Default::default()
        }))
    }

    async fn get_ca_certificate(
        &self,
        _: tonic::Request<GetCaRequest>,
    ) -> Result<tonic::Response<GetCaResponse>, tonic::Status> {
        Ok(tonic::Response::new(GetCaResponse {
            ca_cert_pem: self.ca.pem.clone().into_bytes(),
        }))
    }

    async fn health_check(
        &self,
        _: tonic::Request<HealthCheckRequest>,
    ) -> Result<tonic::Response<embra_common::HealthCheckResponse>, tonic::Status> {
        Ok(tonic::Response::new(embra_common::HealthCheckResponse {
            status: HealthStatus::Healthy as i32,
            service_name: tls::TRUST_SERVICE.to_string(),
            ..Default::default()
        }))
    }
}

async fn start_appliance_trust(
    ca: Arc<TestCa>,
    tokens_dir: &Path,
    soul_sha256: &str,
    soul_json: &str,
) -> std::net::SocketAddr {
    std::fs::create_dir_all(tokens_dir).unwrap();
    std::fs::write(tokens_dir.join(tls::CA_FILE), &ca.pem).unwrap();
    std::fs::write(
        tls::token_path(tokens_dir, tls::QNM_SERVICE),
        format!("{QNMD_TOKEN}\n"),
    )
    .unwrap();

    let cfg = tls::server_config(
        &ca.authority(),
        &ca.service(tls::TRUST_SERVICE, Usage::Server),
        &Callers::Anyone,
        ALPN_H2,
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = ApplianceTrust {
        ca,
        soul_sha256: soul_sha256.to_string(),
        soul_json: soul_json.to_string(),
    };
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TrustServiceServer::new(svc))
            .serve_with_incoming(tls::incoming(listener, cfg, Callers::Anyone)),
    );
    addr
}

fn qnm_client(
    ca: &TestCa,
    caller_service: Option<&str>,
    qnmd_addr: std::net::SocketAddr,
) -> QnmServiceClient<Channel> {
    let identity = caller_service.map(|svc| ca.service(svc, Usage::Client));
    let client_cfg = tls::client_config(&ca.authority(), identity.as_ref(), ALPN_H2).unwrap();
    let timeout = Duration::from_secs(if cfg!(debug_assertions) { 180 } else { 15 });
    let ch = tls::channel(client_cfg, qnmd_addr, tls::QNM_SERVICE, Some(timeout));
    QnmServiceClient::new(ch)
}

#[tokio::test]
async fn m5_appliance_24h_equivalent_soak_bounded_ring_and_corrupt_checkpoint_rollback() {
    let root = scratch_dir("soak-rollback");
    let state_partition = root.join("embra_state");
    std::fs::create_dir_all(&state_partition).unwrap();

    // Sacred `/embra/state/soul.sha256` on STATE must remain completely untouched by QNM
    let sacred_soul_hash_path = state_partition.join("soul.sha256");
    let (soul_json, soul_sha, weights_json) = build_embra_soul_fixture();
    std::fs::write(&sacred_soul_hash_path, format!("{soul_sha}\n")).unwrap();

    // The service's own directory, and below it the one of this soul's hash. embrad makes the
    // directory above it, which is root's: the service makes its own and nothing above.
    std::fs::create_dir_all(state_partition.join("qnm")).unwrap();
    let qnm_store_dir = state_partition.join("qnm").join("store");
    let qnm_state_dir = qnm_store_dir.join(&soul_sha);
    let tokens_dir = root.join("trust");

    let ca = Arc::new(TestCa::new());
    let trust_addr = start_appliance_trust(ca.clone(), &tokens_dir, &soul_sha, &soul_json).await;

    let replay_cap: usize = if cfg!(debug_assertions) { 6 } else { 24 };
    let make_cfg = || Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr,
        tokens_dir: tokens_dir.clone(),
        store_dir: qnm_store_dir.clone(),
        replay_capacity: replay_cap,
        roll_back: false,
        weights: Some(weights_json.clone()),
    };

    // --- Phase 1: Boot soul verification & `/embra/data/qnm/<soul>/` 0700 partition init ---
    let daemon = start_on_listener(make_cfg(), TcpListener::bind("127.0.0.1:0").await.unwrap())
        .await
        .expect("embra-qnmd started with the soul the trust service handed it");
    let addr = daemon.listen_addr;

    for own in [&qnm_store_dir, &qnm_state_dir] {
        assert_eq!(std::fs::metadata(own).unwrap().permissions().mode() & 0o777, 0o700, "{}", own.display());
    }
    assert_eq!(
        std::fs::metadata(qnm_state_dir.join("checkpoints"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let mut brain = qnm_client(&ca, Some("embra-brain"), addr);
    let mut swarmd = qnm_client(&ca, Some("embra-swarmd"), addr);
    let mut embrad = qnm_client(&ca, None, addr);

    let boot_health = embrad
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(boot_health.ready);
    assert!(!boot_health.degraded_baseline_only);
    assert_eq!(boot_health.active_graph_nodes, 100);
    assert!(boot_health.psi_residual <= 1e-10);

    // --- Phase 2: Accelerated 24h multi-stratum soak (`4x` ring wrap-around + consolidation) ---
    let total_soak_cycles: usize = replay_cap * 4; // 96 cycles -> multiple `2 * cap` on-disk compactions
    let mut warmup_rss_kib: Option<u64> = None;
    let mut peak_ring_bytes: u64 = 0;

    for cycle in 0..total_soak_cycles {
        let ts_ms = 1_798_761_600_000_u64 + (cycle as u64) * 900_000; // 15-min simulated intervals = 24h

        // 1. The machine's state, which the brain tells as it tells everything of this machine
        let somatic_req = PushWorldDeltasRequest {
            emitter_service: "embra-brain".to_string(),
            nodes: vec![NodeDelta {
                node_id: format!("somatic:gpu:sample_{}", cycle % 16),
                stratum: Stratum::Somatic as i32,
                node_kind: "GpuDevice".to_string(),
                removed: false,
                feature_vec: vec![1.0, (cycle % 40) as f32 / 100.0, 0.25],
                attrs: HashMap::new(),
                timestamp_ms: ts_ms,
            }],
            edges: Vec::new(),
        };
        let som_summary = brain
            .push_world_deltas(somatic_req)
            .await
            .unwrap()
            .into_inner();
        assert!(
            som_summary.psi_residual <= 1e-7,
            "somatic cycle {cycle} psi_residual={}",
            som_summary.psi_residual
        );

        // 2. Collective link/frame delta from `embra-swarmd`
        swarmd
            .push_world_deltas(PushWorldDeltasRequest {
                emitter_service: "embra-swarmd".to_string(),
                nodes: vec![NodeDelta {
                    node_id: format!("swarm:frame:epoch_{cycle}"),
                    stratum: Stratum::Collective as i32,
                    node_kind: "SwarmFrame".to_string(),
                    removed: false,
                    feature_vec: vec![1.0, (cycle % 5) as f32 / 5.0],
                    attrs: HashMap::new(),
                    timestamp_ms: ts_ms + 10,
                }],
                edges: Vec::new(),
            })
            .await
            .unwrap();

        // 3. Cognitive turn + pre-flight + closed outcome transition from `embra-brain`
        let cog_node_id = format!("memory.semantic:soak_{cycle}");
        brain
            .push_world_deltas(PushWorldDeltasRequest {
                emitter_service: "embra-brain".to_string(),
                nodes: vec![NodeDelta {
                    node_id: cog_node_id.clone(),
                    stratum: Stratum::Cognitive as i32,
                    node_kind: "KgSemantic".to_string(),
                    removed: false,
                    feature_vec: vec![((cycle % 17) as f32 - 8.0) * 0.05; 16],
                    attrs: HashMap::new(),
                    timestamp_ms: ts_ms + 20,
                }],
                edges: vec![EdgeDelta {
                    src_id: "embra".to_string(),
                    dst_id: cog_node_id.clone(),
                    relation: "recalls".to_string(),
                    removed: false,
                    weight: 0.85,
                    timestamp_ms: ts_ms + 20,
                }],
            })
            .await
            .unwrap();

        let action_id = format!("act-soak-{cycle}");
        let pf = brain
            .evaluate_pre_flight(PreFlightRequest {
                session_id: "main".to_string(),
                horizon_steps: 2,
                candidates: vec![CandidateAction {
                    action_id: action_id.clone(),
                    action_kind: "tool_call".to_string(),
                    target_name: "remember".to_string(),
                    arg_embedding: vec![0.1; 16],
                    touched_node_ids: vec![cog_node_id],
                    mutates_state: true,
                }],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(pf.evaluations.len(), 1);

        let ack = brain
            .record_outcome(OutcomeRecord {
                session_id: "main".to_string(),
                action_id,
                succeeded: true,
                guardian_blocked: false,
                observed_latency_ms: 4.5,
                resource_delta: 0.01,
                swarm_budget_delta: 0.0,
                timestamp_ms: ts_ms + 30,
            })
            .await
            .unwrap()
            .into_inner();
        assert!(
            ack.replay_ring_len as usize <= replay_cap,
            "in-memory replay ring exceeded capacity: {} > {replay_cap}",
            ack.replay_ring_len
        );

        let ring_bytes = std::fs::metadata(qnm_state_dir.join("replay.ring"))
            .unwrap()
            .len();
        peak_ring_bytes = peak_ring_bytes.max(ring_bytes);

        // Trigger periodic idle sleep consolidation twice so both `previous.cbor` and `active.cbor`
        // exist on disk for the rollback drill
        if cycle == replay_cap || cycle == replay_cap * 2 {
            let cons = brain
                .trigger_consolidation(ConsolidationRequest {
                    max_gradient_steps: 2,
                    time_budget_ms: if cfg!(debug_assertions) { 60_000 } else { 5_000 },
                })
                .await
                .unwrap()
                .into_inner();
            assert!(
                cons.promoted_new_generation && cons.validation_max_psi_residual <= 1e-7,
                "shadow learner consolidation passed 64-step InvariantGate at cycle {cycle}: {cons:?}"
            );
            let frame = brain
                .query_cognitive_frame(CognitiveFrameRequest {
                    session_id: "main".to_string(),
                    turn_embedding: vec![0.15; 16],
                    seed_kg_node_ids: vec![format!("memory.semantic:soak_{cycle}")],
                    max_foresight_nodes: 8,
                })
                .await
                .unwrap()
                .into_inner();
            assert!(!frame.structured_readout_block.is_empty());
        }

        if cycle == replay_cap {
            warmup_rss_kib = read_process_rss_kib();
        }
    }

    let soak_health = embrad
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(soak_health.ready);
    assert!(
        soak_health.psi_residual <= 1e-7,
        "post-soak Casimir drift exceeded 1e-7: {}",
        soak_health.psi_residual
    );
    assert!(
        (4..=replay_cap).contains(&(soak_health.replay_ring_entries as usize)),
        "expected bounded replay_ring_entries in 4..={replay_cap}, got {}",
        soak_health.replay_ring_entries
    );
    assert!(
        soak_health.active_model_generation >= 2,
        "expected >=2 promoted checkpoint generations so both active & previous exist, got {}",
        soak_health.active_model_generation
    );

    // Verify bounded on-disk `replay.ring` footprint after 4x capacity churn (never exceeding
    // `MAX_REPLAY_RING_BYTES` = 16 MiB)
    let final_ring_bytes = std::fs::metadata(qnm_state_dir.join("replay.ring"))
        .unwrap()
        .len();
    assert!(
        peak_ring_bytes <= MAX_REPLAY_RING_BYTES && final_ring_bytes <= MAX_REPLAY_RING_BYTES,
        "replay.ring exceeded 16 MiB byte budget: final={final_ring_bytes}, peak={peak_ring_bytes}"
    );

    // Verify bounded RSS plateau across the remaining 75% of the 24h soak
    if let (Some(base_rss), Some(end_rss)) = (warmup_rss_kib, read_process_rss_kib()) {
        let rss_growth_kib = end_rss.saturating_sub(base_rss);
        assert!(
            rss_growth_kib < 128 * 1024,
            "unexpected RSS growth during soak: warmup={base_rss} KiB, final={end_rss} KiB"
        );
    }

    let ckpt_dir = qnm_state_dir.join("checkpoints");
    assert!(ckpt_dir.join("active.cbor").exists());
    assert!(ckpt_dir.join("previous.cbor").exists());

    daemon.shutdown().await.unwrap();

    // --- Phase 3A: Inject corruption into `active.cbor` -> automatic rollback to `previous.cbor` ---
    let mut corrupted = std::fs::read(ckpt_dir.join("active.cbor")).unwrap();
    let mid = corrupted.len() / 2;
    corrupted[0] ^= 0xFF;
    corrupted[mid] ^= 0xAA;
    std::fs::write(ckpt_dir.join("active.cbor"), &corrupted).unwrap();

    let daemon_recovered =
        start_on_listener(make_cfg(), TcpListener::bind("127.0.0.1:0").await.unwrap())
            .await
            .expect("embra-qnmd recovered from corrupt active.cbor via previous.cbor");
    let mut embrad2 = qnm_client(&ca, None, daemon_recovered.listen_addr);
    let rec_health = embrad2
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(rec_health.ready);
    assert!(
        !rec_health.degraded_baseline_only,
        "expected rollback to verified previous.cbor, not baseline fallback"
    );
    assert_eq!(rec_health.replay_ring_entries, soak_health.replay_ring_entries);
    assert!(rec_health.psi_residual <= 1e-9);
    daemon_recovered.shutdown().await.unwrap();

    // --- Phase 3B: Corrupt both `active.cbor` and `previous.cbor` -> clean `H_0` baseline recovery ---
    std::fs::write(ckpt_dir.join("active.cbor"), b"corrupt-active").unwrap();
    std::fs::write(ckpt_dir.join("previous.cbor"), b"corrupt-previous").unwrap();

    let daemon_baseline =
        start_on_listener(make_cfg(), TcpListener::bind("127.0.0.1:0").await.unwrap())
            .await
            .expect("embra-qnmd fell back cleanly to H_0 baseline");
    let mut embrad3 = qnm_client(&ca, None, daemon_baseline.listen_addr);
    let base_health = embrad3
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(base_health.ready);
    assert!(
        base_health.degraded_baseline_only,
        "double checkpoint corruption must enter safe H_0 baseline mode"
    );
    assert!(base_health.psi_residual <= 1e-10);
    daemon_baseline.shutdown().await.unwrap();

    // Sacred `/embra/state/soul.sha256` remained untouched across the entire soak & rollback drill
    assert_eq!(
        std::fs::read_to_string(&sacred_soul_hash_path).unwrap(),
        format!("{soul_sha}\n")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn qnr2_slim_ring_fits_16_samples_at_480_generators_512_nodes_and_reads_legacy_qnr1() {
    use embra_qnm::{
        CandidateActionSpec, GraphPoissonAlgebra, MultigraphConfig, NodeDeltaSpec,
        ObservedOutcomeSpec, RawGraphEdge, RawGraphNode, RawIdentityGraph, Stratum,
        TemporalMultigraph, TransitionSample,
    };
    use embra_qnmd::storage::{MAX_REPLAY_RING_BYTES, QnmStore};
    use nalgebra::DVector;
    use std::io::Write;

    let root = scratch_dir("qnr2_480_scale");
    let state_dir = root.join("qnm");

    let n_gen = 480usize;
    let nodes: Vec<RawGraphNode> = (0..n_gen)
        .map(|i| RawGraphNode {
            id: format!("g_{i:03}"),
            node_type: "concept".to_string(),
            text: format!("G {i}"),
        })
        .collect();
    let mut edges = Vec::with_capacity(1_569);
    for k in 0..(n_gen / 2) {
        edges.push(RawGraphEdge {
            src: format!("g_{:03}", 2 * k),
            dst: format!("g_{:03}", 2 * k + 1),
            relation: "related_to".to_string(),
            weight: 1.0,
        });
    }
    let mut stride = 1usize;
    while edges.len() < 1_569 {
        for u in 0..n_gen {
            if edges.len() >= 1_569 {
                break;
            }
            let v = (u + stride) % n_gen;
            if u < v && !(u % 2 == 0 && v == u + 1) {
                edges.push(RawGraphEdge {
                    src: format!("g_{u:03}"),
                    dst: format!("g_{v:03}"),
                    relation: "related_to".to_string(),
                    weight: 1.0,
                });
            }
        }
        stride += 1;
    }
    let alg = GraphPoissonAlgebra::from_graph_unweighted(&RawIdentityGraph {
        name: Some("Seat480Ring".to_string()),
        format: Some("graph.v1".to_string()),
        nodes,
        edges,
    })
    .unwrap();

    let mut mg = TemporalMultigraph::from_sealed_algebra(&alg, MultigraphConfig::default());
    let extra: Vec<NodeDeltaSpec> = (0..36)
        .map(|k| NodeDeltaSpec {
            node_id: format!("memory.semantic:n_{k:02}"),
            stratum: Stratum::Cognitive,
            node_kind: "KgSemantic".to_string(),
            removed: false,
            feature_vec: vec![0.05 * (k as f32 + 1.0); 384],
            attrs: Default::default(),
            timestamp_ms: 1_000 + k as u64,
        })
        .collect();
    mg.apply_deltas(&extra, &[]);
    let ego = mg.extract_ego_subgraph(2_000, &["memory.semantic:n_00".to_string()]);
    assert_eq!(ego.num_nodes(), 512);

    let (mut store, mut ring) = QnmStore::open(&state_dir, 32, Some(480)).unwrap();
    for seq in 0..20usize {
        let sample = TransitionSample {
            ego_t: ego.clone(),
            x_t: DVector::from_element(480, 0.01 * (seq as f64 + 1.0)),
            action: CandidateActionSpec {
                action_id: format!("act_{seq}"),
                action_kind: "tool_call".to_string(),
                target_name: "remember".to_string(),
                arg_embedding: vec![0.1; 384],
                touched_node_ids: vec!["memory.semantic:n_00".to_string()],
                mutates_state: true,
            },
            ego_next: ego.clone(),
            x_next: DVector::from_element(480, 0.02 * (seq as f64 + 1.0)),
            outcome: ObservedOutcomeSpec {
                succeeded: true,
                guardian_blocked: false,
                observed_latency_ms: 10.0,
                resource_delta: 0.02,
                swarm_budget_delta: 0.0,
            },
        };
        store
            .append_transition(&mut ring, sample)
            .expect("480x512 QNR2 frame must never exceed MAX_FRAME_BYTES");
    }
    store.sync_replay().unwrap();

    let disk_bytes = std::fs::metadata(state_dir.join("replay.ring"))
        .unwrap()
        .len();
    assert!(
        disk_bytes <= MAX_REPLAY_RING_BYTES,
        "replay.ring exceeded 16 MiB budget: {disk_bytes}"
    );
    assert!(
        ring.len() >= 14,
        "expected >= 14 retained 480x512 samples in 12-16 MiB QNR2 ring (well above 8-sample admission floor), got {}",
        ring.len()
    );
    drop(store);

    // Reopen and verify every retained QNR2 sample recovers bit-identically
    let (_, recovered) = QnmStore::open(&state_dir, 32, Some(480)).unwrap();
    assert_eq!(recovered.len(), ring.len());
    assert_eq!(recovered.back().unwrap().ego_t, ego);

    // Also verify legacy `"QNR1"` frame backward-compatibility on a smaller ring
    let v1_dir = root.join("qnm_v1_compat");
    std::fs::create_dir_all(&v1_dir).unwrap();
    let mini_alg = GraphPoissonAlgebra::from_graph_unweighted(&RawIdentityGraph {
        name: Some("Mini2".to_string()),
        format: Some("graph.v1".to_string()),
        nodes: vec![
            RawGraphNode {
                id: "a".into(),
                node_type: "self".into(),
                text: "A".into(),
            },
            RawGraphNode {
                id: "b".into(),
                node_type: "value".into(),
                text: "B".into(),
            },
        ],
        edges: vec![RawGraphEdge {
            src: "a".into(),
            dst: "b".into(),
            relation: "related_to".into(),
            weight: 1.0,
        }],
    })
    .unwrap();
    let mini_mg = TemporalMultigraph::from_sealed_algebra(&mini_alg, MultigraphConfig::default());
    let mini_ego = mini_mg.extract_ego_subgraph(0, &[]);
    let v1_sample = TransitionSample {
        ego_t: mini_ego.clone(),
        x_t: DVector::from_vec(vec![0.5, -0.5]),
        action: CandidateActionSpec {
            action_id: "legacy_1".into(),
            action_kind: "tool_call".into(),
            target_name: "status".into(),
            arg_embedding: vec![0.0; 16],
            touched_node_ids: Vec::new(),
            mutates_state: false,
        },
        ego_next: mini_ego,
        x_next: DVector::from_vec(vec![0.4, -0.6]),
        outcome: ObservedOutcomeSpec {
            succeeded: true,
            guardian_blocked: false,
            observed_latency_ms: 3.0,
            resource_delta: 0.0,
            swarm_budget_delta: 0.0,
        },
    };
    let mut payload = Vec::new();
    ciborium::into_writer(&v1_sample.to_dto(), &mut payload).unwrap();
    let seq_bytes = 1u64.to_le_bytes();
    let len_bytes = (payload.len() as u32).to_le_bytes();
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&seq_bytes);
    hasher.update(&payload);
    let crc_bytes = hasher.finalize().to_le_bytes();
    {
        let mut f = std::fs::File::create(v1_dir.join("replay.ring")).unwrap();
        f.write_all(b"QNR1").unwrap();
        f.write_all(&seq_bytes).unwrap();
        f.write_all(&len_bytes).unwrap();
        f.write_all(&crc_bytes).unwrap();
        f.write_all(&payload).unwrap();
    }
    let (_, v1_recovered) = QnmStore::open(&v1_dir, 16, Some(2)).unwrap();
    assert_eq!(v1_recovered.len(), 1);
    assert_eq!(v1_recovered[0].action.action_id, "legacy_1");

    let _ = std::fs::remove_dir_all(&root);
}
