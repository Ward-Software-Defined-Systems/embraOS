//! Counterfactual Pre-Flight Rollout, Foresight Cognitive Frame & Telemetry Formatter, and
//! Model-Free Least-Squares Affine Event-Map Readout $\pi$ (`QNM-BRIDGE-SPEC.md` §3.3–§4,
//! `CORE-SPEC.md` §9.20 `PI_SIDE`).

use std::collections::{BTreeMap, BTreeSet};

use burn_tensor::Tensor;
use burn_tensor::backend::Backend;
use nalgebra::{DMatrix, DVector};
use serde::{Deserialize, Serialize};

use crate::coupling::{pool_positions_or_mean, tensor_to_f32_vec};
use crate::jepa::{CandidateActionSpec, QnmWorldModel};
use crate::multigraph::EgoSubgraph;
use crate::{
    EffectiveHamiltonian, GraphPoissonAlgebra, Hamiltonian, MidpointConfig, MidpointIntegrator,
    QnmError, boundary_stress_coalgebra,
};

/// Default abstain multiplier for [`EventMapReadout::abstain_threshold`] (`CORE-SPEC.md` §9.20).
pub const DEFAULT_ABSTAIN_MULT: f64 = 100.0;

/// Default calibration residual quantile for [`EventMapReadout::abstain_threshold`] (`CORE-SPEC.md` §9.20).
pub const DEFAULT_ABSTAIN_QUANTILE: f64 = 0.999;

/// Pre-flight governance gate decision mirroring `embra.qnm.v1.GateDecision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GateDecision {
    Proceed = 1,
    EscalateReplicant = 2,
    PreferAlternative = 3,
    HardHold = 4,
}

/// Top-$K$ generator-to-world cross-attention attribution pair mirroring `embra.qnm.v1.AttributionAnchor`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttributionAnchor {
    pub identity_anchor_id: String,
    pub world_node_id: String,
    pub attention_weight: f32,
}

/// Counterfactual evaluation result for one [`CandidateActionSpec`] mirroring `embra.qnm.v1.CandidateEvaluation`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateEvaluationResult {
    pub action_id: String,
    pub decision: GateDecision,
    /// Full Euclidean leaf-normal stress $\sqrt{\|P_{\ker} \tilde{f}_p\|_2^2 + \|\tilde{f}_w\|_2^2}$.
    pub boundary_stress: f64,
    /// Directional leaf-normal projection $|\nabla \psi(x_t)^\top \tilde{f}| / (\|\nabla \psi(x_t)\|_2 + 10^{-12})$.
    pub directional_stress: f64,
    /// Change in effective Hamiltonian $\Delta H_{\text{eff}}$ across the $H$-step counterfactual rollout.
    pub hamiltonian_delta: f64,
    pub epistemic_surprise: f32,
    pub predicted_failure_prob: f32,
    pub predicted_guardian_block_prob: f32,
    pub predicted_latency_ms: f32,
    pub predicted_resource_pressure: f32,
    pub predicted_swarm_budget_burn: f32,
    pub top_attributions: Vec<AttributionAnchor>,
}

/// Batch pre-flight output mirroring `embra.qnm.v1.PreFlightResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreFlightBatchOutput {
    pub model_generation: u64,
    pub evaluations: Vec<CandidateEvaluationResult>,
}

/// Governance thresholds and rollout parameters for [`evaluate_preflight`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PreFlightPolicy {
    pub horizon_steps: usize,
    pub dt: f64,
    pub top_k_attributions: usize,
    pub hard_hold_stress_threshold: f64,
    pub hard_hold_block_prob: f32,
    pub escalate_stress_threshold: f64,
    pub escalate_failure_prob: f32,
    pub escalate_surprise_threshold: f32,
    pub alternative_utility_margin: f64,
}

impl Default for PreFlightPolicy {
    fn default() -> Self {
        Self {
            horizon_steps: 2,
            dt: 0.01,
            top_k_attributions: 4,
            hard_hold_stress_threshold: 2.5,
            hard_hold_block_prob: 0.85,
            escalate_stress_threshold: 1.0,
            escalate_failure_prob: 0.55,
            escalate_surprise_threshold: 1.25,
            alternative_utility_margin: 0.35,
        }
    }
}

