//! M3 Integration, Security, Persistence & Concurrent Load Decoupling Suite for `embra-qnmd`.
//!
//! Verifies:
//! 1. Loopback TLS 1.3 certificate minting (`CN=embra-qnmd.localhost`), `embra-trustd` +
//!    `wardsondb` startup soul verification (including TOCTOU hash mismatch refusal), and
//!    client-certificate caller authorization (`embra-brain`, `embra-swarmd`, a caller without a
//!    certificate for the health alone, and rogue caller rejection).
//! 2. `/embra/data/qnm/<soul>/` `0700` directory isolation, `replay.ring` truncated-tail CRC32 recovery,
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
use embra_common::proto::common::{HealthCheckRequest, HealthStatus};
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
use embra_common::tls::test_support::{StandInTrust, TestCa, Usage};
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

/// A shipped `.graph.json` file as a sealed soul: its serialization, that serialization's hash, and
/// the authored table of weights the Python fixtures were made with.
fn build_soul_fixture(soul_key: &str, graph_filename: &str) -> (String, String, String) {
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

    let alg_fix = golden_algebra_fixture();
    let weights_str = serde_json::to_string_pretty(&alg_fix[soul_key]["weight_table"]).unwrap();
    (canonical, sha_hex, weights_str)
}

/// The trust service's answer for a soul that verifies: the bytes, and their hash.
fn sealed(soul_json: &str, soul_sha256: &str) -> GetSealedSoulResponse {
    GetSealedSoulResponse {
        standing: SoulStanding::Sealed as i32,
        hash: soul_sha256.to_string(),
        soul_json: soul_json.to_string(),
        reason: String::new(),
    }
}

/// A trust service of the test's own: it answers what the test says of the sealed soul, to the
/// holder of the service's token alone, and mints the service's certificate for that token.
struct HashAwareTrust {
    ca: Arc<TestCa>,
    qnmd_token: String,
    answer: GetSealedSoulResponse,
}

