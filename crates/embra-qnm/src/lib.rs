//! `embra-qnm` — Portable Lie–Poisson algebra, symplectic midpoint core, 3-stratum
//! relational temporal GNN, generator cross-attention, Graph-JEPA, and trajectory readout.
//!
//! This crate implements the host-portable mathematical and neuro-geometric core of the
//! `phase2-qnm` World-State co-processor:
//! - [`algebra`]: Dani–Mainkar sealed identity-graph coalgebra $\mathfrak{g}(G_{\text{core}})^* \cong \mathbb{R}^n_p \oplus \mathbb{R}^m_w$,
//!   dual-format `.graph.json` / `graph.v1` + `embraos.weights/1` loading (with deterministic
//!   triple-count / unit-inertia fallback), SVD vertex-nullspace Casimir projector, holonomy
//!   memory functional $\zeta \in \mathbb{R}^m$, and general [`algebra::LiePoissonManifold`]
//!   implementations (`so(3)*` and dense structure-constant manifolds).
//! - [`integrator`]: `f64` fixed-point and damped-Newton implicit-midpoint Poisson/symplectic
//!   stepper, Newton-orthogonal Casimir leaf projection, `FrozenMlpPotential` (`H_theta`),
//!   driven `EffectiveHamiltonian`, and pre-projection coalgebra/manifold boundary stress
//!   probes $\sigma_{\text{stress}}$.
//! - [`multigraph`]: Bounded 3-stratum (`Cognitive`, `Somatic`, `Collective`) temporal multigraph
//!   with stratum-aware pinning/eviction and canonical $L$-hop active ego-subgraph extraction.
//! - [`coupling`]: Edge-list relation-typed temporal GNN, generator-aligned cross-attention,
//!   conditioned potential $U_\theta(x, Z_t)$ (`burn` `f32` $\leftrightarrow$ `nalgebra` `f64` bridge),
//!   tangential impulse lift $\xi_t$, and counterfactual coalgebra force probe $\tilde{f}_\phi$.
//! - [`jepa`]: Graph-JEPA latent predictor $f_\phi$, 5-metric operational cost head $g_\phi$,
//!   EMA target encoder ($\tau_{\text{EMA}} = 0.996$), non-collapsing variance-floor + contrastive
//!   Hamiltonian shadow trainer, and 3-stage `InvariantGate`.
//! - [`readout`]: Non-mutating counterfactual pre-flight rollout, foresight cognitive frame +
//!   `SESSION CONTEXT` structured readout formatter, and `PI_SIDE` affine event-map readout $\pi$.
//!
//! All Linux scheduling (`SCHED_IDLE`), `/embra/state/qnm/` persistence, and internal mTLS
//! gRPC wiring belong exclusively to `embra-qnmd`.

pub mod algebra;
pub mod coupling;
pub mod integrator;
pub mod jepa;
pub mod multigraph;
pub mod readout;

use thiserror::Error;

pub use algebra::{
    GraphPoissonAlgebra, IdentityDistance, LiePoissonManifold, RawGraphEdge, RawGraphNode,
    RawIdentityGraph, So3Algebra, StructureConstantAlgebra, WeightTable,
};
pub use coupling::{
    AnchorCrossAttention, ConditionedPotential, CouplingConfig, CouplingEncoder, DeterministicRng,
    EncodedEgoState, ForceProbeHead, ImpulseLiftHead, RelationalGnnLayer, TensorBlobDto,
};
pub use integrator::{
    BoundaryStressReport, CoalgebraForceProbe, EffectiveHamiltonian, FrozenMlpPotential,
    Hamiltonian, MidpointConfig, MidpointIntegrator, QuadraticSymbolHamiltonian, StepOutcome,
    boundary_stress_coalgebra, boundary_stress_manifold, project_coalgebra_vertex_leaf,
    project_manifold_leaf,
};
pub use jepa::{
    ActionEncoder, ActionKind, AnchorRolloutCase, AnchorValidationSet, CandidateActionSpec,
    DEFAULT_EMA_TAU, EmaTargetEncoder, GateRejection, GateVerdict, InvariantGate,
    InvariantGateConfig, LatentWorldPredictor, ObservedOutcomeSpec, OperationalCostHead,
    OperationalCostMetrics, QNM_CHECKPOINT_FORMAT_VERSION, QnmModelCheckpointDto, QnmWorldModel,
    ShadowLossBreakdown, ShadowLossConfig, ShadowTrainer, SlimEgoSubgraphDto,
    SlimTransitionSampleDto, TransitionSample, TransitionSampleDto, evaluate_shadow_loss,
};
pub use multigraph::{
    DeltaIngestStats, EdgeDeltaSpec, EgoSubgraph, MultigraphConfig, MultigraphEdge, MultigraphNode,
    NodeDeltaSpec, NodeKind, RelationKind, Stratum, TemporalMultigraph,
};
pub use readout::{
    AttributionAnchor, CandidateEvaluationResult, CognitiveFrameOutput, CognitiveFrameQuery,
    DecodedWindow, EpochGateState, EventMapClassCert, EventMapReadout, ForesightNodeResult,
    GateDecision, PreFlightBatchOutput, PreFlightPolicy, evaluate_preflight,
    query_cognitive_frame,
};