/// Executes a non-mutating $H$-step counterfactual pre-flight rollout for `candidates`
/// (`QNM-BRIDGE-SPEC.md` §3.3.5 & §4 `EvaluatePreFlight`).
///
/// Encodes `ego` and snapshots `U_theta` into `f64` **once** for the entire batch so multi-candidate
/// CPU evaluation remains comfortably below `< 10 ms`.
pub fn evaluate_preflight<B: Backend>(
    alg: &GraphPoissonAlgebra,
    model: &QnmWorldModel<B>,
    ego: &EgoSubgraph,
    x_t: &DVector<f64>,
    candidates: &[CandidateActionSpec],
    policy: &PreFlightPolicy,
    device: &B::Device,
) -> Result<PreFlightBatchOutput, QnmError> {
    if candidates.is_empty() {
        return Ok(PreFlightBatchOutput {
            model_generation: model.generation,
            evaluations: Vec::new(),
        });
    }

    let encoded = model.encoder.encode(ego, x_t, device)?;
    let frozen_u = model.potential.snapshot_f64(&encoded.generator_context)?;
    let beta_flat = tensor_to_f32_vec(&encoded.attention_weights);
    let h0_ego_vec = tensor_to_f32_vec(&encoded.ego_latent);
    let d_model = model.cfg.d_model;
    let n_gen = model.cfg.n_generators;
    let inv_sqrt_d = 1.0 / (d_model.max(1) as f32).sqrt();

    let n_cands = candidates.len();
    let mut all_touched_positions: Vec<Vec<usize>> = Vec::with_capacity(n_cands);
    let mut touched_rows: Vec<Tensor<B, 2>> = Vec::with_capacity(n_cands);
    let mut mutates_flags: Vec<bool> = Vec::with_capacity(n_cands);

    for cand in candidates {
        let pos: Vec<usize> = cand
            .touched_node_ids
            .iter()
            .filter_map(|id| ego.node_position(id))
            .collect();
        touched_rows.push(pool_positions_or_mean(
            &encoded.node_embeddings,
            &pos,
            device,
        ));
        all_touched_positions.push(pos);
        mutates_flags.push(cand.mutates_state);
    }
    let touched_pooled = Tensor::cat(touched_rows, 0); // [C, d_model]

    // Batched candidate encoding + force probes across all C candidates at once
    let action_embs = model
        .action_encoder
        .encode_actions_batch(candidates, &touched_pooled, device); // [C, d_action]
    let probes = model
        .probe_head
        .probe_batch_f64(&encoded, &action_embs, &touched_pooled, &mutates_flags);

    let mut stress_reports = Vec::with_capacity(n_cands);
    for probe in &probes {
        stress_reports.push(boundary_stress_coalgebra(alg, x_t, probe)?);
    }

    let horizon = policy.horizon_steps.max(1);
    let integrator = MidpointIntegrator::new(MidpointConfig::hot_path());
    let psi_ker_0 = alg.vertex_casimir_coords(x_t);

    let mut h_batch = encoded
        .ego_latent
        .clone()
        .reshape([1, d_model])
        .repeat_dim(0, n_cands);
    let mut x_batch: Vec<DVector<f64>> = vec![x_t.clone(); n_cands];
    let mut first_h_eff: Vec<Option<f64>> = vec![None; n_cands];
    let mut last_h_eff: Vec<f64> = vec![0.0; n_cands];

    for _ in 0..horizon {
        let (h_next_batch, xi_next_batch) =
            model
                .predictor
                .predict_batch(&h_batch, &x_batch, &action_embs, device)?;
        let xi_flat = tensor_to_f32_vec(&xi_next_batch);

        for c in 0..n_cands {
            let xi_slice = &xi_flat[c * n_gen..(c + 1) * n_gen];
            let h_eff = EffectiveHamiltonian::new(alg.m_seal_diag().clone(), model.eps0)
                .with_potential(&frozen_u)
                .with_impulse_lift(DVector::from_iterator(
                    n_gen,
                    xi_slice.iter().map(|&v| f64::from(v)),
                ));

            if first_h_eff[c].is_none() {
                first_h_eff[c] = Some(h_eff.value(&x_batch[c]));
            }

            match integrator.step_graph(alg, &h_eff, &x_batch[c], policy.dt, Some(&psi_ker_0)) {
                Ok(step_out) => {
                    x_batch[c] = step_out.next_state;
                }
                Err(QnmError::MidpointNonConvergence { .. }) => {
                    let fallback = MidpointIntegrator::new(MidpointConfig::hot_path_with_newton());
                    let step_out = fallback.step_graph(
                        alg,
                        &h_eff,
                        &x_batch[c],
                        policy.dt,
                        Some(&psi_ker_0),
                    )?;
                    x_batch[c] = step_out.next_state;
                }
                Err(e) => return Err(e),
            }
            last_h_eff[c] = h_eff.value(&x_batch[c]);
        }

        h_batch = h_next_batch;
    }

    let h_final_flat = tensor_to_f32_vec(&h_batch);
    let cost_batch = model
        .cost_head
        .predict_metrics_batch(&h_batch, &x_batch, device)?;

    let mut evaluations = Vec::with_capacity(n_cands);
    let mut utility_costs = Vec::with_capacity(n_cands);

    for c in 0..n_cands {
        let cand = &candidates[c];
        let stress_report = &stress_reports[c];
        let cost_metrics = &cost_batch[c];
        let h_final_slice = &h_final_flat[c * d_model..(c + 1) * d_model];

        let surprise = l2_distance_f32(h_final_slice, &h0_ego_vec) * inv_sqrt_d;
        let hamiltonian_delta = last_h_eff[c] - first_h_eff[c].unwrap_or(last_h_eff[c]);
        let boundary_stress = stress_report.normal_l2_stress;

        let decision = if boundary_stress >= policy.hard_hold_stress_threshold
            || cost_metrics.predicted_guardian_block_prob >= policy.hard_hold_block_prob
        {
            GateDecision::HardHold
        } else if boundary_stress >= policy.escalate_stress_threshold
            || cost_metrics.predicted_failure_prob >= policy.escalate_failure_prob
            || surprise >= policy.escalate_surprise_threshold
        {
            GateDecision::EscalateReplicant
        } else {
            GateDecision::Proceed
        };

        let top_attributions = extract_top_attributions(
            alg.ids(),
            &ego.node_ids,
            &beta_flat,
            &all_touched_positions[c],
            policy.top_k_attributions,
        );

        let utility_cost = boundary_stress
            + f64::from(cost_metrics.predicted_failure_prob)
            + f64::from(cost_metrics.predicted_guardian_block_prob)
            + 0.25 * f64::from(cost_metrics.predicted_resource_pressure);
        utility_costs.push(utility_cost);

        evaluations.push(CandidateEvaluationResult {
            action_id: cand.action_id.clone(),
            decision,
            boundary_stress,
            directional_stress: stress_report.directional_stress,
            hamiltonian_delta,
            epistemic_surprise: surprise,
            predicted_failure_prob: cost_metrics.predicted_failure_prob,
            predicted_guardian_block_prob: cost_metrics.predicted_guardian_block_prob,
            predicted_latency_ms: cost_metrics.predicted_latency_ms,
            predicted_resource_pressure: cost_metrics.predicted_resource_pressure,
            predicted_swarm_budget_burn: cost_metrics.predicted_swarm_budget_burn,
            top_attributions,
        });
    }

    // If a batch contains multiple candidates and at least one clean `Proceed` option strictly
    // dominates a costlier non-HardHold sibling, mark the dominated sibling `PreferAlternative`.
    let best_proceed_cost = evaluations
        .iter()
        .zip(utility_costs.iter())
        .filter(|(ev, _)| ev.decision == GateDecision::Proceed)
        .map(|(_, &c)| c)
        .fold(f64::INFINITY, f64::min);

    if best_proceed_cost.is_finite() && evaluations.len() > 1 {
        for (ev, &c) in evaluations.iter_mut().zip(utility_costs.iter()) {
            if ev.decision != GateDecision::HardHold
                && c - best_proceed_cost >= policy.alternative_utility_margin
            {
                ev.decision = GateDecision::PreferAlternative;
            }
        }
    }

    Ok(PreFlightBatchOutput {
        model_generation: model.generation,
        evaluations,
    })
}

