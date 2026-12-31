//! M1 Golden Parity, Schema Validation, Leaf Projection, Boundary Stress, and 10,000-Step
//! Invariant Conservation Integration Suite for `embra-qnm`.

use std::path::{Path, PathBuf};

use embra_qnm::{
    CoalgebraForceProbe, EffectiveHamiltonian, FrozenMlpPotential, GraphPoissonAlgebra,
    Hamiltonian, LiePoissonManifold, MidpointConfig, MidpointIntegrator, QnmError,
    QuadraticSymbolHamiltonian, RawIdentityGraph, So3Algebra, StructureConstantAlgebra,
    WeightTable, boundary_stress_coalgebra, boundary_stress_manifold,
    project_coalgebra_vertex_leaf, project_manifold_leaf,
};
use nalgebra::{DMatrix, DVector};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PARITY_TOL: f64 = 1e-12;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden_v1")
}

fn imported_intelligence_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Imported_Intelligence")
}

fn sibling_qnm_core_fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../embraOS-QNM-Core/fixtures/golden_v1")
}

fn load_fixture_json(file_name: &str) -> Value {
    let path = fixtures_dir().join(file_name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse JSON {}: {e}", path.display()))
}

fn dvec_from_json(val: &Value) -> DVector<f64> {
    let arr = val.as_array().expect("expected JSON array for DVector");
    DVector::from_iterator(
        arr.len(),
        arr.iter()
            .map(|v| v.as_f64().expect("expected finite f64 element")),
    )
}

fn dmat_from_json(val: &Value) -> DMatrix<f64> {
    let rows = val.as_array().expect("expected 2D JSON array for DMatrix");
    let nrows = rows.len();
    let ncols = rows.first().and_then(Value::as_array).map_or(0, Vec::len);
    let mut flat = Vec::with_capacity(nrows * ncols);
    for r in rows {
        let cols = r.as_array().expect("expected row array");
        assert_eq!(cols.len(), ncols);
        for c in cols {
            flat.push(c.as_f64().expect("expected f64 matrix entry"));
        }
    }
    DMatrix::from_row_slice(nrows, ncols, &flat)
}

fn max_abs_diff(a: &DVector<f64>, b: &DVector<f64>) -> f64 {
    assert_eq!(a.len(), b.len(), "vector length mismatch");
    (a - b).amax()
}

fn load_sealed_embra_and_meridian() -> (GraphPoissonAlgebra, GraphPoissonAlgebra, Value) {
    let alg_fix = load_fixture_json("embra_algebra.json");

    let embra_graph_raw =
        std::fs::read_to_string(imported_intelligence_dir().join("Embra_IDENTITY-SOUL.graph.json"))
            .expect("read Embra_IDENTITY-SOUL.graph.json");
    let embra_graph = RawIdentityGraph::from_json_str(&embra_graph_raw).unwrap();
    let embra_table = WeightTable::from_json_value(&alg_fix["embra"]["weight_table"]).unwrap();
    let embra = GraphPoissonAlgebra::from_sealed_soul(&embra_graph, &embra_table).unwrap();

    let mer_graph_raw = std::fs::read_to_string(
        imported_intelligence_dir().join("Meridian_IDENTITY-SOUL.graph.json"),
    )
    .expect("read Meridian_IDENTITY-SOUL.graph.json");
    let mer_graph = RawIdentityGraph::from_json_str(&mer_graph_raw).unwrap();
    let mer_table = WeightTable::from_json_value(&alg_fix["meridian"]["weight_table"]).unwrap();
    let meridian = GraphPoissonAlgebra::from_sealed_soul(&mer_graph, &mer_table).unwrap();

    (embra, meridian, alg_fix)
}

#[test]
fn golden_v1_manifest_checksums_and_cross_repo_sync_hold() {
    let dir = fixtures_dir();
    let manifest = load_fixture_json("manifest.json");
    assert_eq!(manifest["schema"].as_str(), Some("embra.qnm.golden/v1"));

    let digests = manifest["fixture_digests"]
        .as_object()
        .expect("fixture_digests object");
    assert_eq!(digests.len(), 5);

    for (fname, expected_val) in digests {
        let expected_sha = expected_val.as_str().unwrap();
        let bytes = std::fs::read(dir.join(fname))
            .unwrap_or_else(|e| panic!("missing vendored fixture {fname}: {e}"));
        let actual_sha = hex::encode(Sha256::digest(&bytes));
        assert_eq!(
            actual_sha, expected_sha,
            "SHA-256 mismatch in vendored fixture {fname}"
        );
    }

    let sibling = sibling_qnm_core_fixtures_dir();
    if sibling.is_dir() {
        for fname in [
            "manifest.json",
            "embra_algebra.json",
            "casimir_and_stress.json",
            "midpoint_trajectories.json",
            "h_theta_and_lifts.json",
            "readout_vectors.json",
        ] {
            let ours = std::fs::read(dir.join(fname)).unwrap();
            let theirs = std::fs::read(sibling.join(fname)).unwrap_or_else(|e| {
                panic!(
                    "missing {} in sibling embraOS-QNM-Core: {e}",
                    sibling.join(fname).display()
                )
            });
            assert_eq!(
                ours, theirs,
                "vendored fixture {fname} drifted from embraOS-QNM-Core/fixtures/golden_v1/{fname}"
            );
        }
    }
}

#[test]
fn sealed_embra_meridian_and_graph_v1_loader_match_python_golden() {
    let (embra, meridian, fix) = load_sealed_embra_and_meridian();
    let ef = &fix["embra"];

    assert_eq!(embra.vertex_dim(), 100);
    assert_eq!(embra.edge_dim(), 321);
    assert_eq!(embra.coalgebra_dim(), 421);
    assert_eq!(embra.rank_j0(), 100);
    assert_eq!(embra.index(), 321);
    assert!(embra.perfect_matching());
    assert_eq!(embra.vertex_casimir_dim(), 0);
    assert!(embra.has_authored_inertia());

    let py_ids: Vec<String> = ef["ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(embra.ids(), py_ids.as_slice());

    let py_edges: Vec<[usize; 2]> = ef["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let arr = pair.as_array().unwrap();
            [
                arr[0].as_u64().unwrap() as usize,
                arr[1].as_u64().unwrap() as usize,
            ]
        })
        .collect();
    assert_eq!(embra.edges(), py_edges.as_slice());

    let py_w0 = dvec_from_json(&ef["w0"]);
    let rust_w0 = DVector::from_column_slice(embra.w_seal());
    assert!(max_abs_diff(&rust_w0, &py_w0) < 1e-14);

    let py_inertia = dvec_from_json(&ef["inertia"]);
    assert!(max_abs_diff(embra.inertia(), &py_inertia) < 1e-14);
    let py_m0 = dvec_from_json(&ef["m0_diag"]);
    assert!(max_abs_diff(embra.m_seal_diag(), &py_m0) < 1e-14);

    for probe in ef["matvec_probes"].as_array().unwrap() {
        let v = dvec_from_json(&probe["v"]);
        let py_jv = dvec_from_json(&probe["j_v"]);
        let dense_jv = embra.apply_j_seal(&v);
        let sparse_jv = embra.apply_j_seal_sparse(&v);
        assert!(max_abs_diff(&dense_jv, &py_jv) < 1e-13);
        assert!(max_abs_diff(&sparse_jv, &py_jv) < 1e-13);

        let py_h0 = probe["h0"].as_f64().unwrap();
        assert!((embra.baseline_h0(&v) - py_h0).abs() < 1e-13);
    }

    // Unweighted fallback (`CORE-SPEC.md` §9.17 / `QNM-BRIDGE-SPEC.md` §3.1)
    let embra_graph_raw =
        std::fs::read_to_string(imported_intelligence_dir().join("Embra_IDENTITY-SOUL.graph.json"))
            .unwrap();
    let unweighted = GraphPoissonAlgebra::from_json_strs(&embra_graph_raw, None).unwrap();
    assert!(!unweighted.has_authored_inertia());
    let py_placeholder = dvec_from_json(&ef["w0_placeholder"]);
    assert_eq!(
        max_abs_diff(&DVector::from_column_slice(unweighted.w_seal()), &py_placeholder),
        0.0
    );

    // Canonical `graph.v1` envelope compatibility (`soul.invariant` inner `soul` document)
    let parsed_raw = RawIdentityGraph::from_json_str(&embra_graph_raw).unwrap();
    let sealed_envelope = json!({
        "_id": "soul",
        "sealed": true,
        "soul": {
            "format": "graph.v1",
            "name": "Embra",
            "nodes": parsed_raw.nodes.iter().map(|n| json!({
                "id": n.id,
                "type": n.node_type,
                "text": n.text,
            })).collect::<Vec<_>>(),
            "edges": parsed_raw.edges.iter().map(|e| json!({
                "src": e.src,
                "dst": e.dst,
                "relation": e.relation,
            })).collect::<Vec<_>>(),
        }
    });
    let from_sealed_doc = RawIdentityGraph::from_json_value(&sealed_envelope).unwrap();
    assert_eq!(from_sealed_doc.format.as_deref(), Some("graph.v1"));
    let table = WeightTable::from_json_value(&ef["weight_table"]).unwrap();
    let embra_from_sealed =
        GraphPoissonAlgebra::from_sealed_soul(&from_sealed_doc, &table).unwrap();
    assert_eq!(embra_from_sealed.w_seal(), embra.w_seal());

    // Meridian counterpart + graded identity distance
    let mf = &fix["meridian"];
    assert_eq!(meridian.vertex_dim(), 100);
    assert_eq!(meridian.edge_dim(), 349);
    assert_eq!(meridian.rank_j0(), 100);
    assert_eq!(meridian.index(), 349);
    assert!(meridian.perfect_matching());
    let neg_count = meridian.w_seal().iter().filter(|&&w| w < 0.0).count();
    assert_eq!(neg_count, mf["negative_edges"].as_u64().unwrap() as usize);

    let dist = embra.identity_distance(&meridian);
    let df = &fix["identity_distance"];
    assert!((dist.distance - df["distance"].as_f64().unwrap()).abs() < 1e-13);
    assert_eq!(dist.overlap, df["overlap"].as_u64().unwrap() as usize);
    assert_eq!(
        dist.support_union,
        df["support_union"].as_u64().unwrap() as usize
    );
}

#[test]
fn loader_rejects_malformed_tables_silent_edges_and_isolated_vertices() {
    let base_graph = RawIdentityGraph::from_json_value(&json!({
        "nodes": [
            {"id": "a", "type": "heavy", "text": "a"},
            {"id": "b", "type": "light", "text": "b"},
            {"id": "c", "type": "light", "text": "c"}
        ],
        "edges": [
            {"src": "a", "dst": "b", "relation": "bond"},
            {"src": "b", "dst": "c", "relation": "spark"}
        ]
    }))
    .unwrap();

    // Missing relation key
    let bad_rel = WeightTable::from_json_value(&json!({
        "schema": "embraos.weights/1",
        "aggregation": "sum",
        "relation_weights": {"bond": 1.0},
        "node_inertias": {"heavy": 2.0, "light": 0.5}
    }))
    .unwrap();
    assert!(matches!(
        GraphPoissonAlgebra::from_sealed_soul(&base_graph, &bad_rel),
        Err(QnmError::InvalidWeightTable(_))
    ));

    // Non-positive inertia
    assert!(matches!(
        WeightTable::from_json_value(&json!({
            "schema": "embraos.weights/1",
            "aggregation": "sum",
            "relation_weights": {"bond": 1.0, "spark": 0.5},
            "node_inertias": {"heavy": 2.0, "light": 0.0}
        })),
        Err(QnmError::InvalidWeightTable(_))
    ));

    // Wrong aggregation
    assert!(matches!(
        WeightTable::from_json_value(&json!({
            "schema": "embraos.weights/1",
            "aggregation": "mean",
            "relation_weights": {"bond": 1.0, "spark": 0.5},
            "node_inertias": {"heavy": 2.0, "light": 0.5}
        })),
        Err(QnmError::InvalidWeightTable(_))
    ));

    // Exact-zero cancelling parallel edges -> SilentChargeCoordinate
    let cancelling_graph = RawIdentityGraph::from_json_value(&json!({
        "nodes": [
            {"id": "a", "type": "heavy", "text": "a"},
            {"id": "b", "type": "light", "text": "b"}
        ],
        "edges": [
            {"src": "a", "dst": "b", "relation": "bond"},
            {"src": "a", "dst": "b", "relation": "oppo"}
        ]
    }))
    .unwrap();
    let cancel_table = WeightTable::from_json_value(&json!({
        "schema": "embraos.weights/1",
        "aggregation": "sum",
        "relation_weights": {"bond": 0.75, "oppo": -0.75},
        "node_inertias": {"heavy": 2.0, "light": 0.5}
    }))
    .unwrap();
    assert!(matches!(
        GraphPoissonAlgebra::from_sealed_soul(&cancelling_graph, &cancel_table),
        Err(QnmError::SilentChargeCoordinate(_))
    ));

    // Isolated vertex rejected
    let isolated_graph = RawIdentityGraph::from_json_value(&json!({
        "nodes": [
            {"id": "a", "type": "heavy", "text": "a"},
            {"id": "b", "type": "light", "text": "b"},
            {"id": "lonely", "type": "light", "text": "lonely"}
        ],
        "edges": [
            {"src": "a", "dst": "b", "relation": "bond"}
        ]
    }))
    .unwrap();
    assert!(matches!(
        GraphPoissonAlgebra::from_graph_unweighted(&isolated_graph),
        Err(QnmError::InvalidGraph(_))
    ));
}

#[test]
fn casimir_nullspace_leaf_projection_and_stress_probes_match_golden() {
    let (embra, _, _) = load_sealed_embra_and_meridian();
    let fix = load_fixture_json("casimir_and_stress.json");

    // 1. Non-perfect-matching 5-node star soul (r_ker = 3)
    let sf = &fix["non_perfect_matching_soul"];
    let star_graph = RawIdentityGraph::from_json_value(&sf["graph"]).unwrap();
    let star_table = WeightTable::from_json_value(&sf["table"]).unwrap();
    let star = GraphPoissonAlgebra::from_sealed_soul(&star_graph, &star_table).unwrap();

    assert_eq!(star.vertex_dim(), 5);
    assert_eq!(star.edge_dim(), 4);
    assert_eq!(star.rank_j0(), 2);
    assert_eq!(star.index(), 7);
    assert!(!star.perfect_matching());
    assert_eq!(star.vertex_casimir_dim(), 3);

    // Verify J * N_ker = 0, N_ker^T * N_ker = I_3, and basis-invariant projector P_ker
    let n_ker = star.vertex_casimir_basis();
    assert!((star.j_seal() * n_ker).amax() < 1e-14);
    assert!((n_ker.transpose() * n_ker - DMatrix::identity(3, 3)).amax() < 1e-14);
    let rust_p_ker = n_ker * n_ker.transpose();
    let py_p_ker = dmat_from_json(&sf["p_ker_projector"]);
    assert!((&rust_p_ker - &py_p_ker).amax() < 1e-13);

    let p0_star = dvec_from_json(&sf["p0"]);
    assert!((star.casimir(&p0_star) - sf["casimir_0"].as_f64().unwrap()).abs() < 1e-13);

    let psi_ker_0 = star.vertex_casimir_coords(&p0_star);
    let p_drifted = dvec_from_json(&sf["p_drifted"]);
    let p_projected = project_coalgebra_vertex_leaf(&star, &p_drifted, &psi_ker_0).unwrap();
    let py_projected = dvec_from_json(&sf["p_projected"]);
    assert!(max_abs_diff(&p_projected, &py_projected) < 1e-13);
    assert!(max_abs_diff(&star.vertex_casimir_coords(&p_projected), &psi_ker_0) < 1e-14);

    let star_probe = CoalgebraForceProbe {
        vertex_force: dvec_from_json(&sf["probe_vertex_force"]),
        edge_charge_force: dvec_from_json(&sf["probe_edge_charge_force"]),
    };
    let star_stress = boundary_stress_coalgebra(&star, &p0_star, &star_probe).unwrap();
    let py_star_stress = &sf["stress_report"];
    assert!(
        (star_stress.directional_stress - py_star_stress["directional_stress"].as_f64().unwrap())
            .abs()
            < 1e-13
    );
    assert!(
        (star_stress.normal_l2_stress - py_star_stress["normal_l2_stress"].as_f64().unwrap())
            .abs()
            < 1e-13
    );
    assert!(
        (star_stress.vertex_normal_norm - py_star_stress["vertex_normal_norm"].as_f64().unwrap())
            .abs()
            < 1e-13
    );
    assert_eq!(
        star_stress.top_stressed_edge.map(|(idx, _)| idx),
        Some(py_star_stress["top_stressed_edge_idx"].as_u64().unwrap() as usize)
    );

    // 2. Curved-leaf so(3)* & StructureConstantAlgebra equivalence
    let so3f = &fix["so3_curved_leaf"];
    let so3 = So3Algebra::new();
    let so3_sc = StructureConstantAlgebra::new(
        3,
        vec![(0, 1, 2, -1.0), (0, 2, 1, 1.0), (1, 2, 0, -1.0)],
        2.0 * DMatrix::identity(3, 3),
    )
    .unwrap();
    let l0 = dvec_from_json(&so3f["l0"]);
    let psi0 = so3f["psi0"].as_f64().unwrap();
    let inertia_so3 = dvec_from_json(&so3f["inertia"]);
    let m_so3 = DVector::from_iterator(3, inertia_so3.iter().map(|&iv| 1.0 / iv));
    let h_so3 = QuadraticSymbolHamiltonian::from_diagonal(m_so3);
    let dt_so3 = so3f["dt"].as_f64().unwrap();

    let integrator = MidpointIntegrator::new(MidpointConfig::golden_parity());
    let mut l_cur = l0.clone();
    let mut l_cur_sc = l0.clone();
    for step_idx in 1..=200 {
        l_cur = integrator
            .step_manifold(&so3, &h_so3, &l_cur, dt_so3, Some(psi0))
            .unwrap()
            .next_state;
        l_cur_sc = integrator
            .step_manifold(&so3_sc, &h_so3, &l_cur_sc, dt_so3, Some(psi0))
            .unwrap()
            .next_state;
        if matches!(step_idx, 1 | 10 | 200) {
            let py_snap = dvec_from_json(&so3f["snapshots"][step_idx.to_string()]);
            assert!(max_abs_diff(&l_cur, &py_snap) < 1e-13);
            assert!(max_abs_diff(&l_cur_sc, &py_snap) < 1e-13);
        }
    }

    let l_off = dvec_from_json(&so3f["l_off_leaf"]);
    let l_proj = project_manifold_leaf(&so3, &l_off, psi0);
    let py_l_proj = dvec_from_json(&so3f["l_projected"]);
    assert!(max_abs_diff(&l_proj, &py_l_proj) < 1e-14);

    // Also verify hot_path leaf projection fires automatically when drift > 1e-9
    let hot_int = MidpointIntegrator::new(MidpointConfig::hot_path());
    let l_tiny_drift = &l0 * (1.0 + 1e-6);
    let hot_step = hot_int
        .step_manifold(&so3, &h_so3, &l_tiny_drift, dt_so3, Some(psi0))
        .unwrap();
    assert!(hot_step.projected_leaf);
    assert!(hot_step.psi_residual < 1e-11);

    let f_tan = dvec_from_json(&so3f["force_tangential"]);
    let f_mix = dvec_from_json(&so3f["force_mixed"]);
    let s_tan = boundary_stress_manifold(&so3, &l0, &f_tan).unwrap();
    let s_mix = boundary_stress_manifold(&so3, &l0, &f_mix).unwrap();
    assert!((s_tan - so3f["stress_tangential"].as_f64().unwrap()).abs() < 1e-14);
    assert!((s_mix - so3f["stress_mixed"].as_f64().unwrap()).abs() < 1e-13);

    // 3. Embra dagger surgery & coalgebra stress parity
    let ef = &fix["embra_dagger_and_stress"];
    let edge_idx = ef["edge_idx"].as_u64().unwrap() as usize;
    assert_eq!(
        embra.edge_label(edge_idx).as_deref(),
        ef["edge_label"].as_str()
    );
    let w_before_copy = embra.w_seal().to_vec();
    let w_surg = embra
        .weaken_charge(
            edge_idx,
            ef["gamma"].as_f64().unwrap(),
            ef["dt"].as_f64().unwrap(),
            ef["n_steps"].as_u64().unwrap() as u32,
        )
        .unwrap();
    // Sealed charge in algebra remains bit-identical
    assert_eq!(embra.w_seal(), w_before_copy.as_slice());
    assert!((w_surg[edge_idx] - ef["w_edge_after"].as_f64().unwrap()).abs() < 1e-14);
    assert!(
        (embra.charge_deviation(&w_surg).unwrap() - ef["psi_deviation"].as_f64().unwrap()).abs()
            < 1e-14
    );

    let p_embra = dvec_from_json(&ef["p_state"]);
    let xi_tan = dvec_from_json(&ef["tangential_xi"]);
    let tan_probe = CoalgebraForceProbe {
        vertex_force: embra.apply_j_seal(&xi_tan),
        edge_charge_force: DVector::zeros(embra.edge_dim()),
    };
    let tan_rep = boundary_stress_coalgebra(&embra, &p_embra, &tan_probe).unwrap();
    assert_eq!(tan_rep.directional_stress, 0.0);
    assert_eq!(tan_rep.normal_l2_stress, 0.0);

    let act_probe = CoalgebraForceProbe {
        vertex_force: dvec_from_json(&ef["active_vertex_force"]),
        edge_charge_force: dvec_from_json(&ef["active_edge_charge_force"]),
    };
    let act_rep = boundary_stress_coalgebra(&embra, &p_embra, &act_probe).unwrap();
    let py_act = &ef["active_stress_report"];
    assert!(
        (act_rep.directional_stress - py_act["directional_stress"].as_f64().unwrap()).abs() < 1e-13
    );
    assert!(
        (act_rep.normal_l2_stress - py_act["normal_l2_stress"].as_f64().unwrap()).abs() < 1e-13
    );
    assert_eq!(
        act_rep.top_stressed_edge.map(|(i, _)| i),
        Some(edge_idx)
    );
}

#[test]
fn free_and_driven_midpoint_trajectories_match_python_within_1e12() {
    let (embra, _, _) = load_sealed_embra_and_meridian();
    let fix = load_fixture_json("midpoint_trajectories.json");

    let dt = fix["dt"].as_f64().unwrap();
    let p0 = dvec_from_json(&fix["p0"]);
    let h0_ham = QuadraticSymbolHamiltonian::from_diagonal(embra.m_seal_diag().clone());
    let integrator = MidpointIntegrator::new(MidpointConfig::golden_parity());

    // 1. Free H_0 2,000-step trajectory parity
    let free = &fix["free_h0"];
    let py_steps_16 = free["steps_0_to_16"].as_array().unwrap();
    assert!(max_abs_diff(&p0, &dvec_from_json(&py_steps_16[0])) == 0.0);

    let mut p_cur = p0.clone();
    let mut max_h0_drift = 0.0_f64;
    let h0_init = embra.baseline_h0(&p0);
    for step_idx in 1..=2000 {
        let out = integrator
            .step_graph(&embra, &h0_ham, &p_cur, dt, None)
            .unwrap();
        p_cur = out.next_state;
        max_h0_drift = max_h0_drift.max((embra.baseline_h0(&p_cur) - h0_init).abs());
        if step_idx <= 16 {
            let py_p = dvec_from_json(&py_steps_16[step_idx]);
            assert!(
                max_abs_diff(&p_cur, &py_p) < PARITY_TOL,
                "step {step_idx} diff exceeded 1e-12"
            );
        }
        if matches!(step_idx, 100 | 500 | 1000 | 2000) {
            let py_cp = dvec_from_json(&free["checkpoints"][step_idx.to_string()]);
            let diff = max_abs_diff(&p_cur, &py_cp);
            assert!(
                diff < PARITY_TOL,
                "checkpoint {step_idx} diff {diff:.3e} >= 1e-12"
            );
        }
    }
    assert!(max_h0_drift < PARITY_TOL);

    // 2. Second-order O(dt^2) global convergence slope vs exact affine expm
    let horizon = free["slope_horizon"].as_f64().unwrap();
    let p_exact = dvec_from_json(&free["p_exact_horizon"]);
    let mut rust_errs = Vec::new();
    for dtk_val in free["slope_dts"].as_array().unwrap() {
        let dtk = dtk_val.as_f64().unwrap();
        let n_steps = (horizon / dtk).round() as usize;
        let mut q = p0.clone();
        for _ in 0..n_steps {
            q = integrator
                .step_graph(&embra, &h0_ham, &q, dtk, None)
                .unwrap()
                .next_state;
        }
        rust_errs.push((&q - &p_exact).norm());
    }
    let slope_0 = (rust_errs[0] / rust_errs[1]).log2();
    let slope_1 = (rust_errs[1] / rust_errs[2]).log2();
    assert!((slope_0 - 2.0).abs() < 0.05);
    assert!((slope_1 - 2.0).abs() < 0.05);

    // 3. Driven word `"xyqzxzqy"` + holonomy zeta + bit-determinism
    let dw = &fix["driven_word"];
    let eps_kick = dw["eps_kick"].as_f64().unwrap();
    let eps_quad = dw["eps_quad"].as_f64().unwrap();
    let i_np = embra.node_index("no_pretense").unwrap();
    let i_pos = embra.node_index("precision_over_spectacle").unwrap();
    let i_abnf = embra.node_index("always_becoming_never_finished").unwrap();

    let basis_kick = |idx: usize| -> QuadraticSymbolHamiltonian {
        let mut a = DVector::zeros(embra.vertex_dim());
        a[idx] = eps_kick;
        QuadraticSymbolHamiltonian::kick(a)
    };
    let sym_x = basis_kick(i_np);
    let sym_y = basis_kick(i_pos);
    let sym_z = basis_kick(i_abnf);
    let sym_q = QuadraticSymbolHamiltonian::edge_quad(embra.vertex_dim(), i_np, i_pos, eps_quad);

    let run_driven_word = || -> Vec<DVector<f64>> {
        let mut traj = Vec::with_capacity(851);
        let mut p = p0.clone();
        traj.push(p.clone());

        let n_seg = (0.5_f64 / dt).round() as usize;
        for _ in 0..n_seg {
            p = integrator
                .step_graph(&embra, &h0_ham, &p, dt, None)
                .unwrap()
                .next_state;
            traj.push(p.clone());
        }
        for ch in dw["word"].as_str().unwrap().chars() {
            let sym: &dyn Hamiltonian = match ch {
                'x' => &sym_x,
                'y' => &sym_y,
                'z' => &sym_z,
                'q' => &sym_q,
                other => panic!("unexpected symbol {other}"),
            };
            let eff = EffectiveHamiltonian::new(embra.m_seal_diag().clone(), 1.0)
                .with_scaled_event(sym, 1.0);
            for _ in 0..n_seg {
                p = integrator
                    .step_graph(&embra, &eff, &p, dt, None)
                    .unwrap()
                    .next_state;
                traj.push(p.clone());
            }
            for _ in 0..n_seg {
                p = integrator
                    .step_graph(&embra, &h0_ham, &p, dt, None)
                    .unwrap()
                    .next_state;
                traj.push(p.clone());
            }
        }
        traj
    };

    let traj_1 = run_driven_word();
    let traj_2 = run_driven_word();
    // Bit-exact solver determinism (`CORE-SPEC.md` §9.22 Bar 2c)
    assert_eq!(traj_1, traj_2);

    for b in dw["boundary_states"].as_array().unwrap() {
        let end_step = b["end_step"].as_u64().unwrap() as usize;
        let py_end = dvec_from_json(&b["p_end"]);
        let diff = max_abs_diff(&traj_1[end_step], &py_end);
        assert!(
            diff < PARITY_TOL,
            "window end {end_step} ({}) diff {diff:.3e} >= 1e-12",
            b["label"]
        );
    }

    let rust_zeta = embra.zeta_edges(&traj_1, Some(&p0)).unwrap();
    let py_zeta = dvec_from_json(&dw["zeta_final"]);
    assert!(max_abs_diff(&rust_zeta, &py_zeta) < PARITY_TOL);
}

#[test]
fn nonlinear_frozen_mlp_h_theta_and_damped_newton_match_golden() {
    let (embra, _, _) = load_sealed_embra_and_meridian();
    let fix = load_fixture_json("h_theta_and_lifts.json");

    let eps0 = fix["eps0"].as_f64().unwrap();
    let prm = &fix["params"];
    let mlp = FrozenMlpPotential::new(
        dmat_from_json(&prm["W1"]),
        dvec_from_json(&prm["b1"]),
        dmat_from_json(&prm["W2"]),
        dvec_from_json(&prm["b2"]),
        dvec_from_json(&prm["W3"]),
        prm["b3"].as_f64().unwrap(),
    )
    .unwrap();
    assert_eq!(mlp.input_dim(), 100);

    let self_ham =
        EffectiveHamiltonian::new(embra.m_seal_diag().clone(), eps0).with_potential(&mlp);

    // 1. Analytic forward + chain-rule gradient parity + finite-difference verification
    for probe in fix["probes"].as_array().unwrap() {
        let p = dvec_from_json(&probe["p"]);
        let py_v = probe["v_val"].as_f64().unwrap();
        let py_h = probe["h_val"].as_f64().unwrap();
        let py_grad = dvec_from_json(&probe["grad_h"]);

        assert!((mlp.value(&p) - py_v).abs() < 1e-13);
        assert!((self_ham.value(&p) - py_h).abs() < 1e-13);
        assert!(max_abs_diff(&self_ham.grad(&p), &py_grad) < 1e-13);

        // Central finite-difference check on first 8 coordinates
        let fd_h = 1e-6;
        let grad_analytic = self_ham.grad(&p);
        for coord in 0..8 {
            let mut p_plus = p.clone();
            let mut p_minus = p.clone();
            p_plus[coord] += fd_h;
            p_minus[coord] -= fd_h;
            let fd = (self_ham.value(&p_plus) - self_ham.value(&p_minus)) / (2.0 * fd_h);
            assert!((grad_analytic[coord] - fd).abs() < 1e-8);
        }
    }

    // 2. 64-step nonlinear driven rollout (`FrozenSelf` + impulse lift xi + edge_quad)
    let dr = &fix["driven_rollout"];
    let dt = dr["dt"].as_f64().unwrap();
    let p0 = dvec_from_json(&dr["p0"]);
    let xi = dvec_from_json(&dr["impulse_lift_xi"]);
    let u_idx = embra.node_index(dr["edge_quad_u"].as_str().unwrap()).unwrap();
    let v_idx = embra.node_index(dr["edge_quad_v"].as_str().unwrap()).unwrap();
    let quad_amp = dr["edge_quad_amp"].as_f64().unwrap();
    let quad_event =
        QuadraticSymbolHamiltonian::edge_quad(embra.vertex_dim(), u_idx, v_idx, quad_amp);

    let driven_heff = EffectiveHamiltonian::new(embra.m_seal_diag().clone(), eps0)
        .with_potential(&mlp)
        .with_impulse_lift(xi)
        .with_scaled_event(&quad_event, 1.0);

    let integrator = MidpointIntegrator::new(MidpointConfig::golden_parity());
    let mut p_cur = p0.clone();
    let mut traj = vec![p0.clone()];
    for step_idx in 1..=64 {
        let out = integrator
            .step_graph(&embra, &driven_heff, &p_cur, dt, None)
            .unwrap();
        p_cur = out.next_state;
        traj.push(p_cur.clone());
        if matches!(step_idx, 1 | 2 | 4 | 8 | 16 | 32 | 64) {
            let py_snap = dvec_from_json(&dr["snapshots"][step_idx.to_string()]);
            let diff = max_abs_diff(&p_cur, &py_snap);
            assert!(
                diff < PARITY_TOL,
                "H_theta rollout step {step_idx} diff {diff:.3e} >= 1e-12"
            );
        }
    }
    let rust_zeta = embra.zeta_edges(&traj, Some(&p0)).unwrap();
    let py_zeta = dvec_from_json(&dr["zeta_64"]);
    assert!(max_abs_diff(&rust_zeta, &py_zeta) < PARITY_TOL);

    // 3. Verify damped-Newton fallback resolves stiff steps where short Picard cap stalls
    let stiff_so3 = So3Algebra::new();
    let stiff_ham = QuadraticSymbolHamiltonian::from_diagonal(DVector::from_vec(vec![
        80.0, 40.0, 20.0,
    ]));
    let l0 = DVector::from_vec(vec![0.6, -0.8, 1.0]);
    let picard_only = MidpointIntegrator::new(MidpointConfig {
        max_iter: 2,
        tol: 1e-12,
        damping: 1.0,
        newton_fallback: false,
        max_newton_iter: 0,
        leaf_projection_threshold: None,
    });
    assert!(matches!(
        picard_only.step_manifold(&stiff_so3, &stiff_ham, &l0, 0.02, None),
        Err(QnmError::MidpointNonConvergence { .. })
    ));

    let with_newton = MidpointIntegrator::new(MidpointConfig {
        max_iter: 2,
        tol: 1e-12,
        damping: 1.0,
        newton_fallback: true,
        max_newton_iter: 6,
        leaf_projection_threshold: None,
    });
    let newton_out = with_newton
        .step_manifold(&stiff_so3, &stiff_ham, &l0, 0.02, None)
        .unwrap();
    assert!(newton_out.used_newton_fallback);
    assert!(newton_out.residual <= 1e-12);
    assert!((stiff_so3.casimir(&newton_out.next_state) - stiff_so3.casimir(&l0)).abs() < 1e-12);
}

#[test]
fn lifted_choronal_word_recording_matches_readout_vectors() {
    let (embra, _, _) = load_sealed_embra_and_meridian();
    let fix = load_fixture_json("readout_vectors.json");
    let n = embra.vertex_dim();

    let mut symbols = std::collections::BTreeMap::new();
    for entry in fix["lifted_letters"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap().to_string();
        let dur = entry["duration"].as_f64().unwrap();

        let a_entries = entry["a_sparse"].as_array().unwrap();
        let linear = if a_entries.is_empty() {
            None
        } else {
            let mut v = DVector::zeros(n);
            for item in a_entries {
                let pair = item.as_array().unwrap();
                v[pair[0].as_u64().unwrap() as usize] = pair[1].as_f64().unwrap();
            }
            Some(v)
        };

        let mat_entries = entry["A_upper_sparse"].as_array().unwrap();
        let quad = if mat_entries.is_empty() {
            None
        } else {
            let mut m = DMatrix::zeros(n, n);
            for item in mat_entries {
                let triple = item.as_array().unwrap();
                let r = triple[0].as_u64().unwrap() as usize;
                let c = triple[1].as_u64().unwrap() as usize;
                let val = triple[2].as_f64().unwrap();
                m[(r, c)] = val;
                m[(c, r)] = val;
            }
            Some(m)
        };

        symbols.insert(name, (dur, QuadraticSymbolHamiltonian::blend(linear, quad)));
    }
    assert_eq!(symbols.len(), 22);

    let rw = &fix["recorded_word"];
    let dt = rw["dt"].as_f64().unwrap();
    let tau_gap = rw["tau_gap"].as_f64().unwrap();
    let n_gap = (tau_gap / dt).round() as usize;
    let p0 = dvec_from_json(&rw["p0"]);

    let h0_ham = QuadraticSymbolHamiltonian::from_diagonal(embra.m_seal_diag().clone());
    let integrator = MidpointIntegrator::new(MidpointConfig::golden_parity());

    let mut p = p0.clone();
    let mut seg_starts = Vec::new();
    let mut seg_ends = Vec::new();

    // Initial gap
    seg_starts.push(p.clone());
    for _ in 0..n_gap {
        p = integrator
            .step_graph(&embra, &h0_ham, &p, dt, None)
            .unwrap()
            .next_state;
    }
    seg_ends.push(p.clone());

    for letter_val in rw["letters"].as_array().unwrap() {
        let letter = letter_val.as_str().unwrap();
        let (dur, ref sym_ham) = symbols[letter];
        let n_ev = (dur / dt).round() as usize;
        let eff = EffectiveHamiltonian::new(embra.m_seal_diag().clone(), 1.0)
            .with_scaled_event(sym_ham, 1.0);

        seg_starts.push(p.clone());
        for _ in 0..n_ev {
            p = integrator
                .step_graph(&embra, &eff, &p, dt, None)
                .unwrap()
                .next_state;
        }
        seg_ends.push(p.clone());

        seg_starts.push(p.clone());
        for _ in 0..n_gap {
            p = integrator
                .step_graph(&embra, &h0_ham, &p, dt, None)
                .unwrap()
                .next_state;
        }
        seg_ends.push(p.clone());
    }

    let py_starts = rw["p_start"].as_array().unwrap();
    let py_ends = rw["p_end"].as_array().unwrap();
    assert_eq!(seg_starts.len(), py_starts.len());
    for i in 0..seg_starts.len() {
        assert!(max_abs_diff(&seg_starts[i], &dvec_from_json(&py_starts[i])) < PARITY_TOL);
        assert!(max_abs_diff(&seg_ends[i], &dvec_from_json(&py_ends[i])) < PARITY_TOL);
    }
}

#[test]
fn ten_thousand_step_invariant_conservation_holds_below_1e12() {
    let (embra, _, _) = load_sealed_embra_and_meridian();
    let mid_fix = load_fixture_json("midpoint_trajectories.json");
    let cas_fix = load_fixture_json("casimir_and_stress.json");

    // Raw integrator with leaf projection DISABLED to verify intrinsic symplectic/Poisson conservation!
    let raw_integrator = MidpointIntegrator::new(MidpointConfig::golden_parity());
    let dt = 0.01;

    // 1. Embra (n = 100, m = 321): 10,000 steps of autonomous H_0 flow
    let p0_embra = dvec_from_json(&mid_fix["p0"]);
    let w_before = embra.w_seal().to_vec();
    let h0_embra = QuadraticSymbolHamiltonian::from_diagonal(embra.m_seal_diag().clone());
    let h0_initial = embra.baseline_h0(&p0_embra);
    let mut p = p0_embra;
    let mut max_embra_h0_drift = 0.0_f64;
    for _ in 0..10_000 {
        p = raw_integrator
            .step_graph(&embra, &h0_embra, &p, dt, None)
            .unwrap()
            .next_state;
        max_embra_h0_drift = max_embra_h0_drift.max((embra.baseline_h0(&p) - h0_initial).abs());
    }
    assert_eq!(embra.w_seal(), w_before.as_slice(), "sealed charge is bit-exact");
    assert!(
        max_embra_h0_drift < PARITY_TOL,
        "10,000-step Embra H_0 drift {max_embra_h0_drift:.3e} >= 1e-12"
    );

    // 2. Non-perfect-matching StarSynthetic (n = 5, m = 4, r_ker = 3): 10,000 steps of
    // NONLINEAR driven flow (FrozenMlpPotential + impulse lift), raw without leaf projection!
    let sf = &cas_fix["non_perfect_matching_soul"];
    let star = GraphPoissonAlgebra::from_sealed_soul(
        &RawIdentityGraph::from_json_value(&sf["graph"]).unwrap(),
        &WeightTable::from_json_value(&sf["table"]).unwrap(),
    )
    .unwrap();
    let star_mlp = FrozenMlpPotential::new(
        DMatrix::from_fn(8, 5, |r, c| (((r * 7 + c * 13) % 19) as f64 - 9.0) * 0.05),
        DVector::from_fn(8, |r, _| (r as f64 - 3.5) * 0.02),
        DMatrix::from_fn(8, 8, |r, c| (((r * 5 + c * 11) % 17) as f64 - 8.0) * 0.05),
        DVector::zeros(8),
        DVector::from_fn(8, |r, _| if r % 2 == 0 { 0.25 } else { -0.2 }),
        0.05,
    )
    .unwrap();
    let star_xi = DVector::from_vec(vec![0.12, -0.08, 0.15, -0.05, 0.09]);
    let star_heff = EffectiveHamiltonian::new(star.m_seal_diag().clone(), 0.2)
        .with_potential(&star_mlp)
        .with_impulse_lift(star_xi);

    let p0_star = dvec_from_json(&sf["p0"]);
    let psi_ker_0 = star.vertex_casimir_coords(&p0_star);
    let casimir_0 = star.casimir(&p0_star);
    let mut p_star = p0_star;
    let mut max_star_psi_drift = 0.0_f64;
    for _ in 0..10_000 {
        p_star = raw_integrator
            .step_graph(&star, &star_heff, &p_star, dt, None)
            .unwrap()
            .next_state;
        let vec_drift = (star.vertex_casimir_coords(&p_star) - &psi_ker_0).amax();
        let scalar_drift = (star.casimir(&p_star) - casimir_0).abs();
        max_star_psi_drift = max_star_psi_drift.max(vec_drift).max(scalar_drift);
    }
    assert!(
        max_star_psi_drift < PARITY_TOL,
        "10,000-step StarSynthetic vertex Casimir drift {max_star_psi_drift:.3e} >= 1e-12"
    );

    // 3. Curved-leaf so(3)* (n = 3): 10,000 steps of anisotropic rigid-body + linear kick flow
    let so3 = So3Algebra::new();
    let l0 = DVector::from_vec(vec![0.6, -0.8, 1.0]);
    let psi0_so3 = so3.casimir(&l0);
    let so3_kick = QuadraticSymbolHamiltonian::kick(DVector::from_vec(vec![0.25, -0.15, 0.10]));
    let so3_heff = EffectiveHamiltonian::new(DVector::from_vec(vec![1.0, 0.5, 1.0 / 3.0]), 1.0)
        .with_scaled_event(&so3_kick, 1.0);
    let mut l_cur = l0;
    let mut max_so3_psi_drift = 0.0_f64;
    for _ in 0..10_000 {
        l_cur = raw_integrator
            .step_manifold(&so3, &so3_heff, &l_cur, dt, None)
            .unwrap()
            .next_state;
        max_so3_psi_drift = max_so3_psi_drift.max((so3.casimir(&l_cur) - psi0_so3).abs());
    }
    assert!(
        max_so3_psi_drift < PARITY_TOL,
        "10,000-step so(3)* curved Casimir drift {max_so3_psi_drift:.3e} >= 1e-12"
    );
}