/// Numerical floor added to denominators in normalized stress probes (`QNM-BRIDGE-SPEC.md` §3.3.5).
pub const STRESS_GRAD_EPS: f64 = 1e-12;

/// Default relative singular-value threshold scale used for SVD rank / nullspace extraction.
pub const SVD_RANK_EPS_MULT: f64 = 16.0;

/// Errors produced by `embra-qnm` algebra construction, schema validation, or integration.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum QnmError {
    #[error("JSON parse error: {0}")]
    JsonParse(String),

    #[error("invalid identity graph: {0}")]
    InvalidGraph(String),

    #[error("invalid weight table: {0}")]
    InvalidWeightTable(String),

    #[error("silent (exact-zero) composed charge coordinate on edge '{0}'")]
    SilentChargeCoordinate(String),

    #[error("dimension mismatch: expected {expected}, got {actual} ({context})")]
    DimensionMismatch {
        expected: usize,
        actual: usize,
        context: &'static str,
    },

    #[error(
        "implicit midpoint solver did not converge in {max_iter} iterations (initial {initial_residual:.3e}, residual {residual:.3e} > tol {tol:.3e})"
    )]
    MidpointNonConvergence {
        max_iter: usize,
        initial_residual: f64,
        residual: f64,
        tol: f64,
    },

    #[error("non-finite state encountered during integration ({0})")]
    NonFiniteState(&'static str),
}

#[cfg(test)]
mod purity_tests {
    use std::path::Path;

    fn production_prefix(source: &str) -> &str {
        source.split("\n#[cfg(test)]").next().unwrap_or(source)
    }

    #[test]
    fn embra_qnm_sources_contain_no_os_syscalls_io_or_daemon_plumbing() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut checked = 0usize;
        for file_name in [
            "lib.rs",
            "algebra.rs",
            "integrator.rs",
            "multigraph.rs",
            "coupling.rs",
            "jepa.rs",
            "readout.rs",
        ] {
            let path = src_dir.join(file_name);
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let code = production_prefix(&raw);
            assert!(
                code.len() > 400,
                "{file_name}: expected non-trivial production code"
            );
            // Strip line comments so architectural doc comments do not false-positive.
            let stripped: String = code
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            for forbidden in [
                "libc::",
                "SCHED_IDLE",
                "/proc/",
                "/embra/state",
                "soul.sha256",
                "std::fs",
                "std::net",
                "std::process",
                "tokio::",
                "tonic::",
                "rustls::",
                "reqwest::",
            ] {
                assert!(
                    !stripped.contains(forbidden),
                    "{file_name} contains forbidden OS/daemon token `{forbidden}`"
                );
            }
            checked += 1;
        }
        assert_eq!(checked, 7);
    }

    #[test]
    fn embra_qnm_manifest_names_no_runtime_network_or_tls_crates() {
        let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let manifest = std::fs::read_to_string(&manifest_path).unwrap();
        let dep_names: Vec<&str> = manifest
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_once('=').map(|(name, _)| name.trim()))
            .collect();
        for forbidden in [
            "libc",
            "tokio",
            "tonic",
            "rustls",
            "tokio-rustls",
            "reqwest",
            "hyper",
            "socket2",
            "mio",
            "wardsondb",
            "embra-common",
            "embra-boot",
            "burn",
            "burn-core",
            "burn-dispatch",
            "burn-tch",
        ] {
            assert!(
                !dep_names.contains(&forbidden),
                "crates/embra-qnm/Cargo.toml must not depend on `{forbidden}`"
            );
        }
        assert!(dep_names.contains(&"nalgebra"));
        assert!(dep_names.contains(&"burn-tensor"));
        assert!(dep_names.contains(&"burn-autodiff"));
        assert!(dep_names.contains(&"burn-ndarray"));
    }
}