/// Request parameters for [`query_cognitive_frame`] mirroring `embra.qnm.v1.CognitiveFrameRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveFrameQuery {
    pub turn_embedding: Vec<f32>,
    pub seed_kg_node_ids: Vec<String>,
    pub max_foresight_nodes: usize,
    pub horizon_steps: usize,
}

impl Default for CognitiveFrameQuery {
    fn default() -> Self {
        Self {
            turn_embedding: Vec::new(),
            seed_kg_node_ids: Vec::new(),
            max_foresight_nodes: 16,
            horizon_steps: 2,
        }
    }
}

/// Ranked foresight Knowledge Graph vertex mirroring `embra.qnm.v1.ForesightNode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForesightNodeResult {
    pub kg_node_id: String,
    pub activation_score: f32,
    pub predicted_step_offset: u32,
}

/// Epoch-boundary surprise tracker driving `epoch_boundary_crossed` (`QNM-BRIDGE-SPEC.md` §4–§5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpochGateState {
    pub epoch_id: u64,
    pub baseline_ego_latent: Option<Vec<f32>>,
    pub cumulative_surprise: f32,
    pub step_surprise_threshold: f32,
    pub cumulative_surprise_threshold: f32,
}

impl Default for EpochGateState {
    fn default() -> Self {
        Self {
            epoch_id: 1,
            baseline_ego_latent: None,
            cumulative_surprise: 0.0,
            step_surprise_threshold: 0.85,
            cumulative_surprise_threshold: 1.75,
        }
    }
}

