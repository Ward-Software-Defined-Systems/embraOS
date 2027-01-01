//! M3 Integration, Security, Persistence & Concurrent Load Decoupling Suite for `embra-qnmd`.
//!
//! Verifies:
//! 1. Loopback TLS 1.3 certificate minting (`CN=embra-qnmd.localhost`), `embra-trustd` +
//!    `wardsondb` startup soul verification (including TOCTOU hash mismatch refusal), and
//!    client-certificate caller authorization (`embra-brain`, `embra-swarmd`, nameless `embrad`,
//!    boot-token somatic push, and rogue caller rejection).
//! 2. `/embra/state/qnm/` `0700` directory isolation, `replay.ring` truncated-tail CRC32 recovery,
//!    and automatic `active -> previous -> H_0 baseline` corrupt-checkpoint rollback.
//! 3. Multi-client TLS 1.3 gRPC load test on the 100-node / 321-edge `Embra` soul confirming
//!    `libc::SCHED_IDLE` learner scheduling and hot-path `ArcSwap` p99 latency decoupling during
//!    concurrent shadow-learner gradient + 64-step `InvariantGate` consolidation steps.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use burn_ndarray::{NdArray, NdArrayDevice};
use embra_common::proto::common::{HealthCheckRequest, HealthStatus, SoulStatus};
use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
use embra_common::proto::qnm::v1::{
    CandidateAction, CognitiveFrameRequest, ConsolidationRequest, EdgeDelta, HealthRequest,
    NodeDelta, OutcomeRecord, PreFlightRequest, PushWorldDeltasRequest, Stratum,
};
use embra_common::proto::trust::trust_service_server::{TrustService, TrustServiceServer};
use embra_common::proto::trust::{
    CertRole, GenerateCertRequest, GenerateCertResponse, GetCaRequest, GetCaResponse,
    GetSoulStatusRequest, GetSoulStatusResponse, VerifySoulRequest, VerifySoulResponse,
};
use embra_common::tls::test_support::{StandInDatabase, StandInTrust, TestCa, Usage};
use embra_common::tls::{self, ALPN_H2, Callers};
use embra_qnm::{
    CouplingConfig, DEFAULT_EMA_TAU, EmaTargetEncoder, QnmWorldModel, RawIdentityGraph,
};
use embra_qnmd::config::Config;
use embra_qnmd::start_on_listener;
use embra_qnmd::storage::QnmStore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tonic::Code;
use tonic::transport::Channel;

const QNMD_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB_API_KEY: &str = "fedcba9876543210fedcba9876543210";

fn scratch_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "embra-qnmd-test-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn imported_intelligence_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Imported_Intelligence")
}

fn golden_algebra_fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../embra-qnm/tests/fixtures/golden_v1/embra_algebra.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Converts a `.graph.json` file into a canonical `wardsondb` `/soul.invariant/docs/soul` JSON
/// envelope and returns `(envelope_json_string, canonical_soul_sha256, weight_table_json_string)`.
fn build_wardsondb_soul_fixture(soul_key: &str, graph_filename: &str) -> (String, String, String) {
    let raw_text = std::fs::read_to_string(imported_intelligence_dir().join(graph_filename)).unwrap();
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

    let envelope = json!({
        "ok": true,
        "data": {
            "_id": "soul",
            "soul": soul_obj,
            "sealed": true,
        }
    });

    let alg_fix = golden_algebra_fixture();
    let weights_str = serde_json::to_string_pretty(&alg_fix[soul_key]["weight_table"]).unwrap();
    (envelope.to_string(), sha_hex, weights_str)
}

/// Custom trust stand-in returning exact `computed_hash` / `stored_hash` so `embra-qnmd`'s TOCTOU
/// soul-hash check against `wardsondb` is exercised end-to-end.
struct HashAwareTrust {
    ca: Arc<TestCa>,
    qnmd_token: String,
    soul_valid: bool,
    soul_sealed: bool,
    computed_hash: String,
    stored_hash: String,
    error: String,
}