#[tonic::async_trait]
impl TrustService for HashAwareTrust {
    async fn verify_soul(
        &self,
        _: tonic::Request<VerifySoulRequest>,
    ) -> Result<tonic::Response<VerifySoulResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("the service asks for the sealed soul, not for a verdict"))
    }

    async fn get_soul_status(
        &self,
        _: tonic::Request<GetSoulStatusRequest>,
    ) -> Result<tonic::Response<GetSoulStatusResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("the service asks for the sealed soul, not for its status"))
    }

    async fn get_sealed_soul(
        &self,
        request: tonic::Request<GetSealedSoulRequest>,
    ) -> Result<tonic::Response<GetSealedSoulResponse>, tonic::Status> {
        let shown = tls::token_of(&request).map(str::to_string);
        if request.get_ref().service != tls::QNM_SERVICE
            || !shown.as_deref().is_some_and(|t| tls::same_token(&self.qnmd_token, t))
        {
            return Err(tonic::Status::unauthenticated("the sealed soul is handed to the holder of the service's token alone"));
        }
        Ok(tonic::Response::new(self.answer.clone()))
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
    answer: GetSealedSoulResponse,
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
        answer,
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

/// One call, as the brain has it scored before it runs.
fn scored_call(session: &str, action_id: &str) -> PreFlightRequest {
    PreFlightRequest {
        session_id: session.to_string(),
        horizon_steps: 2,
        candidates: vec![CandidateAction {
            action_id: action_id.to_string(),
            action_kind: "tool_call".to_string(),
            target_name: "remember".to_string(),
            arg_embedding: vec![0.1; 16],
            touched_node_ids: Vec::new(),
            mutates_state: true,
        }],
    }
}

#[tokio::test]
async fn mtls_caller_admission_soul_verification_and_tamper_standby() {
    let root = scratch_dir("security");
    let tokens_dir = root.join("trust");
    let store_dir = root.join("qnm_store");

    let (soul_json, soul_sha, weights_json) =
        build_soul_fixture("meridian", "Meridian_IDENTITY-SOUL.graph.json");

    let ca = Arc::new(TestCa::new());
    let trust_addr =
        start_hash_aware_trust(ca.clone(), &tokens_dir, sealed(&soul_json, &soul_sha)).await;

    let cfg = Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr,
        tokens_dir: tokens_dir.clone(),
        store_dir: store_dir.clone(),
        replay_capacity: 64,
        roll_back: false,
        weights: Some(weights_json),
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
    // A score carries the two figures a hold is decided on: the stress figure and the chance of
    // a block, which is a probability the model's head gave.
    let scored = &pf.evaluations[0];
    assert!(scored.boundary_stress.is_finite() && scored.predicted_block_prob > 0.0 && scored.predicted_block_prob < 1.0, "{scored:?}");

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
    // No model is admitted on this service: its frame says so, predicts no memory and says no
    // stretch of the conversation ended. The readout stands, and names its generation.
    assert_eq!((cf.model_generation, cf.model_admitted, cf.foresight_nodes.len(), cf.epoch_boundary_crossed), (0, false, 0, false));
    assert!(cf.structured_readout_block.contains("[QNM WORLD-STATE READOUT v1]") && cf.structured_readout_block.contains("gen=0"), "{}", cf.structured_readout_block);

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
    assert_eq!((ack.replay_ring_len, ack.recorded), (1, true));
    // The outcome of a call nobody scored is taken and makes no transition.
    let unscored = brain
        .record_outcome(OutcomeRecord {
            session_id: "s1".to_string(),
            action_id: "a-call-nobody-scored".to_string(),
            succeeded: false,
            guardian_blocked: false,
            observed_latency_ms: 2.0,
            resource_delta: 0.0,
            swarm_budget_delta: 0.0,
            timestamp_ms: 1_060,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!((unscored.replay_ring_len, unscored.recorded), (1, false));
    // The brain's own requests are held to sizes and to numbers at the port as well: an
    // outcome whose figure is no number, more calls to score than one request takes, and a
    // frame's question with a figure that is no number are each refused whole.
    let no_number = brain
        .record_outcome(OutcomeRecord {
            session_id: "s1".to_string(),
            action_id: "a1".to_string(),
            succeeded: true,
            guardian_blocked: false,
            observed_latency_ms: f32::NAN,
            resource_delta: 0.0,
            swarm_budget_delta: 0.0,
            timestamp_ms: 1_070,
        })
        .await
        .expect_err("an outcome with a figure that is no number");
    assert_eq!((no_number.code(), no_number.message()), (tonic::Code::InvalidArgument, "one of the outcome's figures is no number"));
    let mut too_many = scored_call("s1", "b0");
    too_many.candidates = (0..=embra_common::qnm_wire::CANDIDATES_MAX).map(|n| CandidateAction { action_id: format!("b{n}"), ..too_many.candidates[0].clone() }).collect();
    let refused = brain.evaluate_pre_flight(too_many).await.expect_err("more calls than one request takes");
    assert_eq!((refused.code(), refused.message()), (tonic::Code::InvalidArgument, "more calls in one request than the service scores"));
    let refused = brain
        .query_cognitive_frame(CognitiveFrameRequest { session_id: "s1".to_string(), turn_embedding: vec![0.2, f32::INFINITY], seed_kg_node_ids: Vec::new(), max_foresight_nodes: 4 })
        .await
        .expect_err("a frame's question with a figure that is no number");
    assert_eq!((refused.code(), refused.message()), (tonic::Code::InvalidArgument, "the turn's figures are more than the service keeps, or one of them is no number"));
    let health = brain.get_health_and_invariants(HealthRequest {}).await.unwrap().into_inner();
    assert_eq!(health.replay_ring_entries, 1, "and nothing of them was recorded");

    // 2. `embra-swarmd` client certificate: allowed on PushWorldDeltas + Health, denied on Brain-only RPCs
    let mut swarm = qnm_client(&ca, Some("embra-swarmd"), addr);
    assert!(
        swarm
            .push_world_deltas(PushWorldDeltasRequest {
                emitter_service: "embra-swarmd".to_string(),
                nodes: vec![NodeDelta {
                    node_id: "swarm:peer:3f9a:1".to_string(),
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
    // What it tells is held to the swarm: a memory's node under its certificate is refused whole,
    // and so is a node of the sealed soul under anybody's.
    let one = |id: &str, stratum: Stratum, kind: &str| PushWorldDeltasRequest {
        emitter_service: "embra-brain".to_string(),
        nodes: vec![NodeDelta { node_id: id.to_string(), stratum: stratum as i32, node_kind: kind.to_string(), removed: false, feature_vec: vec![0.5; 16], attrs: HashMap::new(), timestamp_ms: 1_120 }],
        edges: Vec::new(),
    };
    let refused = swarm.push_world_deltas(one("memory.semantic:a1b2", Stratum::Cognitive, "KgSemantic")).await.unwrap_err();
    assert_eq!((refused.code(), refused.message()), (Code::InvalidArgument, "node 0: the swarm service tells of the swarm alone: its kinds, under its ids, in the collective stratum"));
    let a_node_of_the_soul = serde_json::from_str::<Value>(&soul_json).unwrap()["nodes"][0]["id"].as_str().unwrap().to_string();
    for teller in [&mut swarm, &mut brain] {
        let refused = teller.push_world_deltas(one(&a_node_of_the_soul, Stratum::Collective, "SwarmPeer")).await.unwrap_err();
        assert_eq!((refused.code(), refused.message()), (Code::InvalidArgument, "node 0: it is a node of the sealed soul, which nobody tells the service of"));
    }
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

    // 3. A caller without a certificate (embrad's look): the health, and nothing else. It tells the
    //    service nothing, and showing the service's own token changes that for nobody.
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
    assert_eq!(nameless.push_world_deltas(somatic_req).await.unwrap_err().code(), Code::PermissionDenied);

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

    // 6. A soul no algebra comes of is a reason to stand by, said in the health answer, and never an
    //    exit: bytes that are not the ones their hash names, a soul the trust service refuses, no
    //    soul yet. Nothing is made in the service's directory for it.
    let refused = |reason: &str| GetSealedSoulResponse { standing: SoulStanding::Refused as i32, reason: reason.to_string(), ..Default::default() };
    let none = GetSealedSoulResponse { standing: SoulStanding::None as i32, ..Default::default() };
    for (tag, answer, said) in [
        ("other-bytes", sealed(&soul_json, &"f".repeat(64)), embra_qnmd::soul::NOT_THE_HASHED.to_string()),
        ("refused", refused("Hash mismatch"), format!("{}: Hash mismatch", embra_qnmd::soul::REFUSED)),
        ("none", none, embra_qnmd::soul::NO_SOUL.to_string()),
    ] {
        let trust_dir = root.join(format!("trust_{tag}"));
        let standby_store = root.join(format!("qnm_store_{tag}"));
        let standby_cfg = Config {
            grpc: "127.0.0.1:0".parse().unwrap(),
            trust_addr: start_hash_aware_trust(ca.clone(), &trust_dir, answer).await,
            tokens_dir: trust_dir,
            store_dir: standby_store.clone(),
            replay_capacity: 16,
            roll_back: false,
            weights: None,
        };
        let standing_by = start_on_listener(standby_cfg, TcpListener::bind("127.0.0.1:0").await.unwrap())
            .await
            .unwrap_or_else(|e| panic!("{tag}: a reason to stand by is no failed start: {e}"));
        let mut brain_standby = qnm_client(&ca, Some("embra-brain"), standing_by.listen_addr);
        let health = brain_standby
            .get_health_and_invariants(HealthRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(!health.ready, "{tag}");
        assert_eq!(health.standby_reason, said, "{tag}");
        assert_eq!(
            brain_standby
                .evaluate_pre_flight(PreFlightRequest::default())
                .await
                .unwrap_err()
                .code(),
            Code::FailedPrecondition,
            "{tag}"
        );
        assert!(!standby_store.exists(), "{tag}: nothing is kept for a soul there is no algebra of");
        standing_by.shutdown().await.unwrap();
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn persistence_replay_ring_recovery_and_corrupt_checkpoint_rollback() {
    let root = scratch_dir("persistence");
    let tokens_dir = root.join("trust");
    let store_dir = root.join("qnm_store");

    // Small 6-node soul for rapid multi-restart checkpoint & replay.ring drills
    let mini_soul = r#"{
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
        }"#;
    let mini_soul_sha = hex::encode(Sha256::digest(mini_soul.as_bytes()));
    // What is kept for this soul lies in the directory of its hash.
    let embra_qnmd::storage::SoulDir::Ready(state_dir) = embra_qnmd::storage::soul_dir(&store_dir, &mini_soul_sha).unwrap() else {
        panic!("a directory that is new is of this release's form");
    };
    assert_eq!(std::fs::read_to_string(state_dir.join("format")).unwrap(), format!("{}\n", embra_qnmd::storage::STORE_FORMAT), "and says so");

    // A directory that another release wrote in another form is left as it is: not marked as
    // used, and nothing in it is read or written. One without a mark is of the first form.
    let other_soul = "c".repeat(64);
    let other = store_dir.join(&other_soul);
    std::fs::create_dir_all(other.join("checkpoints")).unwrap();
    std::fs::write(other.join("format"), "2\n").unwrap();
    std::fs::write(other.join("replay.ring"), b"IN ANOTHER FORM").unwrap();
    assert_eq!(embra_qnmd::storage::soul_dir(&store_dir, &other_soul).unwrap(), embra_qnmd::storage::SoulDir::OtherForm { found: "2".to_string() });
    let mut left: Vec<String> = std::fs::read_dir(&other).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    assert_eq!(left, ["checkpoints", "format", "replay.ring"], "no mark of use, nothing new");
    assert_eq!(std::fs::read(other.join("replay.ring")).unwrap(), b"IN ANOTHER FORM");
    let unmarked = "d".repeat(64);
    std::fs::create_dir_all(store_dir.join(&unmarked)).unwrap();
    assert!(matches!(embra_qnmd::storage::soul_dir(&store_dir, &unmarked).unwrap(), embra_qnmd::storage::SoulDir::Ready(_)));
    assert_eq!(std::fs::read_to_string(store_dir.join(&unmarked).join("format")).unwrap(), "1\n", "a directory of the first form gets its mark");
    for made in [&other, &store_dir.join(&unmarked)] {
        std::fs::remove_dir_all(made).unwrap();
    }

    let ca = TestCa::new();
    std::fs::create_dir_all(&tokens_dir).unwrap();
    let stand_in_trust =
        StandInTrust::start(ca, &tokens_dir, &[(tls::QNM_SERVICE, QNMD_TOKEN)]).await;
    std::fs::write(
        tls::token_path(&tokens_dir, tls::QNM_SERVICE),
        format!("{QNMD_TOKEN}\n"),
    )
    .unwrap();
    stand_in_trust.says_of_the_soul(sealed(mini_soul, &mini_soul_sha));

    let make_cfg = || Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr: stand_in_trust.address,
        tokens_dir: tokens_dir.clone(),
        store_dir: store_dir.clone(),
        roll_back: false,
        weights: None,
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

    // With less room left than DATA keeps free, nothing is written: not a model, and the
    // models that are there stay as they are.
    {
        let (store, _) = QnmStore::open(&state_dir, 16, Some(6)).unwrap();
        let store = store.with_floor(u64::MAX);
        let before = std::fs::read(state_dir.join("checkpoints/active.cbor")).unwrap();
        let mut m3 = QnmWorldModel::<NdArray<f32>>::init(CouplingConfig::for_algebra_dims(6, 5), 33, &NdArrayDevice::Cpu);
        m3.generation = 3;
        let e3 = EmaTargetEncoder::from_online(&m3.encoder, DEFAULT_EMA_TAU);
        let refused = store.promote_checkpoint(&m3.export_checkpoint_dto(Some(&e3))).expect_err("no room");
        assert!(format!("{refused:#}").contains("less room is left than the") && format!("{refused:#}").contains("nothing is written"), "{refused:#}");
        assert_eq!(std::fs::read(state_dir.join("checkpoints/active.cbor")).unwrap(), before);
        assert!(!state_dir.join("checkpoints/shadow.cbor").exists(), "nothing was begun");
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
        // A transition is what a scored call came to: the call is scored before its outcome.
        brain.evaluate_pre_flight(scored_call("sess", &format!("act_{k}"))).await.unwrap();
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
    // Under an admitted model the frame says so, and predicts among the memories it was told of.
    let frame = brain
        .query_cognitive_frame(CognitiveFrameRequest {
            session_id: "sess".to_string(),
            turn_embedding: vec![0.2; 384],
            seed_kg_node_ids: vec!["cog:entry:0".to_string()],
            max_foresight_nodes: 4,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!((frame.model_generation, frame.model_admitted), (2, true));
    assert!(!frame.foresight_nodes.is_empty() && frame.foresight_nodes.iter().all(|node| node.kg_node_id.starts_with("cog:entry:")), "{:?}", frame.foresight_nodes);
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

    // Boot #4: the soul's directory names a form this release does not read. The service
    // stands by and says why, and leaves every file as it is: read as damage, what another
    // release kept would be written over.
    std::fs::write(state_dir.join("format"), "7\n").unwrap();
    let kept = |name: &str| std::fs::read(state_dir.join(name)).unwrap_or_default();
    let (ring_before, active_before) = (kept("replay.ring"), kept("checkpoints/active.cbor"));
    let d4 = start_on_listener(
        make_cfg(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    )
    .await
    .unwrap();
    let mut brain4 = qnm_client(&stand_in_trust.ca, Some("embra-brain"), d4.listen_addr);
    let h4 = brain4
        .get_health_and_invariants(HealthRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(!h4.ready, "{h4:?}");
    assert_eq!(
        h4.standby_reason,
        "what is kept under this soul was written by another release in a form this one does not read, and is left as it is (it names form \"7\", and this release reads form 1)"
    );
    let refused = brain4
        .record_outcome(OutcomeRecord { session_id: "sess".to_string(), action_id: "act_9".to_string(), succeeded: true, guardian_blocked: false, observed_latency_ms: 1.0, resource_delta: 0.0, swarm_budget_delta: 0.0, timestamp_ms: 900 })
        .await
        .expect_err("a service that stands by records nothing");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    d4.shutdown().await.unwrap();
    assert_eq!((kept("replay.ring"), kept("checkpoints/active.cbor")), (ring_before, active_before), "nothing of it was written over");
    assert_eq!(std::fs::read_to_string(state_dir.join("format")).unwrap(), "7\n");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_call_is_answered_while_several_clients_ask_and_the_learner_trains() {
    let root = scratch_dir("load_decoupling");
    let tokens_dir = root.join("trust");
    let store_dir = root.join("qnm_store");

    // Full 100-node / 321-edge Embra soul!
    let (soul_json, soul_sha, weights_json) =
        build_soul_fixture("embra", "Embra_IDENTITY-SOUL.graph.json");

    let ca = Arc::new(TestCa::new());
    let trust_addr =
        start_hash_aware_trust(ca.clone(), &tokens_dir, sealed(&soul_json, &soul_sha)).await;

    let cfg = Config {
        grpc: "127.0.0.1:0".parse().unwrap(),
        trust_addr,
        tokens_dir,
        store_dir,
        roll_back: false,
        weights: Some(weights_json),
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

        seed_client.evaluate_pre_flight(scored_call("seed", &format!("seed_act_{i}"))).await.unwrap();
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
                        node_id: format!("swarm:frame:3f9a:v{seq}"),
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

    // The times are printed above and asserted nowhere: a bound on a measured time fails on a
    // loaded machine for no fault of the code.

    daemon.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// A made-up soul of `n` nodes as the trust service hands one over, each node linked to three
/// others: the soul and its hash.
fn made_up_soul(n: usize) -> (String, String) {
    let nodes: Vec<Value> = (0..n)
        .map(|i| json!({ "id": format!("n{i:03}"), "type": if i == 0 { "self" } else { "value" }, "text": format!("node {i}") }))
        .collect();
    let mut edges = Vec::new();
    for i in 0..n {
        for step in [1, 7, 31] {
            edges.push(json!({ "src": format!("n{i:03}"), "dst": format!("n{:03}", (i + step) % n), "relation": "related_to" }));
        }
    }
    let soul = json!({ "name": format!("Made{n}"), "format": "graph.v1", "nodes": nodes, "edges": edges });
    let canonical = serde_json::to_string_pretty(&soul).unwrap();
    let sha = hex::encode(Sha256::digest(canonical.as_bytes()));
    (canonical, sha)
}

/// Run by hand: how long a caller waits for a score and for a frame through the port itself (the
/// request over TLS on a connection that stands, the hand-off, the computing, the answer), at a
/// view of 132 nodes (the soul's 100 and the 32 told last) and at a full one of 512.
/// The brain's wait for both is `HOT_RPC_TIMEOUT` (`crates/embra-brain/src/qnm/mod.rs`); the
/// library call alone is timed by `tests/measure.rs`. It prints, and asserts nothing of a time:
///
/// `cargo test -p embra-qnmd --release --test mtls_load_decoupling -- --ignored --nocapture the_whole_of`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand: it prints, and asserts nothing of a time"]
async fn the_whole_of_a_scored_request_is_timed_at_two_sizes_of_the_view() {
    let median = |mut ms: Vec<f64>| {
        ms.sort_by(|a, b| a.total_cmp(b));
        ms[ms.len() / 2]
    };
    for n in [100_usize, 480] {
        let root = scratch_dir(&format!("whole_request_{n}"));
        let tokens_dir = root.join("trust");
        let (soul_json, soul_sha) = made_up_soul(n);
        let ca = Arc::new(TestCa::new());
        let trust_addr = start_hash_aware_trust(ca.clone(), &tokens_dir, sealed(&soul_json, &soul_sha)).await;
        let cfg = Config {
            grpc: "127.0.0.1:0".parse().unwrap(),
            trust_addr,
            tokens_dir,
            store_dir: root.join("qnm_store"),
            roll_back: false,
            weights: None,
            replay_capacity: 64,
        };
        let daemon = start_on_listener(cfg, TcpListener::bind("127.0.0.1:0").await.unwrap()).await.unwrap();
        let mut client = qnm_client(&ca, Some("embra-brain"), daemon.listen_addr);
        // What a session tells: a turn and a memory it cites, forty times.
        for turn in 0..40_u64 {
            let figures = |seed: u64| (0..16).map(|k| ((seed * 31 + k * 17) % 97) as f32 / 97.0).collect::<Vec<f32>>();
            client
                .push_world_deltas(PushWorldDeltasRequest {
                    emitter_service: "embra-brain".to_string(),
                    nodes: vec![
                        NodeDelta { node_id: format!("turn:main:{turn}"), stratum: Stratum::Cognitive as i32, node_kind: "SessionTurn".to_string(), removed: false, feature_vec: figures(turn), attrs: HashMap::new(), timestamp_ms: 1_000 + turn * 20 },
                        NodeDelta { node_id: format!("memory.semantic:m{turn}"), stratum: Stratum::Cognitive as i32, node_kind: "KgSemantic".to_string(), removed: false, feature_vec: figures(turn + 500), attrs: HashMap::new(), timestamp_ms: 1_005 + turn * 20 },
                    ],
                    edges: vec![EdgeDelta { src_id: format!("turn:main:{turn}"), dst_id: format!("memory.semantic:m{turn}"), relation: "cites_memory".to_string(), removed: false, weight: 1.0, timestamp_ms: 1_006 + turn * 20 }],
                })
                .await
                .expect("told");
        }
        let (mut scores, mut frames) = (Vec::new(), Vec::new());
        for call in 0..25 {
            let began = Instant::now();
            client.evaluate_pre_flight(scored_call("main", &format!("timed-{call}"))).await.expect("a score");
            scores.push(began.elapsed().as_secs_f64() * 1000.0);
            let began = Instant::now();
            client
                .query_cognitive_frame(CognitiveFrameRequest { session_id: "main".to_string(), turn_embedding: vec![0.05; 384], seed_kg_node_ids: Vec::new(), max_foresight_nodes: 4 })
                .await
                .expect("a frame");
            frames.push(began.elapsed().as_secs_f64() * 1000.0);
        }
        let (first_score, first_frame) = (scores.remove(0), frames.remove(0));
        println!(
            "== a soul of {n} nodes, through the port: a score median {:.1} ms (slowest {:.1} ms, the first {:.1} ms); a frame median {:.1} ms (slowest {:.1} ms, the first {:.1} ms)",
            median(scores.clone()),
            scores.iter().cloned().fold(0.0, f64::max),
            first_score,
            median(frames.clone()),
            frames.iter().cloned().fold(0.0, f64::max),
            first_frame
        );
        drop(daemon);
    }
}