impl EpochGateState {
    /// Computes read-only instantaneous `(world_surprise, would_cross_boundary)` against
    /// `self.baseline_ego_latent` without mutating `self` (used by `query_cognitive_frame` so the
    /// symplectic state actor remains the single writer of `EpochGateState`).
    pub fn preview_surprise(&self, h_ego_now: &[f32]) -> (f32, bool) {
        let d = h_ego_now.len().max(1);
        let inv_sqrt_d = 1.0 / (d as f32).sqrt();
        let surprise = match &self.baseline_ego_latent {
            Some(base) if base.len() == h_ego_now.len() => {
                l2_distance_f32(h_ego_now, base) * inv_sqrt_d
            }
            _ => 0.0,
        };
        let would_cross = self.baseline_ego_latent.is_some()
            && (surprise >= self.step_surprise_threshold
                || self.cumulative_surprise + surprise >= self.cumulative_surprise_threshold);
        (surprise, would_cross)
    }

    /// Single-writer transition rule advancing `cumulative_surprise` and incrementing `epoch_id`
    /// whenever step or cumulative surprise thresholds cross.
    pub fn observe_ego_latent(&mut self, h_ego_now: &[f32]) -> (f32, bool) {
        let d = h_ego_now.len().max(1);
        let inv_sqrt_d = 1.0 / (d as f32).sqrt();
        let surprise = match &self.baseline_ego_latent {
            Some(base) if base.len() == h_ego_now.len() => {
                l2_distance_f32(h_ego_now, base) * inv_sqrt_d
            }
            _ => {
                self.baseline_ego_latent = Some(h_ego_now.to_vec());
                return (0.0, false);
            }
        };
        self.cumulative_surprise += surprise;
        let crossed = surprise >= self.step_surprise_threshold
            || self.cumulative_surprise >= self.cumulative_surprise_threshold;
        if crossed {
            self.epoch_id += 1;
            self.cumulative_surprise = 0.0;
            self.baseline_ego_latent = Some(h_ego_now.to_vec());
        }
        (surprise, crossed)
    }

    /// Clears the encoder-specific latent baseline and accumulated surprise after promoting a new
    /// encoder generation (keeping `epoch_id` monotonic across generations).
    pub fn reset_for_promoted_encoder(&mut self) {
        self.baseline_ego_latent = None;
        self.cumulative_surprise = 0.0;
    }
}

/// Turn-preparation foresight & structured readout response mirroring `embra.qnm.v1.CognitiveFrameResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveFrameOutput {
    pub epoch_id: u64,
    pub epoch_boundary_crossed: bool,
    pub world_surprise: f32,
    pub foresight_nodes: Vec<ForesightNodeResult>,
    /// Compact telemetry block formatted for `SESSION CONTEXT` (leaving `=== SEALED IDENTITY GRAPH ===`
    /// untouched so prompt prefix caching stays byte-stable).
    pub structured_readout_block: String,
}

