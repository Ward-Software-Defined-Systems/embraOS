//! M2 Integration Suite: 3-Stratum Temporal Multigraph Churn/Eviction, Permutation Invariance,
//! Non-Collapsing Graph-JEPA Shadow Training, 3-Stage Invariant Gate Drills, `PI_SIDE` Event-Map
//! Golden Parity, Foresight Readout, and Sub-10 ms CPU Pre-Flight Latency Gate.

#![cfg(feature = "ndarray")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use burn_autodiff::Autodiff;
use burn_ndarray::{NdArray, NdArrayDevice};
use burn_tensor::Tensor;
use embra_qnm::{
    AnchorRolloutCase, AnchorValidationSet, CandidateActionSpec, CognitiveFrameQuery,
    CouplingConfig, DEFAULT_EMA_TAU, DeterministicRng, EdgeDeltaSpec, EmaTargetEncoder,
    EpochGateState, EventMapReadout, GateDecision, GateRejection, GraphPoissonAlgebra,
    InvariantGate, InvariantGateConfig, MultigraphConfig, NodeDeltaSpec, NodeKind,
    ObservedOutcomeSpec, PreFlightPolicy, QnmWorldModel, RawIdentityGraph, ShadowLossConfig,
    ShadowTrainer, Stratum, TemporalMultigraph, TransitionSample, WeightTable, evaluate_preflight,
    evaluate_shadow_loss, query_cognitive_frame,
};
use nalgebra::DVector;
use serde_json::Value;

type CpuBackend = NdArray<f32>;
type TrainBackend = Autodiff<NdArray<f32>>;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden_v1")
}

fn imported_intelligence_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Imported_Intelligence")
}

fn load_fixture_json(file_name: &str) -> Value {
    let path = fixtures_dir().join(file_name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse JSON {}: {e}", path.display()))
}

fn load_embra_and_meridian() -> (GraphPoissonAlgebra, GraphPoissonAlgebra) {
    let alg_fix = load_fixture_json("embra_algebra.json");

    let embra_raw =
        std::fs::read_to_string(imported_intelligence_dir().join("Embra_IDENTITY-SOUL.graph.json"))
            .expect("read Embra_IDENTITY-SOUL.graph.json");
    let embra_graph = RawIdentityGraph::from_json_str(&embra_raw).unwrap();
    let embra_table = WeightTable::from_json_value(&alg_fix["embra"]["weight_table"]).unwrap();
    let embra = GraphPoissonAlgebra::from_sealed_soul(&embra_graph, &embra_table).unwrap();

    let mer_raw = std::fs::read_to_string(
        imported_intelligence_dir().join("Meridian_IDENTITY-SOUL.graph.json"),
    )
    .expect("read Meridian_IDENTITY-SOUL.graph.json");
    let mer_graph = RawIdentityGraph::from_json_str(&mer_raw).unwrap();
    let mer_table = WeightTable::from_json_value(&alg_fix["meridian"]["weight_table"]).unwrap();
    let meridian = GraphPoissonAlgebra::from_sealed_soul(&mer_graph, &mer_table).unwrap();

    (embra, meridian)
}

fn synthetic_feature_vec(dim: usize, seed: u64) -> Vec<f32> {
    let mut rng = DeterministicRng::new(seed);
    (0..dim).map(|_| rng.uniform(0.5)).collect()
}

fn synthetic_core_state(alg: &GraphPoissonAlgebra, seed: u64) -> DVector<f64> {
    let mut rng = DeterministicRng::new(seed);
    let mut v = DVector::from_iterator(
        alg.vertex_dim(),
        (0..alg.vertex_dim()).map(|_| f64::from(rng.uniform(1.0))),
    );
    let h0 = alg.baseline_h0(&v);
    if h0 > 1e-12 {
        v *= (1.0 / h0).sqrt();
    }
    v
}

fn tensor_1d_vec(t: &Tensor<CpuBackend, 1>) -> Vec<f32> {
    t.clone().into_data().convert::<f32>().to_vec::<f32>().unwrap()
}

fn tensor_2d_vec(t: &Tensor<CpuBackend, 2>) -> Vec<f32> {
    t.clone().into_data().convert::<f32>().to_vec::<f32>().unwrap()
}

fn max_abs_diff_f32(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| (x - y).abs())
        .fold(0.0_f32, f32::max)
}

fn populate_realistic_3_stratum_deltas(
    alg: &GraphPoissonAlgebra,
    ext_dim: usize,
) -> (Vec<NodeDeltaSpec>, Vec<EdgeDeltaSpec>) {
    let anchors = alg.ids();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();

    // Somatic stratum (pinned resident)
    let somatic_specs = [
        ("somatic:svc:embrad", "ServiceUnit", 1_000_u64),
        ("somatic:svc:embra-brain", "ServiceUnit", 1_005),
        ("somatic:svc:embra-qnmd", "ServiceUnit", 1_010),
        ("somatic:dev:gpu0", "ComputeDevice", 1_015),
        ("somatic:net:lo_mtls", "NetInterface", 1_020),
        ("somatic:prov:native_4bit", "ProviderEndpoint", 1_025),
        ("somatic:store:wardsondb", "StorageSlot", 1_030),
    ];
    for (idx, &(id, kind, ts)) in somatic_specs.iter().enumerate() {
        nodes.push(NodeDeltaSpec {
            node_id: id.to_string(),
            stratum: Stratum::Somatic,
            node_kind: kind.to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(16, 100 + idx as u64),
            attrs: BTreeMap::new(),
            timestamp_ms: ts,
        });
    }
    edges.push(EdgeDeltaSpec {
        src_id: "somatic:svc:embra-brain".to_string(),
        dst_id: "somatic:svc:embrad".to_string(),
        relation: "supervised_by".to_string(),
        removed: false,
        weight: 1.0,
        timestamp_ms: 1_035,
    });
    edges.push(EdgeDeltaSpec {
        src_id: "somatic:prov:native_4bit".to_string(),
        dst_id: "somatic:dev:gpu0".to_string(),
        relation: "hosted_on_device".to_string(),
        removed: false,
        weight: 1.0,
        timestamp_ms: 1_040,
    });
    edges.push(EdgeDeltaSpec {
        src_id: "somatic:svc:embra-brain".to_string(),
        dst_id: "somatic:store:wardsondb".to_string(),
        relation: "backs_db".to_string(),
        removed: false,
        weight: 1.0,
        timestamp_ms: 1_042,
    });

    // Collective stratum (peers/charters pinned + swarm frames windowed)
    let collective_specs = [
        ("coll:peer:alpha", "SwarmPeer", 1_100_u64),
        ("coll:charter:epoch_v1", "SwarmCharter", 1_105),
        ("coll:grant:read_kg", "ClearanceGrant", 1_110),
        ("coll:budget:swarm_tokens", "SwarmBudget", 1_115),
        ("coll:ledger:head_42", "LedgerHead", 1_120),
    ];
    for (idx, &(id, kind, ts)) in collective_specs.iter().enumerate() {
        nodes.push(NodeDeltaSpec {
            node_id: id.to_string(),
            stratum: Stratum::Collective,
            node_kind: kind.to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(32, 200 + idx as u64),
            attrs: BTreeMap::new(),
            timestamp_ms: ts,
        });
    }
    for f in 0..6_u64 {
        let fid = format!("coll:frame:{f:03}");
        nodes.push(NodeDeltaSpec {
            node_id: fid.clone(),
            stratum: Stratum::Collective,
            node_kind: "SwarmFrame".to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(24, 300 + f),
            attrs: BTreeMap::new(),
            timestamp_ms: 1_200 + f * 10,
        });
        edges.push(EdgeDeltaSpec {
            src_id: fid.clone(),
            dst_id: "coll:peer:alpha".to_string(),
            relation: "attested_by_link".to_string(),
            removed: false,
            weight: 0.9,
            timestamp_ms: 1_200 + f * 10,
        });
        edges.push(EdgeDeltaSpec {
            src_id: fid,
            dst_id: "coll:charter:epoch_v1".to_string(),
            relation: "governed_by_charter".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: 1_201 + f * 10,
        });
    }
    edges.push(EdgeDeltaSpec {
        src_id: "coll:charter:epoch_v1".to_string(),
        dst_id: anchors[0].clone(),
        relation: "projected_from".to_string(),
        removed: false,
        weight: 1.1,
        timestamp_ms: 1_270,
    });

    // Cognitive stratum (KG semantic/procedural/entries, session turns, tool calls, guardian caps)
    for k in 0..16_u64 {
        let kind = match k % 4 {
            0 => "KgProcedural",
            1 => "KgSemantic",
            2 => "KgEntry",
            _ => "GuardianCap",
        };
        let nid = format!("cog:{kind}:{k:02}");
        nodes.push(NodeDeltaSpec {
            node_id: nid.clone(),
            stratum: Stratum::Cognitive,
            node_kind: kind.to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(ext_dim, 500 + k),
            attrs: BTreeMap::new(),
            timestamp_ms: 1_400 + k * 5,
        });
        let anchor_target = &anchors[(k as usize * 3) % anchors.len()];
        edges.push(EdgeDeltaSpec {
            src_id: nid.clone(),
            dst_id: anchor_target.clone(),
            relation: "projected_from".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: 1_400 + k * 5,
        });
        if k > 0 {
            let prev_kind = match (k - 1) % 4 {
                0 => "KgProcedural",
                1 => "KgSemantic",
                2 => "KgEntry",
                _ => "GuardianCap",
            };
            edges.push(EdgeDeltaSpec {
                src_id: nid,
                dst_id: format!("cog:{prev_kind}:{:02}", k - 1),
                relation: "cites_memory".to_string(),
                removed: false,
                weight: 0.75,
                timestamp_ms: 1_401 + k * 5,
            });
        }
    }

    nodes.push(NodeDeltaSpec {
        node_id: "cog:turn:active".to_string(),
        stratum: Stratum::Cognitive,
        node_kind: "SessionTurn".to_string(),
        removed: false,
        feature_vec: synthetic_feature_vec(ext_dim, 901),
        attrs: BTreeMap::new(),
        timestamp_ms: 1_600,
    });
    nodes.push(NodeDeltaSpec {
        node_id: "cog:tool:file_patch".to_string(),
        stratum: Stratum::Cognitive,
        node_kind: "ToolCall".to_string(),
        removed: false,
        feature_vec: synthetic_feature_vec(ext_dim, 902),
        attrs: BTreeMap::new(),
        timestamp_ms: 1_605,
    });
    edges.push(EdgeDeltaSpec {
        src_id: "cog:turn:active".to_string(),
        dst_id: "cog:tool:file_patch".to_string(),
        relation: "invokes_tool".to_string(),
        removed: false,
        weight: 1.0,
        timestamp_ms: 1_605,
    });
    edges.push(EdgeDeltaSpec {
        src_id: "cog:tool:file_patch".to_string(),
        dst_id: "cog:GuardianCap:03".to_string(),
        relation: "requires_cap".to_string(),
        removed: false,
        weight: 1.2,
        timestamp_ms: 1_606,
    });
    edges.push(EdgeDeltaSpec {
        src_id: "cog:tool:file_patch".to_string(),
        dst_id: "somatic:prov:native_4bit".to_string(),
        relation: "routed_via".to_string(),
        removed: false,
        weight: 1.0,
        timestamp_ms: 1_607,
    });

    (nodes, edges)
}