#[tonic::async_trait]
impl TrustService for HashAwareTrust {
    async fn verify_soul(
        &self,
        _: tonic::Request<VerifySoulRequest>,
    ) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
        Ok(tonic::Response::new(VerifySoulResponse {
            valid: self.soul_valid,
            computed_hash: self.computed_hash.clone(),
            stored_hash: self.stored_hash.clone(),
            error: self.error.clone(),
        }))
    }

    async fn get_soul_status(
        &self,
        _: tonic::Request<GetSoulStatusRequest>,
    ) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
        Ok(tonic::Response::new(GetSoulStatusResponse {
            status: Some(SoulStatus {
                sealed: self.soul_sealed,
                sha256: self.computed_hash.clone(),
                sealed_at: None,
                verified: self.soul_valid,
            }),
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
                .is_some_and(|t| tls::same_token(&self.qnmd_token, t))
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

async fn start_hash_aware_trust(
    ca: Arc<TestCa>,
    tokens_dir: &Path,
    soul_valid: bool,
    soul_sealed: bool,
    expected_hash: &str,
    error: &str,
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
    let svc = HashAwareTrust {
        ca,
        qnmd_token: QNMD_TOKEN.to_string(),
        soul_valid,
        soul_sealed,
        computed_hash: expected_hash.to_string(),
        stored_hash: if soul_sealed {
            expected_hash.to_string()
        } else {
            String::new()
        },
        error: error.to_string(),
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
async fn mtls_caller_admission_soul_verification_and_tamper_standby() {
    let root = scratch_dir("security");
    let tokens_dir = root.join("trust");
    let state_dir = root.join("qnm_state");
    let key_file = root.join("wardsondb-api.key");
    std::fs::write(&key_file, format!("{DB_API_KEY}\n")).unwrap();

    let (envelope_body, soul_sha, weights_json) =
        build_wardsondb_soul_fixture("meridian", "Meridian_IDENTITY-SOUL.graph.json");
    let weights_path = root.join("Meridian_WEIGHTS.table.json");
    std::fs::write(&weights_path, weights_json).unwrap();

    let ca = Arc::new(TestCa::new());
    let body_clone = envelope_body.clone();
    let db = StandInDatabase::start(&ca, "wardsondb.localhost", move |path, key| {
        if path == "/soul.invariant/docs/soul" && key == Some(DB_API_KEY) {
            (200, body_clone.clone())
        } else {
            (
                401,
                r#"{"ok":false,"error":{"message":"unauthorized"}}"#.to_string(),
            )
        }
    })
    .await;

    let trust_addr =
        start_hash_aware_trust(ca.clone(), &tokens_dir, true, true, &soul_sha, "").await;

    let cfg = Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr,
        tokens_dir: tokens_dir.clone(),
        state_dir: state_dir.clone(),
        wardsondb_url: format!("https://wardsondb.localhost:{}", db.address.port()),
        wardsondb_addr: db.address.ip(),
        wardsondb_key_file: key_file.clone(),
        soul_file: None,
        weights_file: Some(weights_path.clone()),
        replay_capacity: 64,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon = start_on_listener(cfg, listener).await.unwrap();
    let addr = daemon.listen_addr;

    // 1. `embra-brain` client certificate: full access to all RPCs
    let mut brain = qnm_client(&ca, Some("embra-brain"), addr);
    let health = brain
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(health.ready);
    assert!(!health.degraded_baseline_only);
    assert!(health.psi_residual <= 1e-12);
    assert_eq!(health.active_graph_nodes, 100); // Meridian has 100 sealed anchor vertices

    let delta_summary = brain
        .push_world_deltas(PushWorldDeltasRequest {
            emitter_service: "embra-brain".to_string(),
            nodes: vec![NodeDelta {
                node_id: "cog:kg:proc_1".to_string(),
                stratum: Stratum::Cognitive as i32,
                node_kind: "KgProcedural".to_string(),
                removed: false,
                feature_vec: vec![0.25; 384],
                attrs: HashMap::new(),
                timestamp_ms: 1_000,
            }],
            edges: Vec::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(delta_summary.epoch_id, 1);
    assert!(delta_summary.psi_residual <= 1e-10);

    let pf = brain
        .evaluate_pre_flight(PreFlightRequest {
            session_id: "s1".to_string(),
            horizon_steps: 2,
            candidates: vec![CandidateAction {
                action_id: "a1".to_string(),
                action_kind: "tool_call".to_string(),
                target_name: "file_patch".to_string(),
                arg_embedding: vec![0.1; 384],
                touched_node_ids: vec!["cog:kg:proc_1".to_string()],
                mutates_state: true,
            }],
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(pf.evaluations.len(), 1);

    let cf = brain
        .query_cognitive_frame(CognitiveFrameRequest {
            session_id: "s1".to_string(),
            turn_embedding: vec![0.2; 384],
            seed_kg_node_ids: vec!["cog:kg:proc_1".to_string()],
            max_foresight_nodes: 4,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(cf.foresight_nodes.len(), 1);
    assert!(cf.structured_readout_block.contains("[QNM WORLD-STATE READOUT v1]"));

    let ack = brain
        .record_outcome(OutcomeRecord {
            session_id: "s1".to_string(),
            action_id: "a1".to_string(),
            succeeded: true,
            guardian_blocked: false,
            observed_latency_ms: 14.0,
            resource_delta: 0.05,
            swarm_budget_delta: 0.0,
            timestamp_ms: 1_050,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ack.replay_ring_len, 1);

    // 2. `embra-swarmd` client certificate: allowed on PushWorldDeltas + Health, denied on Brain-only RPCs
    let mut swarm = qnm_client(&ca, Some("embra-swarmd"), addr);
    assert!(
        swarm
            .push_world_deltas(PushWorldDeltasRequest {
                emitter_service: "embra-swarmd".to_string(),
                nodes: vec![NodeDelta {
                    node_id: "col:peer:1".to_string(),
                    stratum: Stratum::Collective as i32,
                    node_kind: "SwarmPeer".to_string(),
                    removed: false,
                    feature_vec: vec![0.5; 16],
                    attrs: HashMap::new(),
                    timestamp_ms: 1_100,
                }],
                edges: Vec::new(),
            })
            .await
            .is_ok()
    );
    assert!(swarm.get_health_and_invariants(HealthRequest {}).await.is_ok());
    assert_eq!(
        swarm
            .evaluate_pre_flight(PreFlightRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        swarm
            .trigger_consolidation(ConsolidationRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );

    // 3. Nameless loopback caller (`embrad`): allowed on Health, denied on unauthenticated PushWorldDeltas,
    //    allowed on PushWorldDeltas when presenting `embra-qnmd`'s boot token!
    let mut nameless = qnm_client(&ca, None, addr);
    assert!(nameless.health_check(HealthCheckRequest {}).await.is_ok());
    assert!(
        nameless
            .get_health_and_invariants(HealthRequest {})
            .await
            .is_ok()
    );
    assert_eq!(
        nameless
            .push_world_deltas(PushWorldDeltasRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let somatic_req = tls::with_token(
        PushWorldDeltasRequest {
            emitter_service: "embrad".to_string(),
            nodes: vec![NodeDelta {
                node_id: "som:dev:gpu0".to_string(),
                stratum: Stratum::Somatic as i32,
                node_kind: "ComputeDevice".to_string(),
                removed: false,
                feature_vec: vec![0.3, 0.7],
                attrs: HashMap::new(),
                timestamp_ms: 1_150,
            }],
            edges: Vec::new(),
        },
        QNMD_TOKEN,
    );
    assert!(nameless.push_world_deltas(somatic_req).await.is_ok());

    // 4. Unlisted client certificate (`embra-console`) is refused at the TLS 1.3 handshake!
    let mut console_client = qnm_client(&ca, Some("embra-console"), addr);
    assert!(
        console_client
            .health_check(HealthCheckRequest {})
            .await
            .is_err(),
        "unlisted client certificate must be rejected by ListVerifier"
    );

    // 5. Stranger CA client is refused at the TLS 1.3 handshake!
    let rogue_ca = TestCa::new();
    let mut rogue_client = qnm_client(&rogue_ca, Some("embra-brain"), addr);
    assert!(
        rogue_client
            .health_check(HealthCheckRequest {})
            .await
            .is_err()
    );

    daemon.shutdown().await.unwrap();

    // 6. TOCTOU soul hash mismatch between `embra-trustd` and `wardsondb` enters safe unready standby!
    let bad_trust_dir = root.join("trust_tampered");
    let wrong_hash = "f".repeat(64);
    let bad_trust_addr =
        start_hash_aware_trust(ca.clone(), &bad_trust_dir, true, true, &wrong_hash, "").await;
    let bad_cfg = Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr: bad_trust_addr,
        tokens_dir: bad_trust_dir,
        state_dir: root.join("qnm_tampered"),
        wardsondb_url: format!("https://wardsondb.localhost:{}", db.address.port()),
        wardsondb_addr: db.address.ip(),
        wardsondb_key_file: key_file,
        soul_file: None,
        weights_file: None,
        replay_capacity: 16,
    };
    let bad_daemon =
        start_on_listener(bad_cfg, TcpListener::bind("127.0.0.1:0").await.unwrap())
            .await
            .unwrap();
    let mut brain_bad = qnm_client(&ca, Some("embra-brain"), bad_daemon.listen_addr);
    let h_bad = brain_bad
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(!h_bad.ready);
    assert!(h_bad.degraded_baseline_only);
    assert_eq!(
        brain_bad
            .evaluate_pre_flight(PreFlightRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    bad_daemon.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn persistence_replay_ring_recovery_and_corrupt_checkpoint_rollback() {
    let root = scratch_dir("persistence");
    let tokens_dir = root.join("trust");
    let state_dir = root.join("qnm_state");

    // Small 6-node soul for rapid multi-restart checkpoint & replay.ring drills
    let mini_soul_path = root.join("mini_soul.graph.json");
    std::fs::write(
        &mini_soul_path,
        r#"{
            "name": "MiniSix",
            "format": "graph.v1",
            "nodes": [
                {"id": "a0", "type": "self", "text": "core"},
                {"id": "a1", "type": "value", "text": "v1"},
                {"id": "a2", "type": "value", "text": "v2"},
                {"id": "a3", "type": "value", "text": "v3"},
                {"id": "a4", "type": "trait", "text": "t1"},
                {"id": "a5", "type": "trait", "text": "t2"}
            ],
            "edges": [
                {"src": "a0", "dst": "a1", "relation": "holds_value"},
                {"src": "a2", "dst": "a3", "relation": "related_to"},
                {"src": "a4", "dst": "a5", "relation": "has_trait"},
                {"src": "a0", "dst": "a2", "relation": "enables"},
                {"src": "a3", "dst": "a4", "relation": "refines"}
            ]
        }"#,
    )
    .unwrap();

    let ca = TestCa::new();
    std::fs::create_dir_all(&tokens_dir).unwrap();
    let stand_in_trust =
        StandInTrust::start(ca, &tokens_dir, &[(tls::QNM_SERVICE, QNMD_TOKEN)]).await;
    std::fs::write(
        tls::token_path(&tokens_dir, tls::QNM_SERVICE),
        format!("{QNMD_TOKEN}\n"),
    )
    .unwrap();

    let make_cfg = || Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr: stand_in_trust.address,
        tokens_dir: tokens_dir.clone(),
        state_dir: state_dir.clone(),
        wardsondb_url: "http://127.0.0.1:1".to_string(),
        wardsondb_addr: "127.0.0.1".parse().unwrap(),
        wardsondb_key_file: root.join("unused.key"),
        soul_file: Some(mini_soul_path.clone()),
        weights_file: None,
        replay_capacity: 16,
    };

    // Pre-seed two verified checkpoints (`previous` = gen 1, `active` = gen 2) via QnmStore
    {
        let (store, _) = QnmStore::open(&state_dir, 16, Some(6)).unwrap();
        let c_cfg = CouplingConfig::for_algebra_dims(6, 5);
        let dev = NdArrayDevice::Cpu;
        let mut m1 = QnmWorldModel::<NdArray<f32>>::init(c_cfg.clone(), 11, &dev);
        m1.generation = 1;
        let e1 = EmaTargetEncoder::from_online(&m1.encoder, DEFAULT_EMA_TAU);
        store
            .promote_checkpoint(&m1.export_checkpoint_dto(Some(&e1)))
            .unwrap();

        let mut m2 = QnmWorldModel::<NdArray<f32>>::init(c_cfg, 22, &dev);
        m2.generation = 2;
        let e2 = EmaTargetEncoder::from_online(&m2.encoder, DEFAULT_EMA_TAU);
        store
            .promote_checkpoint(&m2.export_checkpoint_dto(Some(&e2)))
            .unwrap();
    }

    // Check 0700 directory isolation & absence of sacred soul files
    assert_eq!(
        std::fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(!state_dir.join("soul.sha256").exists());
    assert!(!state_dir.join("soul.invariant").exists());

    // Boot #1: restores generation 2, records 4 transitions into `replay.ring`
    let d1 = start_on_listener(
        make_cfg(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    )
    .await
    .unwrap();
    let mut brain = qnm_client(&stand_in_trust.ca, Some("embra-brain"), d1.listen_addr);
    let h1 = brain
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(h1.ready && !h1.degraded_baseline_only);
    assert_eq!(h1.active_model_generation, 2);

    for k in 0..4_u64 {
        brain
            .push_world_deltas(PushWorldDeltasRequest {
                emitter_service: "embra-brain".to_string(),
                nodes: vec![NodeDelta {
                    node_id: format!("cog:entry:{k}"),
                    stratum: Stratum::Cognitive as i32,
                    node_kind: "KgEntry".to_string(),
                    removed: false,
                    feature_vec: vec![0.1 * (k as f32 + 1.0); 384],
                    attrs: HashMap::new(),
                    timestamp_ms: 500 + k * 10,
                }],
                edges: Vec::new(),
            })
            .await
            .unwrap();
        let ack = brain
            .record_outcome(OutcomeRecord {
                session_id: "sess".to_string(),
                action_id: format!("act_{k}"),
                succeeded: true,
                guardian_blocked: false,
                observed_latency_ms: 9.0,
                resource_delta: 0.03,
                swarm_budget_delta: 0.0,
                timestamp_ms: 505 + k * 10,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(ack.replay_ring_len, k + 1);
    }
    d1.shutdown().await.unwrap();
    assert!(
        state_dir.join("state.cbor").exists() && state_dir.join("state.sha256").exists(),
        "validated generation >= 1 shutdown must persist state.cbor + state.sha256"
    );

    // Boot #1b: clean restart with intact gen 2 checkpoint restores `state.cbor` arena & epoch_id!
    let d1b = start_on_listener(
        make_cfg(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    )
    .await
    .unwrap();
    let mut brain1b = qnm_client(&stand_in_trust.ca, Some("embra-brain"), d1b.listen_addr);
    let h1b = brain1b
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(h1b.model_admitted);
    assert_eq!(h1b.active_model_generation, 2);
    assert!(h1b.epoch_id >= 1);
    d1b.shutdown().await.unwrap();

    // Simulate power-loss truncated tail frame on `replay.ring` + corrupt `checkpoints/active.cbor`!
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(state_dir.join("replay.ring"))
            .unwrap();
        f.write_all(b"QNR2\x09\x00").unwrap();
    }
    std::fs::write(
        state_dir.join("checkpoints/active.cbor"),
        b"corrupted-active-bytes",
    )
    .unwrap();

    // Boot #2: recovers all 4 valid `replay.ring` entries AND rolls back `active` -> `previous` (gen 1)!
    let d2 = start_on_listener(
        make_cfg(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    )
    .await
    .unwrap();
    let mut brain2 = qnm_client(&stand_in_trust.ca, Some("embra-brain"), d2.listen_addr);
    let h2 = brain2
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(h2.ready && !h2.degraded_baseline_only);
    assert_eq!(
        h2.active_model_generation, 1,
        "must roll back from corrupt gen 2 to verified previous gen 1"
    );
    assert_eq!(
        h2.replay_ring_entries, 4,
        "must recover 4 valid frames despite truncated tail"
    );
    d2.shutdown().await.unwrap();

    // Corrupt BOTH `active.cbor` AND `previous.cbor` -> Boot #3 falls back to pure H_0 baseline (`degraded_baseline_only = true`)!
    std::fs::write(state_dir.join("checkpoints/active.cbor"), b"bad1").unwrap();
    std::fs::write(state_dir.join("checkpoints/previous.cbor"), b"bad2").unwrap();

    let d3 = start_on_listener(
        make_cfg(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    )
    .await
    .unwrap();
    let mut brain3 = qnm_client(&stand_in_trust.ca, Some("embra-brain"), d3.listen_addr);
    let h3 = brain3
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(h3.ready);
    assert!(
        h3.degraded_baseline_only,
        "double checkpoint corruption must enter degraded H_0 baseline mode"
    );
    assert_eq!(h3.active_model_generation, 0);
    d3.shutdown().await.unwrap();

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_client_grpc_load_keeps_hot_path_p99_decoupled_during_sched_idle_consolidation() {
    let root = scratch_dir("load_decoupling");
    let tokens_dir = root.join("trust");
    let state_dir = root.join("qnm_state");
    let key_file = root.join("wardsondb-api.key");
    std::fs::write(&key_file, format!("{DB_API_KEY}\n")).unwrap();

    // Full 100-node / 321-edge Embra soul!
    let (envelope_body, soul_sha, weights_json) =
        build_wardsondb_soul_fixture("embra", "Embra_IDENTITY-SOUL.graph.json");
    let weights_path = root.join("Embra_WEIGHTS.table.json");
    std::fs::write(&weights_path, weights_json).unwrap();

    let ca = Arc::new(TestCa::new());
    let db = StandInDatabase::start(&ca, "wardsondb.localhost", move |path, key| {
        if path == "/soul.invariant/docs/soul" && key == Some(DB_API_KEY) {
            (200, envelope_body.clone())
        } else {
            (401, String::new())
        }
    })
    .await;
    let trust_addr =
        start_hash_aware_trust(ca.clone(), &tokens_dir, true, true, &soul_sha, "").await;

    let cfg = Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr,
        tokens_dir,
        state_dir,
        wardsondb_url: format!("https://wardsondb.localhost:{}", db.address.port()),
        wardsondb_addr: db.address.ip(),
        wardsondb_key_file: key_file,
        soul_file: None,
        weights_file: Some(weights_path),
        replay_capacity: 128,
    };

    let daemon = start_on_listener(cfg, TcpListener::bind("127.0.0.1:0").await.unwrap())
        .await
        .unwrap();
    #[cfg(target_os = "linux")]
    assert!(
        daemon.sched_idle_active,
        "expected qnm-shadow-learner thread to run under Linux SCHED_IDLE"
    );

    let addr = daemon.listen_addr;
    let mut seed_client = qnm_client(&ca, Some("embra-brain"), addr);

    // Seed initial 3-stratum ego-graph + 8 closed outcomes in `replay.ring` (clearing Gen-0 admission floor)
    for i in 0..8_u64 {
        seed_client
            .push_world_deltas(PushWorldDeltasRequest {
                emitter_service: "embra-brain".to_string(),
                nodes: vec![
                    NodeDelta {
                        node_id: format!("cog:proc:{i}"),
                        stratum: Stratum::Cognitive as i32,
                        node_kind: "KgProcedural".to_string(),
                        removed: false,
                        feature_vec: vec![0.15; 384],
                        attrs: HashMap::new(),
                        timestamp_ms: 1_000 + i * 20,
                    },
                    NodeDelta {
                        node_id: format!("som:dev:{i}"),
                        stratum: Stratum::Somatic as i32,
                        node_kind: "ComputeDevice".to_string(),
                        removed: false,
                        feature_vec: vec![0.4; 16],
                        attrs: HashMap::new(),
                        timestamp_ms: 1_005 + i * 20,
                    },
                ],
                edges: vec![EdgeDelta {
                    src_id: format!("cog:proc:{i}"),
                    dst_id: format!("som:dev:{i}"),
                    relation: "routed_via".to_string(),
                    removed: false,
                    weight: 1.0,
                    timestamp_ms: 1_006 + i * 20,
                }],
            })
            .await
            .unwrap();

        seed_client
            .record_outcome(OutcomeRecord {
                session_id: "seed".to_string(),
                action_id: format!("seed_act_{i}"),
                succeeded: i % 2 == 0,
                guardian_blocked: i % 2 != 0,
                observed_latency_ms: 15.0 + (i as f32) * 20.0,
                resource_delta: 0.1,
                swarm_budget_delta: 0.02,
                timestamp_ms: 1_010 + i * 20,
            })
            .await
            .unwrap();
    }

    // Warm up TLS channels for hot-path clients before timed load window
    let n_clients = 3usize;
    let iters_per_client = if cfg!(debug_assertions) { 4usize } else { 18usize };
    let mut preflight_clients = Vec::with_capacity(n_clients);
    for _ in 0..n_clients {
        let mut c = qnm_client(&ca, Some("embra-brain"), addr);
        let _ = c.get_health_and_invariants(HealthRequest {}).await.unwrap();
        preflight_clients.push(c);
    }
    let mut health_client = qnm_client(&ca, None, addr);
    let _ = health_client
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap();

    // Launch background `SCHED_IDLE` shadow-learner consolidation hammer concurrently!
    let stop_hammer = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_hammer_clone = stop_hammer.clone();
    let mut learner_client = qnm_client(&ca, Some("embra-brain"), addr);
    let learner_task = tokio::spawn(async move {
        let mut consolidations = 0usize;
        while !stop_hammer_clone.load(std::sync::atomic::Ordering::Relaxed) {
            let steps = if cfg!(debug_assertions) { 1 } else { 4 };
            let resp = learner_client
                .trigger_consolidation(ConsolidationRequest {
                    max_gradient_steps: steps,
                    time_budget_ms: 2_500,
                })
                .await
                .unwrap()
                .into_inner();
            assert!(resp.validation_max_psi_residual <= 1e-10);
            consolidations += 1;
            if cfg!(debug_assertions) {
                break;
            }
        }
        consolidations
    });

    // Launch concurrent `embra-swarmd` delta streamer
    let stop_swarm = stop_hammer.clone();
    let mut swarm_client = qnm_client(&ca, Some("embra-swarmd"), addr);
    let swarm_task = tokio::spawn(async move {
        let mut seq = 0_u64;
        while !stop_swarm.load(std::sync::atomic::Ordering::Relaxed) {
            let summary = swarm_client
                .push_world_deltas(PushWorldDeltasRequest {
                    emitter_service: "embra-swarmd".to_string(),
                    nodes: vec![NodeDelta {
                        node_id: format!("col:frame:{seq}"),
                        stratum: Stratum::Collective as i32,
                        node_kind: "SwarmFrame".to_string(),
                        removed: false,
                        feature_vec: vec![0.2; 24],
                        attrs: HashMap::new(),
                        timestamp_ms: 2_000 + seq,
                    }],
                    edges: Vec::new(),
                })
                .await
                .unwrap()
                .into_inner();
            assert!(summary.psi_residual <= 1e-10);
            seq += 1;
            tokio::time::sleep(Duration::from_millis(4)).await;
        }
        seq
    });

    // Concurrent hot-path `EvaluatePreFlight` (4 candidates x horizon=2) + `GetHealthAndInvariants`
    let mut pf_handles = Vec::with_capacity(n_clients);
    for (cid, mut client) in preflight_clients.into_iter().enumerate() {
        pf_handles.push(tokio::spawn(async move {
            let candidates: Vec<CandidateAction> = (0..4)
                .map(|k| CandidateAction {
                    action_id: format!("pf_{cid}_{k}"),
                    action_kind: "tool_call".to_string(),
                    target_name: format!("tool_{k}"),
                    arg_embedding: vec![0.12; 384],
                    touched_node_ids: vec!["cog:proc:0".to_string()],
                    mutates_state: k % 2 == 0,
                })
                .collect();
            let mut latencies_ms = Vec::with_capacity(iters_per_client);
            for _ in 0..iters_per_client {
                let t0 = Instant::now();
                let resp = client
                    .evaluate_pre_flight(PreFlightRequest {
                        session_id: format!("load_{cid}"),
                        horizon_steps: 2,
                        candidates: candidates.clone(),
                    })
                    .await
                    .unwrap()
                    .into_inner();
                let elapsed = t0.elapsed().as_secs_f64() * 1_000.0;
                assert_eq!(resp.evaluations.len(), 4);
                latencies_ms.push(elapsed);
            }
            latencies_ms
        }));
    }

    let health_iters = iters_per_client * 2;
    let health_task = tokio::spawn(async move {
        let mut lats = Vec::with_capacity(health_iters);
        for _ in 0..health_iters {
            let t0 = Instant::now();
            let h = health_client
                .get_health_and_invariants(HealthRequest {})
                .await
                .unwrap()
                .into_inner();
            let elapsed = t0.elapsed().as_secs_f64() * 1_000.0;
            assert!(h.ready);
            assert!(h.psi_residual <= 1e-10);
            lats.push(elapsed);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        lats
    });

    let mut all_pf_ms = Vec::new();
    for h in pf_handles {
        all_pf_ms.extend(h.await.unwrap());
    }
    let mut all_health_ms = health_task.await.unwrap();

    stop_hammer.store(true, std::sync::atomic::Ordering::Relaxed);
    let consolidations_done = learner_task.await.unwrap();
    let swarm_pushes = swarm_task.await.unwrap();
    assert!(consolidations_done >= 1);
    assert!(swarm_pushes >= 1);

    all_pf_ms.sort_by(f64::total_cmp);
    all_health_ms.sort_by(f64::total_cmp);

    let pct = |v: &[f64], num: usize| v[((v.len() * num) / 100).min(v.len() - 1)];
    let pf_p50 = pct(&all_pf_ms, 50);
    let pf_p95 = pct(&all_pf_ms, 95);
    let pf_p99 = pct(&all_pf_ms, 99);
    let hl_p50 = pct(&all_health_ms, 50);
    let hl_p99 = pct(&all_health_ms, 99);

    println!(
        "[embra-qnmd M3 mTLS load & SCHED_IDLE decoupling] samples={} consolidations={} swarm_deltas={} -> PreFlight p50={pf_p50:.2} ms, p95={pf_p95:.2} ms, p99={pf_p99:.2} ms | Health p50={hl_p50:.3} ms, p99={hl_p99:.3} ms (release={})",
        all_pf_ms.len(),
        consolidations_done,
        swarm_pushes,
        !cfg!(debug_assertions)
    );

    if !cfg!(debug_assertions) {
        assert!(
            hl_p99 < 10.0,
            "GetHealthAndInvariants p99 stalled during consolidation: {hl_p99:.2} ms"
        );
        assert!(
            pf_p50 < 20.0 && pf_p99 < 45.0,
            "EvaluatePreFlight TLS gRPC p99 stalled during concurrent SCHED_IDLE consolidation: p50={pf_p50:.2} ms, p99={pf_p99:.2} ms"
        );
    }

    daemon.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