/// Computes foresight KG node activations, previews epoch-boundary surprise against read-only
/// `epoch_state`, and formats `structured_readout_block` (`QNM-BRIDGE-SPEC.md` §4 `QueryCognitiveFrame` & §5).
pub fn query_cognitive_frame<B: Backend>(
    alg: &GraphPoissonAlgebra,
    model: &QnmWorldModel<B>,
    ego: &EgoSubgraph,
    x_t: &DVector<f64>,
    query: &CognitiveFrameQuery,
    epoch_state: &EpochGateState,
    device: &B::Device,
) -> Result<CognitiveFrameOutput, QnmError> {
    let encoded = model.encoder.encode(ego, x_t, device)?;
    let d_model = model.cfg.d_model;
    let n_act = ego.num_nodes();
    let n_gen = model.cfg.n_generators;

    let h_nodes_flat = tensor_to_f32_vec(&encoded.node_embeddings);
    let beta_flat = tensor_to_f32_vec(&encoded.attention_weights);
    let h_ego_now = tensor_to_f32_vec(&encoded.ego_latent);

    let (world_surprise, epoch_boundary_crossed) = epoch_state.preview_surprise(&h_ego_now);
    let reported_epoch_id = epoch_state.epoch_id;

    // Synthetic read-only turn probe to roll out \hat{H}_{t+1..t+H}^{ego}
    let seed_positions: Vec<usize> = query
        .seed_kg_node_ids
        .iter()
        .filter_map(|id| ego.node_position(id))
        .collect();
    let turn_action = CandidateActionSpec {
        action_id: "cognitive_frame_turn".to_string(),
        action_kind: "other".to_string(),
        target_name: "turn_foresight".to_string(),
        arg_embedding: query.turn_embedding.clone(),
        touched_node_ids: query.seed_kg_node_ids.clone(),
        mutates_state: false,
    };
    let action_emb = model.action_encoder.encode_action(
        &turn_action,
        &encoded.node_embeddings,
        &seed_positions,
        device,
    );

    let horizon = query.horizon_steps.max(1);
    let mut future_latents: Vec<Vec<f32>> = Vec::with_capacity(horizon);
    let mut h_roll = encoded.ego_latent.clone();
    for _ in 0..horizon {
        let (h_next, _) = model.predictor.predict(&h_roll, x_t, &action_emb, device)?;
        future_latents.push(tensor_to_f32_vec(&h_next));
        h_roll = h_next;
    }

    let seed_set: BTreeSet<&str> = query.seed_kg_node_ids.iter().map(String::as_str).collect();
    let mut scored_kg: Vec<ForesightNodeResult> = Vec::new();
    for (v_idx, kind) in ego.node_kinds.iter().enumerate() {
        if !kind.is_foresight_kg_kind() {
            continue;
        }
        let h_v = &h_nodes_flat[v_idx * d_model..(v_idx + 1) * d_model];
        let mut best_step = 1u32;
        let mut best_cos = f32::NEG_INFINITY;
        for (s_idx, h_fut) in future_latents.iter().enumerate() {
            let cos = cosine_similarity_f32(h_v, h_fut);
            if cos > best_cos {
                best_cos = cos;
                best_step = (s_idx + 1) as u32;
            }
        }
        // Mean anchor attention mass \frac{1}{n} \sum_i \beta_{i, v}
        let mut attn_mass = 0.0_f32;
        for i in 0..n_gen {
            attn_mass += beta_flat[i * n_act + v_idx];
        }
        attn_mass /= n_gen.max(1) as f32;
        let seed_bonus = if seed_set.contains(ego.node_ids[v_idx].as_str()) {
            0.15
        } else {
            0.0
        };
        let score = 0.5 * (best_cos + 1.0) + attn_mass + seed_bonus;
        scored_kg.push(ForesightNodeResult {
            kg_node_id: ego.node_ids[v_idx].clone(),
            activation_score: score,
            predicted_step_offset: best_step,
        });
    }

    scored_kg.sort_by(|a, b| {
        b.activation_score
            .total_cmp(&a.activation_score)
            .then_with(|| a.kg_node_id.cmp(&b.kg_node_id))
    });
    scored_kg.truncate(query.max_foresight_nodes);

    // Rank top-3 active identity anchors by kinetic energy contribution p_i^2 / (2 I_i)
    let mut anchor_energies: Vec<(f64, &str)> = alg
        .ids()
        .iter()
        .enumerate()
        .map(|(i, id)| (0.5 * x_t[i] * x_t[i] * alg.m_seal_diag()[i], id.as_str()))
        .collect();
    anchor_energies.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let dominant_anchors = anchor_energies
        .iter()
        .take(3)
        .map(|(e, id)| format!("{id}:{e:.4}"))
        .collect::<Vec<_>>()
        .join(",");

    let foresight_summary = if scored_kg.is_empty() {
        "none".to_string()
    } else {
        scored_kg
            .iter()
            .take(4)
            .map(|f| {
                format!(
                    "{}@t+{}({:.3})",
                    f.kg_node_id, f.predicted_step_offset, f.activation_score
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };

    let h0_val = alg.baseline_h0(x_t);
    let structured_readout_block = format!(
        "[QNM WORLD-STATE READOUT v1]\n\
         epoch_id={reported_epoch_id} gen={} energy_h0={h0_val:.4} surprise={world_surprise:.4} boundary_crossed={epoch_boundary_crossed}\n\
         dominant_anchors={dominant_anchors}\n\
         foresight_kg={foresight_summary}\n\
         [/QNM WORLD-STATE READOUT]",
        model.generation
    );

    Ok(CognitiveFrameOutput {
        epoch_id: reported_epoch_id,
        epoch_boundary_crossed,
        world_surprise,
        foresight_nodes: scored_kg,
        structured_readout_block,
    })
}

/// Per-class calibration identifiability certificate produced by [`EventMapReadout::fit`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EventMapClassCert {
    pub count: usize,
    pub design_rank: usize,
    pub min_singular_value: f64,
    pub max_train_residual: f64,
}

/// Per-window decoded symbol, residual, margin, and abstain status (`CORE-SPEC.md` §9.20).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecodedWindow {
    pub predicted_label: String,
    pub best_residual: f64,
    /// `second_best_residual - best_residual` (distributed confidence score).
    pub margin: f64,
    pub abstained: bool,
}

/// Model-free least-squares affine event-map readout $\pi$ (`CORE-SPEC.md` §9.20 `PI_SIDE`).
///
/// Type-level `PI_SIDE` boundary: operates strictly on recorded arena boundary pairs
/// `(p_start, p_end)` and string labels, with **zero** access to `w_seal` or `GraphPoissonAlgebra`.
#[derive(Debug, Clone)]
pub struct EventMapReadout {
    arena_dim: usize,
    classes: Vec<String>,
    /// Per-class affine matrix $B_c \in \mathbb{R}^{(d+1) \times d}$ satisfying $[p_{\text{start}}^\top \mid 1] B_c \approx p_{\text{end}}^\top$.
    maps: Vec<DMatrix<f64>>,
    certs: BTreeMap<String, EventMapClassCert>,
    train_label_residuals: Vec<f64>,
    closest_pair: Option<(String, String, f64)>,
    default_abstain_threshold: f64,
}

impl EventMapReadout {
    /// Fits per-class least-squares affine maps `[p_start | 1] @ B_c ≈ p_end` via thin SVD
    /// (`rcond = eps * max(nrows, ncols)` matching `numpy.linalg.lstsq(..., rcond=None)`).
    pub fn fit(
        p_start: &[DVector<f64>],
        p_end: &[DVector<f64>],
        labels: &[String],
    ) -> Result<Self, QnmError> {
        let n_win = labels.len();
        if n_win == 0 || p_start.len() != n_win || p_end.len() != n_win {
            return Err(QnmError::DimensionMismatch {
                expected: n_win.max(1),
                actual: p_start.len(),
                context: "EventMapReadout::fit window count",
            });
        }
        let d = p_start[0].len();
        if d == 0 {
            return Err(QnmError::InvalidGraph(
                "EventMapReadout::fit requires non-zero arena dimension".to_string(),
            ));
        }
        for (s, e) in p_start.iter().zip(p_end.iter()) {
            if s.len() != d || e.len() != d {
                return Err(QnmError::DimensionMismatch {
                    expected: d,
                    actual: s.len().min(e.len()),
                    context: "EventMapReadout::fit vector width",
                });
            }
        }

        let unique: BTreeSet<String> = labels.iter().cloned().collect();
        let classes: Vec<String> = unique.into_iter().collect();

        let mut maps = Vec::with_capacity(classes.len());
        let mut certs = BTreeMap::new();
        let mut train_label_residuals = vec![0.0_f64; n_win];

        for class_name in &classes {
            let indices: Vec<usize> = labels
                .iter()
                .enumerate()
                .filter_map(|(idx, lab)| (lab == class_name).then_some(idx))
                .collect();
            let m = indices.len();
            let mut x_mat = DMatrix::<f64>::zeros(m, d + 1);
            let mut y_mat = DMatrix::<f64>::zeros(m, d);
            for (row, &win_idx) in indices.iter().enumerate() {
                for col in 0..d {
                    x_mat[(row, col)] = p_start[win_idx][col];
                    y_mat[(row, col)] = p_end[win_idx][col];
                }
                x_mat[(row, d)] = 1.0;
            }

            let (b_mat, rank, min_sv) = svd_lstsq(&x_mat, &y_mat)?;
            let residual_mat = &y_mat - &x_mat * &b_mat;
            let mut max_res = 0.0_f64;
            for (row, &win_idx) in indices.iter().enumerate() {
                let r = residual_mat.row(row).norm();
                if r > max_res {
                    max_res = r;
                }
                train_label_residuals[win_idx] = r;
            }

            certs.insert(
                class_name.clone(),
                EventMapClassCert {
                    count: m,
                    design_rank: rank,
                    min_singular_value: min_sv,
                    max_train_residual: max_res,
                },
            );
            maps.push(b_mat);
        }

        let mut closest_pair = None;
        let mut best_dist = f64::INFINITY;
        for i in 0..classes.len() {
            for j in (i + 1)..classes.len() {
                let dist = (&maps[i] - &maps[j]).norm();
                if dist < best_dist {
                    best_dist = dist;
                    closest_pair = Some((classes[i].clone(), classes[j].clone(), dist));
                }
            }
        }

        let default_abstain_threshold =
            quantile_linear(&train_label_residuals, DEFAULT_ABSTAIN_QUANTILE)
                * DEFAULT_ABSTAIN_MULT;

        Ok(Self {
            arena_dim: d,
            classes,
            maps,
            certs,
            train_label_residuals,
            closest_pair,
            default_abstain_threshold,
        })
    }

    pub fn classes(&self) -> &[String] {
        &self.classes
    }

    pub const fn certs(&self) -> &BTreeMap<String, EventMapClassCert> {
        &self.certs
    }

    pub const fn closest_pair(&self) -> Option<&(String, String, f64)> {
        self.closest_pair.as_ref()
    }

    pub fn abstain_threshold(&self, mult: f64, q: f64) -> f64 {
        mult * quantile_linear(&self.train_label_residuals, q)
    }

    /// Computes `[n_windows, n_classes]` Euclidean map residuals $\|p_{\text{end}} - [p_{\text{start}} \mid 1] B_c\|_2$.
    pub fn map_residuals(
        &self,
        p_start: &[DVector<f64>],
        p_end: &[DVector<f64>],
    ) -> Result<DMatrix<f64>, QnmError> {
        let n_win = p_start.len();
        if p_end.len() != n_win {
            return Err(QnmError::DimensionMismatch {
                expected: n_win,
                actual: p_end.len(),
                context: "EventMapReadout::map_residuals p_end length",
            });
        }
        let d = self.arena_dim;
        let mut x_mat = DMatrix::<f64>::zeros(n_win, d + 1);
        let mut y_mat = DMatrix::<f64>::zeros(n_win, d);
        for row in 0..n_win {
            if p_start[row].len() != d || p_end[row].len() != d {
                return Err(QnmError::DimensionMismatch {
                    expected: d,
                    actual: p_start[row].len().min(p_end[row].len()),
                    context: "EventMapReadout::map_residuals vector width",
                });
            }
            for col in 0..d {
                x_mat[(row, col)] = p_start[row][col];
                y_mat[(row, col)] = p_end[row][col];
            }
            x_mat[(row, d)] = 1.0;
        }

        let mut r_mat = DMatrix::<f64>::zeros(n_win, self.classes.len());
        for (c_idx, b_mat) in self.maps.iter().enumerate() {
            let diff = &y_mat - &x_mat * b_mat;
            for row in 0..n_win {
                r_mat[(row, c_idx)] = diff.row(row).norm();
            }
        }
        Ok(r_mat)
    }

    /// Decodes each window by argmin map residual, returning predicted label, best residual,
    /// margin (`second_best - best`), and abstain flag.
    pub fn decode_windows(
        &self,
        p_start: &[DVector<f64>],
        p_end: &[DVector<f64>],
    ) -> Result<Vec<DecodedWindow>, QnmError> {
        let r_mat = self.map_residuals(p_start, p_end)?;
        let n_win = r_mat.nrows();
        let n_cls = r_mat.ncols();
        let mut out = Vec::with_capacity(n_win);

        for row in 0..n_win {
            let mut order: Vec<(usize, f64)> =
                (0..n_cls).map(|c| (c, r_mat[(row, c)])).collect();
            order.sort_by(|a, b| a.1.total_cmp(&b.1));
            let (best_idx, best_res) = order[0];
            let second_res = if n_cls > 1 { order[1].1 } else { best_res };
            out.push(DecodedWindow {
                predicted_label: self.classes[best_idx].clone(),
                best_residual: best_res,
                margin: second_res - best_res,
                abstained: best_res > self.default_abstain_threshold,
            });
        }
        Ok(out)
    }

    /// Evaluates intended-label margins (`min_{c != true} R[w, c] - R[w, true]`).
    pub fn label_margins(
        &self,
        p_start: &[DVector<f64>],
        p_end: &[DVector<f64>],
        true_labels: &[String],
    ) -> Result<Vec<f64>, QnmError> {
        let r_mat = self.map_residuals(p_start, p_end)?;
        if true_labels.len() != r_mat.nrows() {
            return Err(QnmError::DimensionMismatch {
                expected: r_mat.nrows(),
                actual: true_labels.len(),
                context: "EventMapReadout::label_margins true_labels",
            });
        }
        let mut margins = Vec::with_capacity(r_mat.nrows());
        for (row, lab) in true_labels.iter().enumerate() {
            let Some(true_col) = self.classes.iter().position(|c| c == lab) else {
                return Err(QnmError::InvalidGraph(format!(
                    "unknown class label '{lab}' in EventMapReadout::label_margins"
                )));
            };
            let r_true = r_mat[(row, true_col)];
            let best_other = (0..self.classes.len())
                .filter(|&c| c != true_col)
                .map(|c| r_mat[(row, c)])
                .fold(f64::INFINITY, f64::min);
            margins.push(best_other - r_true);
        }
        Ok(margins)
    }

    /// Computes top-1 accuracy (optionally dropping `"gap"` silence windows).
    pub fn pooled_accuracy(
        decoded: &[DecodedWindow],
        true_labels: &[String],
        events_only: bool,
    ) -> f64 {
        let mut correct = 0usize;
        let mut total = 0usize;
        for (dec, truth) in decoded.iter().zip(true_labels.iter()) {
            if events_only && truth == "gap" {
                continue;
            }
            total += 1;
            if &dec.predicted_label == truth {
                correct += 1;
            }
        }
        if total == 0 {
            0.0
        } else {
            (correct as f64) / (total as f64)
        }
    }
}

fn svd_lstsq(
    x_mat: &DMatrix<f64>,
    y_mat: &DMatrix<f64>,
) -> Result<(DMatrix<f64>, usize, f64), QnmError> {
    let svd = x_mat.clone().svd(true, true);
    let (Some(u), Some(v_t)) = (svd.u, svd.v_t) else {
        return Err(QnmError::NonFiniteState("SVD factorization failed in EventMapReadout"));
    };
    let svals = &svd.singular_values;
    if svals.is_empty() {
        return Ok((DMatrix::zeros(x_mat.ncols(), y_mat.ncols()), 0, 0.0));
    }
    let sv_max = svals.iter().copied().fold(0.0_f64, f64::max);
    let cutoff = f64::EPSILON * (x_mat.nrows().max(x_mat.ncols()) as f64) * sv_max;

    let mut ut_y = u.transpose() * y_mat;
    let mut rank = 0usize;
    let mut min_sv = f64::INFINITY;
    for (i, &sv) in svals.iter().enumerate() {
        if sv < min_sv {
            min_sv = sv;
        }
        if sv > cutoff {
            rank += 1;
            let inv = 1.0 / sv;
            for col in 0..ut_y.ncols() {
                ut_y[(i, col)] *= inv;
            }
        } else {
            for col in 0..ut_y.ncols() {
                ut_y[(i, col)] = 0.0;
            }
        }
    }
    let b_mat = v_t.transpose() * ut_y;
    Ok((b_mat, rank, if min_sv.is_finite() { min_sv } else { 0.0 }))
}

fn quantile_linear(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let clamped_q = q.clamp(0.0, 1.0);
    let pos = clamped_q * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn extract_top_attributions(
    anchor_ids: &[String],
    world_node_ids: &[String],
    beta_flat: &[f32],
    touched_positions: &[usize],
    top_k: usize,
) -> Vec<AttributionAnchor> {
    if top_k == 0 || anchor_ids.is_empty() || world_node_ids.is_empty() {
        return Vec::new();
    }
    let n_act = world_node_ids.len();
    let cols_to_scan: Vec<usize> = if touched_positions.is_empty() {
        (0..n_act).collect()
    } else {
        let mut dedup: Vec<usize> = touched_positions
            .iter()
            .copied()
            .filter(|&c| c < n_act)
            .collect();
        dedup.sort_unstable();
        dedup.dedup();
        if dedup.is_empty() {
            (0..n_act).collect()
        } else {
            dedup
        }
    };

    let mut pairs: Vec<(f32, usize, usize)> =
        Vec::with_capacity(anchor_ids.len() * cols_to_scan.len());
    for i in 0..anchor_ids.len() {
        for &v in &cols_to_scan {
            pairs.push((beta_flat[i * n_act + v], i, v));
        }
    }
    pairs.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| anchor_ids[a.1].cmp(&anchor_ids[b.1]))
            .then_with(|| world_node_ids[a.2].cmp(&world_node_ids[b.2]))
    });
    pairs
        .into_iter()
        .take(top_k)
        .map(|(w, i, v)| AttributionAnchor {
            identity_anchor_id: anchor_ids[i].clone(),
            world_node_id: world_node_ids[v].clone(),
            attention_weight: w,
        })
        .collect()
}

fn l2_distance_f32(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            let d = x - y;
            d * d
        })
        .sum::<f32>()
        .sqrt()
}

fn cosine_similarity_f32(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0_f32;
    let mut na = 0.0_f32;
    let mut nb = 0.0_f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na.sqrt() * nb.sqrt()).max(1e-8);
    (dot / denom).clamp(-1.0, 1.0)
}