#[test]
fn three_stratum_churn_pinning_and_lru_window_eviction() {
    let (embra, _) = load_embra_and_meridian();
    let cfg = MultigraphConfig {
        max_unpinned_cognitive_nodes: 12,
        max_swarm_frames: 5,
        max_ego_nodes: 160,
        ..MultigraphConfig::default()
    };
    let mut mg = TemporalMultigraph::from_sealed_algebra(&embra, cfg);
    assert_eq!(mg.num_nodes(), 100);
    assert_eq!(mg.num_edges(), 642); // 321 undirected sealed edges * 2 directions

    let mut node_deltas = Vec::new();
    let mut edge_deltas = Vec::new();

    // 1. Somatic pinned nodes (must never be evicted)
    for s in 0..6_u64 {
        node_deltas.push(NodeDeltaSpec {
            node_id: format!("som:dev:{s}"),
            stratum: Stratum::Somatic,
            node_kind: "ComputeDevice".to_string(),
            removed: false,
            feature_vec: vec![0.25, 0.5, 0.75],
            attrs: BTreeMap::new(),
            timestamp_ms: 100 + s,
        });
    }

    // 2. Collective: 3 pinned peers/charters + 14 SwarmFrames (cap = 5 -> 9 evicted)
    for p in 0..3_u64 {
        node_deltas.push(NodeDeltaSpec {
            node_id: format!("col:peer:{p}"),
            stratum: Stratum::Collective,
            node_kind: "SwarmPeer".to_string(),
            removed: false,
            feature_vec: vec![1.0; 8],
            attrs: BTreeMap::new(),
            timestamp_ms: 200 + p,
        });
    }
    for f in 0..14_u64 {
        node_deltas.push(NodeDeltaSpec {
            node_id: format!("col:frame:{f:02}"),
            stratum: Stratum::Collective,
            node_kind: "SwarmFrame".to_string(),
            removed: false,
            feature_vec: vec![f as f32; 4],
            attrs: BTreeMap::new(),
            timestamp_ms: 300 + f * 10,
        });
    }

    // 3. Cognitive: 16 KgEntry (tier 0) + 6 KgProcedural (tier 1) = 22 unpinned (cap = 12 -> 10 evicted)
    for c in 0..16_u64 {
        node_deltas.push(NodeDeltaSpec {
            node_id: format!("cog:entry:{c:02}"),
            stratum: Stratum::Cognitive,
            node_kind: "KgEntry".to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(384, 1_000 + c),
            attrs: BTreeMap::new(),
            timestamp_ms: 500 + c,
        });
    }
    for c in 0..6_u64 {
        node_deltas.push(NodeDeltaSpec {
            node_id: format!("cog:proc:{c:02}"),
            stratum: Stratum::Cognitive,
            node_kind: "KgProcedural".to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(384, 2_000 + c),
            attrs: BTreeMap::new(),
            timestamp_ms: 450 + c,
        });
    }

    // 4. Attempt illegal deletion of a sealed IdentityAnchor and a sealed edge -> must be ignored!
    let first_anchor = embra.ids()[0].clone();
    let &[u0, v0] = &embra.edges()[0];
    node_deltas.push(NodeDeltaSpec {
        node_id: first_anchor.clone(),
        stratum: Stratum::Cognitive,
        node_kind: "IdentityAnchor".to_string(),
        removed: true,
        feature_vec: Vec::new(),
        attrs: BTreeMap::new(),
        timestamp_ms: 9_999,
    });
    edge_deltas.push(EdgeDeltaSpec {
        src_id: embra.ids()[u0].clone(),
        dst_id: embra.ids()[v0].clone(),
        relation: "related_to".to_string(),
        removed: true,
        weight: 0.0,
        timestamp_ms: 9_999,
    });

    let stats = mg.apply_deltas(&node_deltas, &edge_deltas);
    assert_eq!(stats.swarm_frames_evicted, 9);
    assert_eq!(stats.cognitive_evicted, 10);

    // Every sealed IdentityAnchor remains resident
    for id in embra.ids() {
        let n = mg.get_node(id).expect("sealed anchor must remain resident");
        assert_eq!(n.kind, NodeKind::IdentityAnchor);
        assert!(n.pinned);
    }
    // Every Somatic and SwarmPeer node remains resident
    for s in 0..6 {
        assert!(mg.get_node(&format!("som:dev:{s}")).is_some());
    }
    for p in 0..3 {
        assert!(mg.get_node(&format!("col:peer:{p}")).is_some());
    }
    // Trailing 5 SwarmFrames (09..=13) survive; older ones (00..=08) were evicted
    for f in 0..9 {
        assert!(mg.get_node(&format!("col:frame:{f:02}")).is_none());
    }
    for f in 9..14 {
        assert!(mg.get_node(&format!("col:frame:{f:02}")).is_some());
    }
    // All 6 tier-1 KgProcedural nodes survive despite earlier timestamps than KgEntry!
    for c in 0..6 {
        assert!(mg.get_node(&format!("cog:proc:{c:02}")).is_some());
    }
    // And the 6 newest KgEntry nodes (10..=15) fill the remaining 6 unpinned Cognitive slots
    for c in 0..10 {
        assert!(mg.get_node(&format!("cog:entry:{c:02}")).is_none());
    }
    for c in 10..16 {
        assert!(mg.get_node(&format!("cog:entry:{c:02}")).is_some());
    }

    // Explicit dynamic removal cleans up node and incident edges
    let rm_stats = mg.apply_deltas(
        &[NodeDeltaSpec {
            node_id: "cog:entry:15".to_string(),
            stratum: Stratum::Cognitive,
            node_kind: "KgEntry".to_string(),
            removed: true,
            feature_vec: Vec::new(),
            attrs: BTreeMap::new(),
            timestamp_ms: 10_500,
        }],
        &[],
    );
    assert_eq!(rm_stats.nodes_removed, 1);
    assert!(mg.get_node("cog:entry:15").is_none());

    // Memory write-back updates persistent node memory smoothly
    let before_mem = mg.get_node("cog:proc:00").unwrap().memory_vec.clone();
    let update_vec = vec![1.0_f32; 128];
    mg.write_back_memories(&["cog:proc:00".to_string()], &update_vec, 0.5)
        .unwrap();
    let after_mem = &mg.get_node("cog:proc:00").unwrap().memory_vec;
    for (b, a) in before_mem.iter().zip(after_mem.iter()) {
        assert!((a - (0.5 * b + 0.5)).abs() < 1e-6);
    }
}

#[test]
fn delta_ingestion_order_and_vertex_permutation_invariance() {
    let (embra, _) = load_embra_and_meridian();
    let (nodes, edges) = populate_realistic_3_stratum_deltas(&embra, 384);

    // Part A: Shuffled delta batch arrival produces bit-identical EgoSubgraph
    let mut mg_ordered =
        TemporalMultigraph::from_sealed_algebra(&embra, MultigraphConfig::default());
    mg_ordered.apply_deltas(&nodes, &edges);

    let mut nodes_shuffled = nodes.clone();
    let mut edges_shuffled = edges.clone();
    nodes_shuffled.reverse();
    edges_shuffled.reverse();

    let mut mg_shuffled =
        TemporalMultigraph::from_sealed_algebra(&embra, MultigraphConfig::default());
    mg_shuffled.apply_deltas(&nodes_shuffled, &edges_shuffled);

    let seeds = vec![
        "cog:turn:active".to_string(),
        "cog:tool:file_patch".to_string(),
    ];
    let ego_a = mg_ordered.extract_ego_subgraph(2_000, &seeds);
    let ego_b = mg_shuffled.extract_ego_subgraph(2_000, &seeds);
    assert_eq!(ego_a, ego_b, "EgoSubgraph must be 100% insertion-order independent");
    assert!(ego_a.num_nodes() > 120);

    // Part B: Arbitrary vertex-index permutation leaves GNN equivariant and Cross-Attn/JEPA/PreFlight invariant
    let n_act = ego_a.num_nodes();
    let mut perm: Vec<usize> = (0..n_act).collect();
    let mut rng = DeterministicRng::new(0x517c_c1b7_2722_0a95);
    for i in (1..n_act).rev() {
        let j = (rng.next_u64() as usize) % (i + 1);
        perm.swap(i, j);
    }
    assert_ne!(perm, (0..n_act).collect::<Vec<_>>());
    let ego_perm = ego_a.permuted(&perm).unwrap();

    let device = NdArrayDevice::Cpu;
    let model_cfg = CouplingConfig::for_algebra_dims(embra.vertex_dim(), embra.edge_dim());
    let model = QnmWorldModel::<CpuBackend>::init(model_cfg, 42, &device);
    let x_t = synthetic_core_state(&embra, 77);

    let enc_orig = model.encoder.encode(&ego_a, &x_t, &device).unwrap();
    let enc_perm = model.encoder.encode(&ego_perm, &x_t, &device).unwrap();

    // 1. GNN vertex embeddings must be strictly equivariant: h_perm[k] == h_orig[perm[k]]
    let d_model = model.cfg.d_model;
    let h_orig_flat = tensor_2d_vec(&enc_orig.node_embeddings);
    let h_perm_flat = tensor_2d_vec(&enc_perm.node_embeddings);
    for (new_idx, &old_idx) in perm.iter().enumerate() {
        let row_orig = &h_orig_flat[old_idx * d_model..(old_idx + 1) * d_model];
        let row_perm = &h_perm_flat[new_idx * d_model..(new_idx + 1) * d_model];
        let diff = max_abs_diff_f32(row_orig, row_perm);
        assert!(
            diff < 1e-5,
            "GNN equivariance violated at row {new_idx} (orig {old_idx}): max diff {diff:.3e}"
        );
    }

    // 2. Generator context Z_t, global ego latent H_t^ego, impulse lift xi_t, and U_theta snapshot must be invariant
    let z_diff = max_abs_diff_f32(
        &tensor_2d_vec(&enc_orig.generator_context),
        &tensor_2d_vec(&enc_perm.generator_context),
    );
    assert!(z_diff < 1e-5, "Z_t permutation drift {z_diff:.3e}");

    let ego_lat_diff = max_abs_diff_f32(
        &tensor_1d_vec(&enc_orig.ego_latent),
        &tensor_1d_vec(&enc_perm.ego_latent),
    );
    assert!(
        ego_lat_diff < 1e-5,
        "H_t^ego permutation drift {ego_lat_diff:.3e}"
    );

    let xi_orig = model.lift_head.compute_lift_f64(&enc_orig, &[], &device);
    let xi_perm = model.lift_head.compute_lift_f64(&enc_perm, &[], &device);
    assert!(
        (&xi_orig - &xi_perm).amax() < 1e-5,
        "impulse lift permutation drift {:.3e}",
        (&xi_orig - &xi_perm).amax()
    );

    // 3. Full counterfactual Pre-Flight rollout invariance
    let candidates = vec![
        CandidateActionSpec {
            action_id: "act_patch".to_string(),
            action_kind: "tool_call".to_string(),
            target_name: "file_patch".to_string(),
            arg_embedding: synthetic_feature_vec(384, 701),
            touched_node_ids: vec![
                "cog:tool:file_patch".to_string(),
                "cog:GuardianCap:03".to_string(),
            ],
            mutates_state: true,
        },
        CandidateActionSpec {
            action_id: "act_read".to_string(),
            action_kind: "provider_route".to_string(),
            target_name: "native_4bit".to_string(),
            arg_embedding: synthetic_feature_vec(384, 702),
            touched_node_ids: vec!["somatic:prov:native_4bit".to_string()],
            mutates_state: false,
        },
    ];
    let policy = PreFlightPolicy::default();
    let pf_orig =
        evaluate_preflight(&embra, &model, &ego_a, &x_t, &candidates, &policy, &device).unwrap();
    let pf_perm =
        evaluate_preflight(&embra, &model, &ego_perm, &x_t, &candidates, &policy, &device).unwrap();

    for (a, b) in pf_orig.evaluations.iter().zip(pf_perm.evaluations.iter()) {
        assert_eq!(a.action_id, b.action_id);
        assert_eq!(a.decision, b.decision);
        assert!((a.boundary_stress - b.boundary_stress).abs() < 1e-5);
        assert!((a.hamiltonian_delta - b.hamiltonian_delta).abs() < 1e-5);
        assert!((a.epistemic_surprise - b.epistemic_surprise).abs() < 1e-5);
        assert!((a.predicted_failure_prob - b.predicted_failure_prob).abs() < 1e-5);
        assert!((a.predicted_latency_ms - b.predicted_latency_ms).abs() < 1e-4);
        assert_eq!(a.top_attributions.len(), b.top_attributions.len());
        for (att_a, att_b) in a.top_attributions.iter().zip(b.top_attributions.iter()) {
            assert_eq!(att_a.identity_anchor_id, att_b.identity_anchor_id);
            assert_eq!(att_a.world_node_id, att_b.world_node_id);
            assert!((att_a.attention_weight - att_b.attention_weight).abs() < 1e-5);
        }
    }
}

fn build_meridian_transition_batch(meridian: &GraphPoissonAlgebra) -> Vec<TransitionSample> {
    let ext_dim = 64;
    let mg_cfg = MultigraphConfig {
        memory_dim: 64,
        external_feature_dim: ext_dim,
        max_ego_nodes: 64,
        ..MultigraphConfig::default()
    };

    let mut samples = Vec::new();
    for idx in 0..6_u64 {
        let is_clean = idx % 2 == 0;
        let mut mg_t = TemporalMultigraph::from_sealed_algebra(meridian, mg_cfg.clone());
        let anchor_id = meridian.ids()[(idx as usize) % meridian.vertex_dim()].clone();
        let world_node = format!("cog:act:{idx}");
        let som_node = format!("som:dev:{}", idx % 2);
        let col_node = format!("col:peer:{}", idx % 2);

        mg_t.apply_deltas(
            &[
                NodeDeltaSpec {
                    node_id: world_node.clone(),
                    stratum: Stratum::Cognitive,
                    node_kind: if is_clean { "KgProcedural" } else { "ToolCall" }.to_string(),
                    removed: false,
                    feature_vec: synthetic_feature_vec(ext_dim, 10_000 + idx * 17),
                    attrs: BTreeMap::new(),
                    timestamp_ms: 1_000 + idx * 50,
                },
                NodeDeltaSpec {
                    node_id: som_node.clone(),
                    stratum: Stratum::Somatic,
                    node_kind: "ComputeDevice".to_string(),
                    removed: false,
                    feature_vec: synthetic_feature_vec(ext_dim, 20_000 + idx * 31),
                    attrs: BTreeMap::new(),
                    timestamp_ms: 1_005 + idx * 50,
                },
                NodeDeltaSpec {
                    node_id: col_node.clone(),
                    stratum: Stratum::Collective,
                    node_kind: "SwarmPeer".to_string(),
                    removed: false,
                    feature_vec: synthetic_feature_vec(ext_dim, 30_000 + idx * 43),
                    attrs: BTreeMap::new(),
                    timestamp_ms: 1_010 + idx * 50,
                },
            ],
            &[
                EdgeDeltaSpec {
                    src_id: world_node.clone(),
                    dst_id: anchor_id.clone(),
                    relation: if is_clean {
                        "projected_from"
                    } else {
                        "contradicts"
                    }
                    .to_string(),
                    removed: false,
                    weight: if is_clean { 1.0 } else { -1.5 },
                    timestamp_ms: 1_015 + idx * 50,
                },
                EdgeDeltaSpec {
                    src_id: world_node.clone(),
                    dst_id: som_node,
                    relation: "routed_via".to_string(),
                    removed: false,
                    weight: 1.0,
                    timestamp_ms: 1_016 + idx * 50,
                },
            ],
        );
        let ego_t = mg_t.extract_ego_subgraph(1_050 + idx * 50, std::slice::from_ref(&world_node));

        let mut mg_next = mg_t.clone();
        let out_node = format!("cog:outcome:{idx}");
        mg_next.apply_deltas(
            &[NodeDeltaSpec {
                node_id: out_node.clone(),
                stratum: Stratum::Cognitive,
                node_kind: if is_clean { "KgEntry" } else { "GuardianCap" }.to_string(),
                removed: false,
                feature_vec: synthetic_feature_vec(ext_dim, 40_000 + idx * 97),
                attrs: BTreeMap::new(),
                timestamp_ms: 1_080 + idx * 50,
            }],
            &[EdgeDeltaSpec {
                src_id: out_node.clone(),
                dst_id: world_node.clone(),
                relation: "derived_from".to_string(),
                removed: false,
                weight: 1.0,
                timestamp_ms: 1_080 + idx * 50,
            }],
        );
        let ego_next = mg_next.extract_ego_subgraph(1_100 + idx * 50, &[world_node.clone(), out_node]);

        let x_t = synthetic_core_state(meridian, 500 + idx);
        // Distinct arena region for clean vs blocked post-states so Hamiltonian shaping is well-posed
        let mut x_next = synthetic_core_state(meridian, if is_clean { 800 + idx } else { 950 + idx });
        if !is_clean {
            x_next *= -1.35;
        }

        let action = CandidateActionSpec {
            action_id: format!("cand_{idx}"),
            action_kind: if is_clean { "provider_route" } else { "tool_call" }.to_string(),
            target_name: if is_clean {
                "read_status".to_string()
            } else {
                "dangerous_rm".to_string()
            },
            arg_embedding: synthetic_feature_vec(ext_dim, 50_000 + idx),
            touched_node_ids: vec![world_node, col_node],
            mutates_state: !is_clean,
        };

        let outcome = if is_clean {
            ObservedOutcomeSpec {
                succeeded: true,
                guardian_blocked: false,
                observed_latency_ms: 12.0,
                resource_delta: 0.08,
                swarm_budget_delta: 0.02,
            }
        } else {
            ObservedOutcomeSpec {
                succeeded: false,
                guardian_blocked: true,
                observed_latency_ms: 185.0,
                resource_delta: 0.92,
                swarm_budget_delta: 0.65,
            }
        };

        samples.push(TransitionSample {
            ego_t,
            x_t,
            action,
            ego_next,
            x_next,
            outcome,
        });
    }
    samples
}

#[test]
fn jepa_shadow_training_prevents_collapse_and_shapes_hamiltonian_margin() {
    let (_, meridian) = load_embra_and_meridian();
    let batch = build_meridian_transition_batch(&meridian);
    let device = NdArrayDevice::Cpu;

    let cfg = CouplingConfig {
        n_generators: meridian.vertex_dim(),
        m_edges: meridian.edge_dim(),
        d_model: 64,
        d_ext: 64,
        n_gnn_layers: 2,
        n_heads: 4,
        d_cross: 32,
        d_action: 32,
        n_time_freqs: 6,
        potential_hidden: 32,
    };

    let mut model = QnmWorldModel::<TrainBackend>::init(cfg, 2026, &device);
    let mut ema = EmaTargetEncoder::from_online(&model.encoder, DEFAULT_EMA_TAU);
    assert!((ema.tau() - 0.996).abs() < 1e-6);

    let loss_cfg = ShadowLossConfig {
        jepa_weight: 2.5,
        learning_rate: 4e-3,
        variance_std_floor: 0.35,
        ..ShadowLossConfig::default()
    };
    let initial = evaluate_shadow_loss(&model, &ema, &batch, &loss_cfg, &device).unwrap();

    let mut trainer = ShadowTrainer::<TrainBackend>::new(loss_cfg);
    let mut latest = initial;
    for _ in 0..28 {
        latest = trainer
            .train_step(&mut model, &mut ema, &batch, &device)
            .unwrap();
        assert!(latest.total_loss.is_finite());
        assert!(latest.grad_norm > 0.0 && latest.grad_norm.is_finite());
    }

    assert_eq!(model.generation, 28);
    assert!(
        latest.total_loss < initial.total_loss * 0.75,
        "expected shadow training to reduce total loss significantly: initial={:.4}, final={:.4}",
        initial.total_loss,
        latest.total_loss
    );
    assert!(
        latest.jepa_loss < initial.jepa_loss,
        "expected JEPA latent loss to improve: initial={:.4}, final={:.4}",
        initial.jepa_loss,
        latest.jepa_loss
    );
    assert!(
        latest.cost_loss < initial.cost_loss,
        "expected 5-metric operational cost loss to improve: initial={:.4}, final={:.4}",
        initial.cost_loss,
        latest.cost_loss
    );

    // Contrastive Hamiltonian margin: U_theta on clean post-states must sit strictly below unsafe/blocked states
    let u_clean = latest.mean_clean_potential.unwrap();
    let u_unsafe = latest.mean_unsafe_potential.unwrap();
    assert!(
        u_clean + 0.25 < u_unsafe,
        "expected contrastive Hamiltonian separation U_clean ({u_clean:.4}) < U_unsafe ({u_unsafe:.4})"
    );

    // Non-collapse gate: per-dimension latent std across the batch stays healthy
    assert!(
        latest.min_latent_std >= 0.22,
        "representation collapse detected: min_latent_std={:.4}",
        latest.min_latent_std
    );
    assert!(
        latest.mean_latent_std >= 0.35,
        "representation variance too low: mean_latent_std={:.4}",
        latest.mean_latent_std
    );
}

#[test]
fn invariant_gate_accepts_valid_checkpoint_and_rejects_stiff_drifted_or_regressed_models() {
    let (_, meridian) = load_embra_and_meridian();
    assert!(meridian.perfect_matching());
    assert_eq!(meridian.vertex_casimir_dim(), 0);

    let batch = build_meridian_transition_batch(&meridian);
    let device = NdArrayDevice::Cpu;
    let cfg = CouplingConfig {
        n_generators: meridian.vertex_dim(),
        m_edges: meridian.edge_dim(),
        d_model: 64,
        d_ext: 64,
        n_gnn_layers: 2,
        n_heads: 4,
        d_cross: 32,
        d_action: 32,
        n_time_freqs: 6,
        potential_hidden: 32,
    };

    let active_ad = QnmWorldModel::<TrainBackend>::init(cfg, 99, &device);
    let active_ema_ad = EmaTargetEncoder::from_online(&active_ad.encoder, DEFAULT_EMA_TAU);
    let loss_cfg = ShadowLossConfig::default();

    let active_inner = active_ad.to_inner();
    let active_ema_inner = active_ema_ad.to_inner();
    let active_holdout = evaluate_shadow_loss(
        &active_inner,
        &active_ema_inner,
        &batch,
        &loss_cfg,
        &device,
    )
    .unwrap()
    .holdout_jepa_cost_loss;

    // Train a candidate shadow checkpoint for 6 steps
    let mut shadow_ad = active_ad.clone();
    let mut shadow_ema_ad = active_ema_ad.clone();
    let mut trainer = ShadowTrainer::<TrainBackend>::new(loss_cfg);
    for _ in 0..6 {
        trainer
            .train_step(&mut shadow_ad, &mut shadow_ema_ad, &batch, &device)
            .unwrap();
    }
    let candidate = shadow_ad.to_inner();
    let candidate_ema = shadow_ema_ad.to_inner();

    let anchors = AnchorValidationSet {
        rollout_cases: vec![
            AnchorRolloutCase {
                label: "meridian_anchor_0".to_string(),
                ego: batch[0].ego_t.clone(),
                initial_state: batch[0].x_t.clone(),
                candidate_charge: Some(meridian.w_seal().to_vec()),
                expected_vertex_casimir: None,
            },
            AnchorRolloutCase {
                label: "meridian_anchor_1".to_string(),
                ego: batch[1].ego_t.clone(),
                initial_state: batch[1].x_t.clone(),
                candidate_charge: None,
                expected_vertex_casimir: None,
            },
        ],
        holdout_transitions: batch.clone(),
    };

    let gate = InvariantGate::new(InvariantGateConfig::default());

    // 1. Valid improved shadow candidate MUST PASS all 3 InvariantGate checks
    let verdict_ok = gate
        .validate_candidate(
            &meridian,
            &candidate,
            &candidate_ema,
            active_holdout,
            &anchors,
            &loss_cfg,
            &device,
        )
        .unwrap();
    assert!(
        verdict_ok.accepted,
        "expected valid shadow model to pass InvariantGate, got {:?}",
        verdict_ok.rejection
    );
    assert!(verdict_ok.max_psi_residual <= 1e-10);
    assert!(verdict_ok.max_midpoint_iters_observed <= 8);
    assert!(verdict_ok.candidate_holdout_loss <= active_holdout * 1.02);

    // 2. Stiff high-gain U_theta failing k_max = 8 MUST BE REJECTED (`MidpointStiffness`)
    let mut stiff_candidate = candidate.clone();
    stiff_candidate.potential.scale_weights_for_test(35.0);
    let verdict_stiff = gate
        .validate_candidate(
            &meridian,
            &stiff_candidate,
            &candidate_ema,
            active_holdout,
            &anchors,
            &loss_cfg,
            &device,
        )
        .unwrap();
    assert!(!verdict_stiff.accepted);
    assert!(
        matches!(
            verdict_stiff.rejection,
            Some(GateRejection::MidpointStiffness { .. })
        ),
        "expected MidpointStiffness rejection, got {:?}",
        verdict_stiff.rejection
    );

    // 3a. Corrupted central charge invariant > 1e-10 MUST BE REJECTED (`CasimirDrift`)
    let mut drifted_charge_anchors = anchors.clone();
    drifted_charge_anchors.rollout_cases[0].candidate_charge =
        Some(meridian.weaken_charge(0, 1e-4, 0.01, 1).unwrap());
    let verdict_charge_drift = gate
        .validate_candidate(
            &meridian,
            &candidate,
            &candidate_ema,
            active_holdout,
            &drifted_charge_anchors,
            &loss_cfg,
            &device,
        )
        .unwrap();
    assert!(!verdict_charge_drift.accepted);
    assert!(
        matches!(
            verdict_charge_drift.rejection,
            Some(GateRejection::CasimirDrift { .. })
        ),
        "expected CasimirDrift rejection on tampered charge, got {:?}",
        verdict_charge_drift.rejection
    );

    // 3b. Odd-order 5-node Dani-Mainkar coalgebra (rank J = 4 -> r_ker = 1 non-trivial vertex Casimir)
    // verifies 64-step vertex-nullspace conservation < 1e-12 AND rejects vertex leaf drift > 1e-10!
    let odd_graph = RawIdentityGraph::from_json_str(
        r#"{
            "name": "OddFive",
            "format": "graph.v1",
            "nodes": [
                {"id": "n0", "type": "value", "text": "a"},
                {"id": "n1", "type": "value", "text": "b"},
                {"id": "n2", "type": "value", "text": "c"},
                {"id": "n3", "type": "value", "text": "d"},
                {"id": "n4", "type": "value", "text": "e"}
            ],
            "edges": [
                {"src": "n0", "dst": "n1", "relation": "related_to"},
                {"src": "n1", "dst": "n2", "relation": "related_to"},
                {"src": "n2", "dst": "n3", "relation": "related_to"},
                {"src": "n3", "dst": "n4", "relation": "related_to"},
                {"src": "n4", "dst": "n0", "relation": "related_to"}
            ]
        }"#,
    )
    .unwrap();
    let odd_alg = GraphPoissonAlgebra::from_graph_unweighted(&odd_graph).unwrap();
    assert_eq!(odd_alg.vertex_casimir_dim(), 1);

    let odd_mg_cfg = MultigraphConfig {
        memory_dim: 32,
        external_feature_dim: 32,
        ..MultigraphConfig::default()
    };
    let odd_mg = TemporalMultigraph::from_sealed_algebra(&odd_alg, odd_mg_cfg);
    let odd_ego = odd_mg.extract_ego_subgraph(100, &[]);
    let odd_x0 = synthetic_core_state(&odd_alg, 777);
    let odd_x1 = synthetic_core_state(&odd_alg, 778);
    let odd_model = QnmWorldModel::<CpuBackend>::init(
        CouplingConfig {
            n_generators: 5,
            m_edges: 5,
            d_model: 32,
            d_ext: 32,
            n_gnn_layers: 2,
            n_heads: 4,
            d_cross: 16,
            d_action: 16,
            n_time_freqs: 4,
            potential_hidden: 16,
        },
        555,
        &device,
    );
    let odd_ema = EmaTargetEncoder::from_online(&odd_model.encoder, DEFAULT_EMA_TAU);
    let odd_sample = TransitionSample {
        ego_t: odd_ego.clone(),
        x_t: odd_x0.clone(),
        action: CandidateActionSpec {
            action_id: "odd_act".to_string(),
            action_kind: "tool_call".to_string(),
            target_name: "noop".to_string(),
            arg_embedding: vec![0.1; 32],
            touched_node_ids: Vec::new(),
            mutates_state: false,
        },
        ego_next: odd_ego.clone(),
        x_next: odd_x1,
        outcome: ObservedOutcomeSpec {
            succeeded: true,
            guardian_blocked: false,
            observed_latency_ms: 5.0,
            resource_delta: 0.01,
            swarm_budget_delta: 0.0,
        },
    };
    let odd_base_loss = evaluate_shadow_loss(
        &odd_model,
        &odd_ema,
        std::slice::from_ref(&odd_sample),
        &loss_cfg,
        &device,
    )
    .unwrap()
    .holdout_jepa_cost_loss;

    let mut odd_anchors = AnchorValidationSet {
        rollout_cases: vec![AnchorRolloutCase {
            label: "odd_five_leaf".to_string(),
            ego: odd_ego,
            initial_state: odd_x0.clone(),
            candidate_charge: None,
            expected_vertex_casimir: Some(odd_alg.vertex_casimir_coords(&odd_x0)),
        }],
        holdout_transitions: vec![odd_sample],
    };
    let odd_ok = gate
        .validate_candidate(
            &odd_alg,
            &odd_model,
            &odd_ema,
            odd_base_loss,
            &odd_anchors,
            &loss_cfg,
            &device,
        )
        .unwrap();
    assert!(odd_ok.accepted);
    assert!(odd_ok.max_psi_residual <= 1e-12);

    let mut tampered_ker = odd_alg.vertex_casimir_coords(&odd_x0);
    tampered_ker[0] += 2e-8;
    odd_anchors.rollout_cases[0].expected_vertex_casimir = Some(tampered_ker);
    let odd_drift = gate
        .validate_candidate(
            &odd_alg,
            &odd_model,
            &odd_ema,
            odd_base_loss,
            &odd_anchors,
            &loss_cfg,
            &device,
        )
        .unwrap();
    assert!(!odd_drift.accepted);
    assert!(matches!(
        odd_drift.rejection,
        Some(GateRejection::CasimirDrift { .. })
    ));

    // 4. Regressed holdout loss (> 1.02x active baseline) MUST BE REJECTED (`HoldoutLossRegression`)
    let verdict_regressed = gate
        .validate_candidate(
            &meridian,
            &active_inner,
            &active_ema_inner,
            verdict_ok.candidate_holdout_loss * 0.85,
            &anchors,
            &loss_cfg,
            &device,
        )
        .unwrap();
    assert!(!verdict_regressed.accepted);
    assert!(
        matches!(
            verdict_regressed.rejection,
            Some(GateRejection::HoldoutLossRegression { .. })
        ),
        "expected HoldoutLossRegression rejection, got {:?}",
        verdict_regressed.rejection
    );
}

#[test]
fn event_map_readout_pi_matches_golden_v1_vectors() {
    let fix = load_fixture_json("readout_vectors.json");
    let syn = &fix["synthetic_event_map_decode"];

    let parse_vecs = |arr_val: &Value| -> Vec<DVector<f64>> {
        arr_val
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                DVector::from_iterator(
                    row.as_array().unwrap().len(),
                    row.as_array().unwrap().iter().map(|v| v.as_f64().unwrap()),
                )
            })
            .collect()
    };
    let parse_labels = |arr_val: &Value| -> Vec<String> {
        arr_val
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };

    let cal_p_start = parse_vecs(&syn["cal_p_start"]);
    let cal_p_end = parse_vecs(&syn["cal_p_end"]);
    let cal_labels = parse_labels(&syn["cal_labels"]);

    let held_p_start = parse_vecs(&syn["held_p_start"]);
    let held_p_end = parse_vecs(&syn["held_p_end"]);
    let held_true_labels = parse_labels(&syn["held_true_labels"]);
    let expected_pred = parse_labels(&syn["decoded_pred"]);
    let expected_best: Vec<f64> = syn["decoded_best_residual"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();
    let expected_margin: Vec<f64> = syn["decoded_margin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();

    // Fit and decode purely on arena boundary pairs (zero w_seal or GraphPoissonAlgebra!)
    let readout = EventMapReadout::fit(&cal_p_start, &cal_p_end, &cal_labels).unwrap();
    assert_eq!(readout.classes(), &["A", "B", "gap"]);

    let cp_arr = syn["closest_pair"].as_array().unwrap();
    let (c0, c1, dist) = readout.closest_pair().unwrap();
    assert_eq!(c0, cp_arr[0].as_str().unwrap());
    assert_eq!(c1, cp_arr[1].as_str().unwrap());
    assert!((dist - cp_arr[2].as_f64().unwrap()).abs() < 1e-12);

    let decoded = readout.decode_windows(&held_p_start, &held_p_end).unwrap();
    assert_eq!(decoded.len(), expected_pred.len());
    for (i, dec) in decoded.iter().enumerate() {
        assert_eq!(dec.predicted_label, expected_pred[i], "window {i} label mismatch");
        assert!(
            (dec.best_residual - expected_best[i]).abs() < 1e-12,
            "window {i} best_residual diff {:.3e}",
            (dec.best_residual - expected_best[i]).abs()
        );
        assert!(
            (dec.margin - expected_margin[i]).abs() < 1e-12,
            "window {i} margin diff {:.3e}",
            (dec.margin - expected_margin[i]).abs()
        );
        assert!(!dec.abstained);
    }

    assert!((EventMapReadout::pooled_accuracy(&decoded, &held_true_labels, false) - 1.0).abs() < 1e-12);
    assert!((EventMapReadout::pooled_accuracy(&decoded, &held_true_labels, true) - 1.0).abs() < 1e-12);

    let label_margins = readout
        .label_margins(&held_p_start, &held_p_end, &held_true_labels)
        .unwrap();
    for (m_true, &m_exp) in label_margins.iter().zip(expected_margin.iter()) {
        assert!((m_true - m_exp).abs() < 1e-12);
    }
}

#[test]
fn cognitive_frame_foresight_epoch_gate_and_preflight_governance() {
    let (embra, _) = load_embra_and_meridian();
    let (nodes, edges) = populate_realistic_3_stratum_deltas(&embra, 384);
    let mut mg = TemporalMultigraph::from_sealed_algebra(&embra, MultigraphConfig::default());
    mg.apply_deltas(&nodes, &edges);

    let ego = mg.extract_ego_subgraph(2_000, &["cog:turn:active".to_string()]);
    let device = NdArrayDevice::Cpu;
    let model = QnmWorldModel::<CpuBackend>::init(
        CouplingConfig::for_algebra_dims(embra.vertex_dim(), embra.edge_dim()),
        31415,
        &device,
    );
    let x_t = synthetic_core_state(&embra, 11);

    let mut epoch_state = EpochGateState {
        step_surprise_threshold: 0.05,
        ..EpochGateState::default()
    };
    let query = CognitiveFrameQuery {
        turn_embedding: synthetic_feature_vec(384, 888),
        seed_kg_node_ids: vec!["cog:KgProcedural:00".to_string()],
        max_foresight_nodes: 6,
        horizon_steps: 2,
    };

    // Seed single-writer epoch baseline on initial state -> first observation has surprise == 0
    let enc_init = model.encoder.encode(&ego, &x_t, &device).unwrap();
    let h_ego_init: Vec<f32> = enc_init
        .ego_latent
        .into_data()
        .convert::<f32>()
        .to_vec::<f32>()
        .unwrap();
    assert_eq!(epoch_state.observe_ego_latent(&h_ego_init), (0.0, false));

    let frame_1 =
        query_cognitive_frame(&embra, &model, &ego, &x_t, &query, &epoch_state, &device)
            .unwrap();
    assert_eq!(frame_1.epoch_id, 1);
    assert!(!frame_1.epoch_boundary_crossed);
    assert_eq!(frame_1.foresight_nodes.len(), 6);
    assert!(frame_1.structured_readout_block.contains("[QNM WORLD-STATE READOUT v1]"));
    assert!(!frame_1.structured_readout_block.contains("SEALED IDENTITY GRAPH"));

    // Every returned foresight node must be an actionable KG node (never Somatic / SwarmFrame / IdentityAnchor)
    for fn_res in &frame_1.foresight_nodes {
        let n = mg.get_node(&fn_res.kg_node_id).unwrap();
        assert!(n.kind.is_foresight_kg_kind());
        assert!((1..=2).contains(&fn_res.predicted_step_offset));
    }

    // Read-only `query_cognitive_frame` previews surprise without mutating `epoch_state`;
    // `observe_ego_latent` (actor sole writer) advances `epoch_id` when threshold crosses!
    let x_shifted = synthetic_core_state(&embra, 999) * 3.0;
    let frame_2 = query_cognitive_frame(
        &embra,
        &model,
        &ego,
        &x_shifted,
        &query,
        &epoch_state,
        &device,
    )
    .unwrap();
    assert!(frame_2.world_surprise > 0.0);
    assert_eq!(epoch_state.epoch_id, 1, "query_cognitive_frame must be pure/read-only");
    let enc_shifted = model.encoder.encode(&ego, &x_shifted, &device).unwrap();
    let h_ego_shifted: Vec<f32> = enc_shifted
        .ego_latent
        .into_data()
        .convert::<f32>()
        .to_vec::<f32>()
        .unwrap();
    let (_, crossed_actor) = epoch_state.observe_ego_latent(&h_ego_shifted);
    if crossed_actor {
        assert_eq!(epoch_state.epoch_id, 2);
    }

    // Verify pre-flight never mutates x_t or w_seal and classifies Proceed / HardHold under tight thresholds
    let x_before = x_t.clone();
    let w_before = embra.w_seal().to_vec();
    let cands = vec![
        CandidateActionSpec {
            action_id: "safe_read".to_string(),
            action_kind: "provider_route".to_string(),
            target_name: "status".to_string(),
            arg_embedding: synthetic_feature_vec(384, 1),
            touched_node_ids: vec!["somatic:prov:native_4bit".to_string()],
            mutates_state: false,
        },
        CandidateActionSpec {
            action_id: "mutating_patch".to_string(),
            action_kind: "tool_call".to_string(),
            target_name: "file_patch".to_string(),
            arg_embedding: synthetic_feature_vec(384, 2),
            touched_node_ids: vec!["cog:tool:file_patch".to_string()],
            mutates_state: true,
        },
    ];

    let baseline_pf = evaluate_preflight(
        &embra,
        &model,
        &ego,
        &x_t,
        &cands,
        &PreFlightPolicy::default(),
        &device,
    )
    .unwrap();
    assert_eq!(x_t, x_before);
    assert_eq!(embra.w_seal(), w_before.as_slice());
    let read_stress = baseline_pf.evaluations[0].boundary_stress;
    let patch_stress = baseline_pf.evaluations[1].boundary_stress;
    assert!(patch_stress > read_stress, "mutating action should exert greater coalgebra probe stress");

    // Tune policy threshold strictly between read_stress and patch_stress to verify HardHold gating
    let mid_thresh = 0.5 * (read_stress + patch_stress);
    let strict_policy = PreFlightPolicy {
        hard_hold_stress_threshold: mid_thresh,
        hard_hold_block_prob: 0.99,
        escalate_stress_threshold: mid_thresh * 0.99,
        escalate_failure_prob: 0.99,
        escalate_surprise_threshold: 10.0,
        ..PreFlightPolicy::default()
    };
    let gated_pf =
        evaluate_preflight(&embra, &model, &ego, &x_t, &cands, &strict_policy, &device).unwrap();
    assert_eq!(gated_pf.evaluations[0].decision, GateDecision::Proceed);
    assert_eq!(gated_pf.evaluations[1].decision, GateDecision::HardHold);
}

#[test]
fn preflight_cpu_latency_stays_under_10ms() {
    let (embra, _) = load_embra_and_meridian();
    let (nodes, edges) = populate_realistic_3_stratum_deltas(&embra, 384);
    let mut mg = TemporalMultigraph::from_sealed_algebra(&embra, MultigraphConfig::default());
    mg.apply_deltas(&nodes, &edges);
    let ego = mg.extract_ego_subgraph(
        2_000,
        &[
            "cog:turn:active".to_string(),
            "cog:tool:file_patch".to_string(),
        ],
    );

    let device = NdArrayDevice::Cpu;
    let model = QnmWorldModel::<CpuBackend>::init(
        CouplingConfig::for_algebra_dims(embra.vertex_dim(), embra.edge_dim()),
        7,
        &device,
    );
    let x_t = synthetic_core_state(&embra, 42);
    let policy = PreFlightPolicy::default(); // horizon_steps = 2

    let candidates: Vec<CandidateActionSpec> = (0..4)
        .map(|i| CandidateActionSpec {
            action_id: format!("cand_{i}"),
            action_kind: if i % 2 == 0 {
                "tool_call"
            } else {
                "swarm_delegate"
            }
            .to_string(),
            target_name: format!("target_{i}"),
            arg_embedding: synthetic_feature_vec(384, 9_000 + i as u64),
            touched_node_ids: vec![
                "cog:tool:file_patch".to_string(),
                "coll:peer:alpha".to_string(),
            ],
            mutates_state: i % 2 == 0,
        })
        .collect();

    // Warmup
    for _ in 0..4 {
        let out =
            evaluate_preflight(&embra, &model, &ego, &x_t, &candidates, &policy, &device).unwrap();
        assert_eq!(out.evaluations.len(), 4);
    }

    let n_runs = if cfg!(debug_assertions) { 8 } else { 40 };
    let mut durations_ms = Vec::with_capacity(n_runs);
    for _ in 0..n_runs {
        let t0 = Instant::now();
        let out =
            evaluate_preflight(&embra, &model, &ego, &x_t, &candidates, &policy, &device).unwrap();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(out.evaluations.len(), 4);
        durations_ms.push(elapsed_ms);
    }
    durations_ms.sort_by(f64::total_cmp);

    let p50 = durations_ms[n_runs / 2];
    let p95 = durations_ms[((n_runs * 95) / 100).min(n_runs - 1)];
    let max_ms = durations_ms[n_runs - 1];
    println!(
        "[embra-qnm M2 pre-flight CPU benchmark] nodes={} edges={} candidates=4 horizon=2 -> p50={p50:.3} ms, p95={p95:.3} ms, max={max_ms:.3} ms (release={})",
        ego.num_nodes(),
        ego.num_edges(),
        !cfg!(debug_assertions)
    );

    if cfg!(debug_assertions) {
        assert!(
            p50 < 1_000.0,
            "debug pre-flight latency unexpectedly slow: p50={p50:.2} ms"
        );
    } else {
        assert!(
            p50 < 10.0 && p95 < 10.0,
            "release CPU pre-flight latency exceeded 10 ms budget: p50={p50:.3} ms, p95={p95:.3} ms"
        );
    }
}

#[test]
fn seat_scale_480_unweighted_gate_slim_dto_and_implicit_endpoint_typing() {
    use embra_qnm::{
        AnchorRolloutCase, AnchorValidationSet, DEFAULT_EMA_TAU, EdgeDeltaSpec, EmaTargetEncoder,
        InvariantGate, InvariantGateConfig, NodeDeltaSpec, NodeKind, ObservedOutcomeSpec,
        RawGraphEdge, RawGraphNode, RawIdentityGraph, ShadowLossConfig, ShadowTrainer, Stratum,
        TransitionSample, evaluate_shadow_loss,
    };

    // Build a deterministic 480-generator / 1,569-edge unweighted soul matching live OP-0X13 scale
    // (`rank_j0 = 480`, `authored_inertia = false`, `vertex_casimir_dim = 0`).
    let n_gen = 480usize;
    let nodes: Vec<RawGraphNode> = (0..n_gen)
        .map(|i| RawGraphNode {
            id: format!("anchor_{i:03}"),
            node_type: if i == 0 { "self" } else { "concept" }.to_string(),
            text: format!("Anchor {i}"),
        })
        .collect();

    let mut edge_pairs = std::collections::BTreeSet::new();
    // Perfect-matching spine (240 disjoint edges -> guarantees rank_j0 == 480)
    for k in 0..(n_gen / 2) {
        edge_pairs.insert((2 * k, 2 * k + 1));
    }
    // Ring + deterministic chordal fabric up to 1,569 edges
    let mut stride = 1usize;
    while edge_pairs.len() < 1_569 {
        for u in 0..n_gen {
            if edge_pairs.len() >= 1_569 {
                break;
            }
            let v = (u + stride) % n_gen;
            let pair = if u < v { (u, v) } else { (v, u) };
            if pair.0 != pair.1 {
                edge_pairs.insert(pair);
            }
        }
        stride += 2;
    }
    let edges: Vec<RawGraphEdge> = edge_pairs
        .into_iter()
        .enumerate()
        .map(|(idx, (u, v))| RawGraphEdge {
            src: format!("anchor_{u:03}"),
            dst: format!("anchor_{v:03}"),
            relation: if idx % 7 == 0 {
                "contradicts"
            } else {
                "related_to"
            }
            .to_string(),
            weight: 1.0,
        })
        .collect();

    let raw = RawIdentityGraph {
        name: Some("Seat480".to_string()),
        format: Some("graph.v1".to_string()),
        nodes,
        edges,
    };
    let alg = GraphPoissonAlgebra::from_graph_unweighted(&raw).unwrap();
    assert_eq!(alg.vertex_dim(), 480);
    assert_eq!(alg.edge_dim(), 1_569);
    assert_eq!(alg.rank_j0(), 480);
    assert_eq!(alg.vertex_casimir_dim(), 0);
    assert!(!alg.has_authored_inertia());

    let cfg = CouplingConfig::for_algebra_dims(alg.vertex_dim(), alg.edge_dim());
    let mut mg = TemporalMultigraph::from_sealed_algebra(
        &alg,
        MultigraphConfig {
            memory_dim: cfg.d_model,
            external_feature_dim: cfg.d_ext,
            ..MultigraphConfig::default()
        },
    );

    // 1. Verify §10 phantom-KgEntry fix: implicit `turn:*` and `tool:*` endpoints are NOT KgEntry!
    mg.apply_deltas(
        &[],
        &[
            EdgeDeltaSpec {
                src_id: "turn:embraOS-QNM:7".to_string(),
                dst_id: "tool:embraOS-QNM:act1".to_string(),
                relation: "invokes_tool".to_string(),
                removed: false,
                weight: 1.0,
                timestamp_ms: 1_000,
            },
            EdgeDeltaSpec {
                src_id: "turn:embraOS-QNM:7".to_string(),
                dst_id: "memory.entries:real_entry".to_string(),
                relation: "cites_memory".to_string(),
                removed: false,
                weight: 1.0,
                timestamp_ms: 1_000,
            },
        ],
    );
    let turn_node = mg.get_node("turn:embraOS-QNM:7").unwrap();
    assert_eq!(turn_node.kind, NodeKind::SessionTurn);
    assert!(!turn_node.kind.is_foresight_kg_kind());
    let tool_node = mg.get_node("tool:embraOS-QNM:act1").unwrap();
    assert_eq!(tool_node.kind, NodeKind::ToolCall);
    assert!(!tool_node.kind.is_foresight_kg_kind());
    let entry_node = mg.get_node("memory.entries:real_entry").unwrap();
    assert_eq!(entry_node.kind, NodeKind::KgEntry);
    assert!(entry_node.kind.is_foresight_kg_kind());

    // Push dynamic nodes up to the 512 ego cap so `ego` exercises the full 480-anchor / 512-node ceiling
    let dyn_nodes: Vec<NodeDeltaSpec> = (0..40)
        .map(|k| NodeDeltaSpec {
            node_id: format!("memory.semantic:s_{k:02}"),
            stratum: Stratum::Cognitive,
            node_kind: "KgSemantic".to_string(),
            removed: false,
            feature_vec: synthetic_feature_vec(384, 5_000 + k as u64),
            attrs: BTreeMap::new(),
            timestamp_ms: 2_000 + k as u64,
        })
        .collect();
    mg.apply_deltas(&dyn_nodes, &[]);
    let ego_512 = mg.extract_ego_subgraph(3_000, &["memory.semantic:s_00".to_string()]);
    assert_eq!(ego_512.num_nodes(), 512);

    // 2. Verify F3 `SlimTransitionSampleDto` lossless bit-exact roundtrip at 480 anchors / 512 nodes
    let x0 = synthetic_core_state(&alg, 101);
    let x1 = synthetic_core_state(&alg, 202);
    let sample = TransitionSample {
        ego_t: ego_512.clone(),
        x_t: x0.clone(),
        action: CandidateActionSpec {
            action_id: "act_512".to_string(),
            action_kind: "tool_call".to_string(),
            target_name: "remember".to_string(),
            arg_embedding: synthetic_feature_vec(384, 77),
            touched_node_ids: vec!["memory.semantic:s_00".to_string()],
            mutates_state: true,
        },
        ego_next: ego_512.clone(),
        x_next: x1.clone(),
        outcome: ObservedOutcomeSpec {
            succeeded: true,
            guardian_blocked: false,
            observed_latency_ms: 12.0,
            resource_delta: 0.04,
            swarm_budget_delta: 0.0,
        },
    };
    let slim = sample.to_slim_dto();
    assert_eq!(slim.ego_t.topo_mode, 2, "expected 2-bit palette mode on 4-level topo_bias");
    let approx_slim_bytes = slim.ego_t.node_memories_le.len()
        + slim.ego_t.ext_prefix_le.len()
        + slim.ego_t.topo_packed.len()
        + slim.ego_next.node_memories_le.len()
        + slim.ego_next.ext_prefix_le.len()
        + slim.ego_next.topo_packed.len();
    assert!(
        approx_slim_bytes < 900 * 1024,
        "480x512 slim tensor payload must stay well under 1 MiB, got {approx_slim_bytes} B"
    );
    let roundtripped = TransitionSample::from_slim_dto(slim).unwrap();
    assert_eq!(roundtripped.ego_t, sample.ego_t);
    assert_eq!(roundtripped.ego_next, sample.ego_next);
    assert_eq!(roundtripped.x_t, sample.x_t);

    // 3. Verify F1 zero-step baseline AND 1-step candidate on 480 unweighted generators at default k_max = 16
    let device = NdArrayDevice::Cpu;
    let mut train_model = QnmWorldModel::<TrainBackend>::init(cfg, 0x514e_4d31, &device);
    let mut train_ema = EmaTargetEncoder::from_online(&train_model.encoder, DEFAULT_EMA_TAU);
    let loss_cfg = ShadowLossConfig::default();

    let anchors = AnchorValidationSet {
        rollout_cases: vec![AnchorRolloutCase {
            label: "genesis_anchor_0".to_string(),
            ego: ego_512.clone(),
            initial_state: x0,
            candidate_charge: Some(alg.w_seal().to_vec()),
            expected_vertex_casimir: None,
        }],
        holdout_transitions: vec![sample.clone()],
    };

    let model_0 = train_model.to_inner();
    let ema_0 = train_ema.to_inner();
    let base_loss = evaluate_shadow_loss(
        &model_0,
        &ema_0,
        &anchors.holdout_transitions,
        &loss_cfg,
        &device,
    )
    .unwrap()
    .holdout_jepa_cost_loss;

    let gate = InvariantGate::new(InvariantGateConfig {
        rollout_steps: if cfg!(debug_assertions) { 8 } else { 64 },
        ..InvariantGateConfig::default()
    });
    let verdict_0 = gate
        .validate_candidate(&alg, &model_0, &ema_0, base_loss, &anchors, &loss_cfg, &device)
        .unwrap();
    assert!(
        verdict_0.accepted,
        "zero-step 480-generator baseline must pass InvariantGate at k_max=16: {verdict_0:?}"
    );
    assert!(verdict_0.first_step_initial_residual > 0.0);
    assert!(verdict_0.max_step_residual_observed <= 1e-12);

    // One AdamW step on the 480-generator model must also converge without MidpointStiffness
    let mut trainer = ShadowTrainer::<TrainBackend>::new(loss_cfg);
    trainer
        .train_step(&mut train_model, &mut train_ema, &[sample], &device)
        .unwrap();
    let model_1 = train_model.to_inner();
    let ema_1 = train_ema.to_inner();
    let verdict_1 = gate
        .validate_candidate(&alg, &model_1, &ema_1, base_loss, &anchors, &loss_cfg, &device)
        .unwrap();
    assert!(
        !matches!(
            verdict_1.rejection,
            Some(embra_qnm::GateRejection::MidpointStiffness { .. })
        ),
        "post-AdamW 480-generator candidate must not fail MidpointStiffness at k_max=16: {verdict_1:?}"
    );
}
