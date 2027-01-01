//! Graph-JEPA Latent World Predictor, 5-Metric Operational Cost Head, EMA Target Encoder,
//! Non-Collapsing Shadow Learner Loss, and 3-Stage Invariant Gate (`QNM-BRIDGE-SPEC.md` §3.4).

use burn_tensor::activation::{gelu, log_sigmoid, relu, softplus};
use burn_tensor::backend::{AutodiffBackend, Backend};
use burn_tensor::{Int, Tensor, TensorData};
use nalgebra::DVector;
use serde::{Deserialize, Serialize};

use crate::coupling::{
    AdamWTracker, ConditionedPotential, CouplingConfig, CouplingEncoder, DeterministicRng,
    EmbeddingParam, EncodedEgoState, ForceProbeHead, ImpulseLiftHead, LayerNormParam, LinearParam,
    TensorBlobDto, pool_positions_or_mean, tensor_to_f32_vec,
};
use crate::multigraph::{EgoSubgraph, adapt_feature_slice};
use crate::{
    EffectiveHamiltonian, GraphPoissonAlgebra, MidpointConfig, MidpointIntegrator, QnmError,
};

/// Default Exponential Moving Average target-encoder decay $\tau_{\text{EMA}} = 0.996$
/// (`QNM-BRIDGE-SPEC.md` §3.4).
pub const DEFAULT_EMA_TAU: f32 = 0.996;

/// Number of indexed action categories (`ToolCall`, `ProviderRoute`, `SwarmDelegate`, `Other`).
pub const NUM_ACTION_KINDS: usize = 4;

/// Number of operational cost metrics predicted by [`OperationalCostHead`].
pub const NUM_COST_METRICS: usize = 5;

/// Normalization scale converting raw latency units to milliseconds (`1.0 == 100.0 ms`).
const LATENCY_MS_SCALE: f32 = 100.0;

/// Typed action category for counterfactual pre-flight and Graph-JEPA transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ActionKind {
    ToolCall = 0,
    ProviderRoute = 1,
    SwarmDelegate = 2,
    Other = 3,
}

impl ActionKind {
    pub const fn as_index(self) -> usize {
        self as usize
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::ProviderRoute => "provider_route",
            Self::SwarmDelegate => "swarm_delegate",
            Self::Other => "other",
        }
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tool_call" | "toolcall" => Self::ToolCall,
            "provider_route" | "providerroute" => Self::ProviderRoute,
            "swarm_delegate" | "swarmdelegate" => Self::SwarmDelegate,
            _ => Self::Other,
        }
    }
}

/// Portable counterfactual candidate action mirroring `embra.qnm.v1.CandidateAction`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateActionSpec {
    pub action_id: String,
    pub action_kind: String,
    pub target_name: String,
    pub arg_embedding: Vec<f32>,
    pub touched_node_ids: Vec<String>,
    pub mutates_state: bool,
}

/// Observed post-execution outcome mirroring `embra.qnm.v1.OutcomeRecord`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ObservedOutcomeSpec {
    pub succeeded: bool,
    pub guardian_blocked: bool,
    pub observed_latency_ms: f32,
    pub resource_delta: f32,
    pub swarm_budget_delta: f32,
}

/// Decoded 5-metric operational cost prediction $\hat{c}_{t+1} = g_\phi(\hat{H}_{t+1}^{\text{ego}}, \hat{x}_{t+1})$.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OperationalCostMetrics {
    pub predicted_latency_ms: f32,
    pub predicted_failure_prob: f32,
    pub predicted_resource_pressure: f32,
    pub predicted_swarm_budget_burn: f32,
    pub predicted_guardian_block_prob: f32,
}

/// Closed world-transition sample $(\mathcal{G}_t, x_t, a_t, \mathcal{G}_{t+1}, x_{t+1}, c_{t+1})$
/// consumed by the Shadow Learner and Invariant Gate holdout evaluator.
#[derive(Debug, Clone)]
pub struct TransitionSample {
    pub ego_t: EgoSubgraph,
    pub x_t: DVector<f64>,
    pub action: CandidateActionSpec,
    pub ego_next: EgoSubgraph,
    pub x_next: DVector<f64>,
    pub outcome: ObservedOutcomeSpec,
}

/// Serializable DTO representation of [`TransitionSample`] for legacy `"QNR1"` `replay.ring` persistence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransitionSampleDto {
    pub ego_t: EgoSubgraph,
    pub x_t: Vec<f64>,
    pub action: CandidateActionSpec,
    pub ego_next: EgoSubgraph,
    pub x_next: Vec<f64>,
    pub outcome: ObservedOutcomeSpec,
}

/// Compact, bit-exact `"QNR2"` representation of [`EgoSubgraph`] packing `node_memories` as raw
/// little-endian IEEE-754 byte strings, trimming trailing `+0.0` suffixes on sparse
/// `external_features` rows, and palette-packing `topo_bias` (2 bits/entry when $\le 4$ distinct
/// hop penalties, shrinking 480-generator / 512-node transition frames ~5.5x).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlimEgoSubgraphDto {
    pub now_ms: u64,
    pub n_anchors: usize,
    pub memory_dim: usize,
    pub external_feature_dim: usize,
    pub node_ids: Vec<String>,
    pub strata: Vec<crate::multigraph::Stratum>,
    pub node_kinds: Vec<crate::multigraph::NodeKind>,
    pub anchor_indices: Vec<Option<usize>>,
    pub last_timestamps_ms: Vec<u64>,
    #[serde(with = "raw_byte_buf")]
    pub node_memories_le: Vec<u8>,
    pub ext_row_lens: Vec<u16>,
    #[serde(with = "raw_byte_buf")]
    pub ext_prefix_le: Vec<u8>,
    pub edge_src: Vec<usize>,
    pub edge_dst: Vec<usize>,
    pub edge_kinds: Vec<crate::multigraph::RelationKind>,
    pub edge_weights: Vec<f32>,
    pub edge_dt_ms: Vec<f32>,
    /// `2` = 2-bit palette indices, `8` = 1-byte palette indices, `32` = raw LE `f32` bytes.
    pub topo_mode: u8,
    pub topo_palette: Vec<f32>,
    #[serde(with = "raw_byte_buf")]
    pub topo_packed: Vec<u8>,
}

/// Compact, bit-exact `"QNR2"` DTO representation of [`TransitionSample`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlimTransitionSampleDto {
    pub ego_t: SlimEgoSubgraphDto,
    pub x_t: Vec<f64>,
    pub action: CandidateActionSpec,
    pub ego_next: SlimEgoSubgraphDto,
    pub x_next: Vec<f64>,
    pub outcome: ObservedOutcomeSpec,
}

impl SlimEgoSubgraphDto {
    pub fn from_ego(ego: &EgoSubgraph) -> Self {
        let n_act = ego.node_ids.len();
        let d_ext = ego.external_feature_dim;

        let mut node_memories_le = Vec::with_capacity(ego.node_memories.len() * 4);
        for &v in &ego.node_memories {
            node_memories_le.extend_from_slice(&v.to_le_bytes());
        }

        let mut ext_row_lens = Vec::with_capacity(n_act);
        let mut ext_prefix_le = Vec::new();
        for r in 0..n_act {
            let row = &ego.external_features[r * d_ext..(r + 1) * d_ext];
            let trimmed = row
                .iter()
                .rposition(|&v| v.to_bits() != 0)
                .map_or(0, |idx| idx + 1);
            ext_row_lens.push(trimmed as u16);
            for &v in &row[..trimmed] {
                ext_prefix_le.extend_from_slice(&v.to_le_bytes());
            }
        }

        // Build lossless bit-pattern palette for `topo_bias` (up to 256 distinct values).
        let mut palette_bits: Vec<u32> = Vec::with_capacity(8);
        let mut overflow = false;
        for &v in &ego.topo_bias {
            let bits = v.to_bits();
            if !palette_bits.contains(&bits) {
                if palette_bits.len() >= 256 {
                    overflow = true;
                    break;
                }
                palette_bits.push(bits);
            }
        }

        let (topo_mode, topo_palette, topo_packed) = if overflow {
            let mut raw = Vec::with_capacity(ego.topo_bias.len() * 4);
            for &v in &ego.topo_bias {
                raw.extend_from_slice(&v.to_le_bytes());
            }
            (32u8, Vec::new(), raw)
        } else if palette_bits.len() <= 4 {
            let mut packed = vec![0u8; ego.topo_bias.len().div_ceil(4)];
            for (k, &v) in ego.topo_bias.iter().enumerate() {
                let bits = v.to_bits();
                let idx = palette_bits.iter().position(|&b| b == bits).unwrap_or(0) as u8;
                packed[k / 4] |= (idx & 0b11) << ((k % 4) * 2);
            }
            let pal = palette_bits.into_iter().map(f32::from_bits).collect();
            (2u8, pal, packed)
        } else {
            let mut packed = Vec::with_capacity(ego.topo_bias.len());
            for &v in &ego.topo_bias {
                let bits = v.to_bits();
                let idx = palette_bits.iter().position(|&b| b == bits).unwrap_or(0) as u8;
                packed.push(idx);
            }
            let pal = palette_bits.into_iter().map(f32::from_bits).collect();
            (8u8, pal, packed)
        };

        Self {
            now_ms: ego.now_ms,
            n_anchors: ego.n_anchors,
            memory_dim: ego.memory_dim,
            external_feature_dim: ego.external_feature_dim,
            node_ids: ego.node_ids.clone(),
            strata: ego.strata.clone(),
            node_kinds: ego.node_kinds.clone(),
            anchor_indices: ego.anchor_indices.clone(),
            last_timestamps_ms: ego.last_timestamps_ms.clone(),
            node_memories_le,
            ext_row_lens,
            ext_prefix_le,
            edge_src: ego.edge_src.clone(),
            edge_dst: ego.edge_dst.clone(),
            edge_kinds: ego.edge_kinds.clone(),
            edge_weights: ego.edge_weights.clone(),
            edge_dt_ms: ego.edge_dt_ms.clone(),
            topo_mode,
            topo_palette,
            topo_packed,
        }
    }

    pub fn into_ego(self) -> Result<EgoSubgraph, QnmError> {
        let n_act = self.node_ids.len();
        let expected_mem_floats = n_act * self.memory_dim;
        if self.node_memories_le.len() != expected_mem_floats * 4 {
            return Err(QnmError::DimensionMismatch {
                expected: expected_mem_floats * 4,
                actual: self.node_memories_le.len(),
                context: "SlimEgoSubgraphDto node_memories_le",
            });
        }
        let mut node_memories = Vec::with_capacity(expected_mem_floats);
        for &chunk in self.node_memories_le.as_chunks::<4>().0 {
            node_memories.push(f32::from_le_bytes(chunk));
        }

        if self.ext_row_lens.len() != n_act {
            return Err(QnmError::DimensionMismatch {
                expected: n_act,
                actual: self.ext_row_lens.len(),
                context: "SlimEgoSubgraphDto ext_row_lens",
            });
        }
        let total_ext_prefix: usize = self.ext_row_lens.iter().map(|&l| usize::from(l)).sum();
        if self.ext_prefix_le.len() != total_ext_prefix * 4 {
            return Err(QnmError::DimensionMismatch {
                expected: total_ext_prefix * 4,
                actual: self.ext_prefix_le.len(),
                context: "SlimEgoSubgraphDto ext_prefix_le",
            });
        }
        let mut external_features = vec![0.0_f32; n_act * self.external_feature_dim];
        let mut byte_cursor = 0usize;
        for (r, &len_u16) in self.ext_row_lens.iter().enumerate() {
            let row_len = usize::from(len_u16);
            if row_len > self.external_feature_dim {
                return Err(QnmError::DimensionMismatch {
                    expected: self.external_feature_dim,
                    actual: row_len,
                    context: "SlimEgoSubgraphDto ext row overflow",
                });
            }
            let row_out =
                &mut external_features[r * self.external_feature_dim..r * self.external_feature_dim + row_len];
            for slot in row_out {
                let bytes: [u8; 4] = self.ext_prefix_le[byte_cursor..byte_cursor + 4]
                    .try_into()
                    .unwrap();
                *slot = f32::from_le_bytes(bytes);
                byte_cursor += 4;
            }
        }

        let n_topo = self.n_anchors * n_act;
        let mut topo_bias = Vec::with_capacity(n_topo);
        match self.topo_mode {
            2 => {
                if self.topo_packed.len() != n_topo.div_ceil(4)
                    || (n_topo > 0 && self.topo_palette.is_empty())
                {
                    return Err(QnmError::DimensionMismatch {
                        expected: n_topo.div_ceil(4),
                        actual: self.topo_packed.len(),
                        context: "SlimEgoSubgraphDto 2-bit topo_packed",
                    });
                }
                for k in 0..n_topo {
                    let idx = usize::from((self.topo_packed[k / 4] >> ((k % 4) * 2)) & 0b11);
                    let val = *self.topo_palette.get(idx).ok_or(QnmError::DimensionMismatch {
                        expected: self.topo_palette.len(),
                        actual: idx,
                        context: "SlimEgoSubgraphDto 2-bit topo_palette index",
                    })?;
                    topo_bias.push(val);
                }
            }
            8 => {
                if self.topo_packed.len() != n_topo {
                    return Err(QnmError::DimensionMismatch {
                        expected: n_topo,
                        actual: self.topo_packed.len(),
                        context: "SlimEgoSubgraphDto 8-bit topo_packed",
                    });
                }
                for &idx_u8 in &self.topo_packed {
                    let idx = usize::from(idx_u8);
                    let val = *self.topo_palette.get(idx).ok_or(QnmError::DimensionMismatch {
                        expected: self.topo_palette.len(),
                        actual: idx,
                        context: "SlimEgoSubgraphDto 8-bit topo_palette index",
                    })?;
                    topo_bias.push(val);
                }
            }
            32 => {
                if self.topo_packed.len() != n_topo * 4 {
                    return Err(QnmError::DimensionMismatch {
                        expected: n_topo * 4,
                        actual: self.topo_packed.len(),
                        context: "SlimEgoSubgraphDto 32-bit topo_packed",
                    });
                }
                for &chunk in self.topo_packed.as_chunks::<4>().0 {
                    topo_bias.push(f32::from_le_bytes(chunk));
                }
            }
            other => {
                return Err(QnmError::InvalidGraph(format!(
                    "unsupported SlimEgoSubgraphDto topo_mode {other}"
                )));
            }
        }

        Ok(EgoSubgraph {
            now_ms: self.now_ms,
            n_anchors: self.n_anchors,
            memory_dim: self.memory_dim,
            external_feature_dim: self.external_feature_dim,
            node_ids: self.node_ids,
            strata: self.strata,
            node_kinds: self.node_kinds,
            anchor_indices: self.anchor_indices,
            last_timestamps_ms: self.last_timestamps_ms,
            node_memories,
            external_features,
            edge_src: self.edge_src,
            edge_dst: self.edge_dst,
            edge_kinds: self.edge_kinds,
            edge_weights: self.edge_weights,
            edge_dt_ms: self.edge_dt_ms,
            topo_bias,
        })
    }
}

mod raw_byte_buf {
    use serde::{Deserializer, Serializer};
    use serde::de::{Error, SeqAccess, Visitor};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct ByteBufVisitor;

        impl<'de> Visitor<'de> for ByteBufVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a raw byte buffer or sequence of u8")
            }

            fn visit_bytes<E: Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(v.to_vec())
            }

            fn visit_byte_buf<E: Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                Ok(v)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_byte_buf(ByteBufVisitor)
    }
}

impl TransitionSample {
    pub fn to_dto(&self) -> TransitionSampleDto {
        TransitionSampleDto {
            ego_t: self.ego_t.clone(),
            x_t: self.x_t.as_slice().to_vec(),
            action: self.action.clone(),
            ego_next: self.ego_next.clone(),
            x_next: self.x_next.as_slice().to_vec(),
            outcome: self.outcome,
        }
    }

    pub fn to_slim_dto(&self) -> SlimTransitionSampleDto {
        SlimTransitionSampleDto {
            ego_t: SlimEgoSubgraphDto::from_ego(&self.ego_t),
            x_t: self.x_t.as_slice().to_vec(),
            action: self.action.clone(),
            ego_next: SlimEgoSubgraphDto::from_ego(&self.ego_next),
            x_next: self.x_next.as_slice().to_vec(),
            outcome: self.outcome,
        }
    }

    pub fn from_slim_dto(dto: SlimTransitionSampleDto) -> Result<Self, QnmError> {
        let ego_t = dto.ego_t.into_ego()?;
        let ego_next = dto.ego_next.into_ego()?;
        Self::from_dto(TransitionSampleDto {
            ego_t,
            x_t: dto.x_t,
            action: dto.action,
            ego_next,
            x_next: dto.x_next,
            outcome: dto.outcome,
        })
    }

    pub fn from_dto(dto: TransitionSampleDto) -> Result<Self, QnmError> {
        let n = dto.ego_t.n_anchors;
        if dto.x_t.len() != n || dto.x_next.len() != n || dto.ego_next.n_anchors != n {
            return Err(QnmError::DimensionMismatch {
                expected: n,
                actual: dto.x_t.len().min(dto.x_next.len()),
                context: "TransitionSample::from_dto anchor dimension",
            });
        }
        if !dto.x_t.iter().all(|v| v.is_finite()) || !dto.x_next.iter().all(|v| v.is_finite()) {
            return Err(QnmError::NonFiniteState("TransitionSample::from_dto"));
        }
        Ok(Self {
            ego_t: dto.ego_t,
            x_t: DVector::from_vec(dto.x_t),
            action: dto.action,
            ego_next: dto.ego_next,
            x_next: DVector::from_vec(dto.x_next),
            outcome: dto.outcome,
        })
    }
}

/// Portable, shape-checked checkpoint payload for [`QnmWorldModel`] + [`EmaTargetEncoder`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QnmModelCheckpointDto {
    pub format_version: u32,
    pub cfg: CouplingConfig,
    pub eps0: f64,
    pub generation: u64,
    pub ema_tau: f32,
    pub model_tensors: Vec<TensorBlobDto>,
    pub ema_tensors: Vec<TensorBlobDto>,
}

/// Current portable checkpoint schema version.
pub const QNM_CHECKPOINT_FORMAT_VERSION: u32 = 1;

/// Encodes a [`CandidateActionSpec`] and its touched ego-graph nodes into $e(a_t) \in \mathbb{R}^{d_a}$.
#[derive(Debug, Clone)]
pub struct ActionEncoder<B: Backend> {
    d_ext: usize,
    d_action: usize,
    kind_emb: EmbeddingParam<B>,
    arg_proj: LinearParam<B>,
    touched_proj: LinearParam<B>,
    meta_proj: LinearParam<B>,
    out_proj: LinearParam<B>,
    norm: LayerNormParam<B>,
}

impl<B: Backend> ActionEncoder<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        Self {
            d_ext: cfg.d_ext,
            d_action: cfg.d_action,
            kind_emb: EmbeddingParam::init(NUM_ACTION_KINDS, cfg.d_action, rng, device),
            arg_proj: LinearParam::init(cfg.d_ext, cfg.d_action, rng, device),
            touched_proj: LinearParam::init(cfg.d_model, cfg.d_action, rng, device),
            meta_proj: LinearParam::init(2, cfg.d_action, rng, device),
            out_proj: LinearParam::init(cfg.d_action, cfg.d_action, rng, device),
            norm: LayerNormParam::init(cfg.d_action, device),
        }
    }

    pub fn encode_action(
        &self,
        action: &CandidateActionSpec,
        node_embeddings: &Tensor<B, 2>,
        touched_positions: &[usize],
        device: &B::Device,
    ) -> Tensor<B, 1> {
        let touched = pool_positions_or_mean(node_embeddings, touched_positions, device);
        self.encode_actions_batch(std::slice::from_ref(action), &touched, device)
            .reshape([self.d_action])
    }

    /// Encodes `C` candidate actions in a single batched `[C, d_action]` GEMM pass.
    pub fn encode_actions_batch(
        &self,
        actions: &[CandidateActionSpec],
        touched_pooled: &Tensor<B, 2>,
        device: &B::Device,
    ) -> Tensor<B, 2> {
        let n_cands = actions.len();
        let kind_ids: Vec<i64> = actions
            .iter()
            .map(|a| ActionKind::from_wire_str(&a.action_kind).as_index() as i64)
            .collect();
        let kind_t =
            Tensor::<B, 1, Int>::from_data(TensorData::new(kind_ids, [n_cands]), device);
        let k_mat = self.kind_emb.forward(kind_t);

        let mut arg_flat = Vec::with_capacity(n_cands * self.d_ext);
        let mut meta_flat = Vec::with_capacity(n_cands * 2);
        for a in actions {
            arg_flat.extend_from_slice(&adapt_feature_slice(&a.arg_embedding, self.d_ext));
            meta_flat.push(if a.mutates_state { 1.0_f32 } else { 0.0_f32 });
            meta_flat.push(hash_target_to_unit(&a.target_name));
        }

        let arg_t = Tensor::<B, 2>::from_data(
            TensorData::new(arg_flat, [n_cands, self.d_ext]),
            device,
        );
        let meta_t =
            Tensor::<B, 2>::from_data(TensorData::new(meta_flat, [n_cands, 2]), device);

        let a_mat = self.arg_proj.forward_2d(arg_t);
        let t_mat = self.touched_proj.forward_2d(touched_pooled.clone());
        let m_mat = self.meta_proj.forward_2d(meta_t);

        let combined = gelu(k_mat + a_mat + t_mat + m_mat);
        self.norm.forward_2d(self.out_proj.forward_2d(combined))
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        self.kind_emb.grad_sq_norm(grads)
            + self.arg_proj.grad_sq_norm::<B>(grads)
            + self.touched_proj.grad_sq_norm::<B>(grads)
            + self.meta_proj.grad_sq_norm::<B>(grads)
            + self.out_proj.grad_sq_norm::<B>(grads)
            + self.norm.grad_sq_norm(grads)
    }

    pub(crate) fn step_adamw(
        &mut self,
        tracker: &mut AdamWTracker<B::InnerBackend>,
        grads: &B::Gradients,
        lr: f32,
        wd: f32,
        scale: f32,
    ) where
        B: AutodiffBackend,
    {
        self.kind_emb.step_adamw(tracker, grads, lr, wd, scale);
        self.arg_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.touched_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.meta_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.out_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.norm.step_adamw(tracker, grads, lr, scale);
    }

    pub fn to_inner(&self) -> ActionEncoder<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        ActionEncoder {
            d_ext: self.d_ext,
            d_action: self.d_action,
            kind_emb: self.kind_emb.to_inner(),
            arg_proj: self.arg_proj.to_inner(),
            touched_proj: self.touched_proj.to_inner(),
            meta_proj: self.meta_proj.to_inner(),
            out_proj: self.out_proj.to_inner(),
            norm: self.norm.to_inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        self.kind_emb.export_tensors(out);
        self.arg_proj.export_tensors(out);
        self.touched_proj.export_tensors(out);
        self.meta_proj.export_tensors(out);
        self.out_proj.export_tensors(out);
        self.norm.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        self.kind_emb.restore_tensors(blobs, cursor, device)?;
        self.arg_proj.restore_tensors(blobs, cursor, device)?;
        self.touched_proj.restore_tensors(blobs, cursor, device)?;
        self.meta_proj.restore_tensors(blobs, cursor, device)?;
        self.out_proj.restore_tensors(blobs, cursor, device)?;
        self.norm.restore_tensors(blobs, cursor, device)
    }
}

/// Graph-JEPA latent transition predictor $f_\phi(H_t^{\text{ego}}, x_t, e(a_t))$ predicting
/// $(\hat{H}_{t+1}^{\text{ego}} \in \mathbb{R}^d,\; \hat{\xi}_{t+1} \in \mathbb{R}^n)$.
#[derive(Debug, Clone)]
pub struct LatentWorldPredictor<B: Backend> {
    n_generators: usize,
    fc1: LinearParam<B>,
    fc2: LinearParam<B>,
    latent_delta: LinearParam<B>,
    lift_out: LinearParam<B>,
    norm: LayerNormParam<B>,
    max_impulse: f32,
}

impl<B: Backend> LatentWorldPredictor<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let in_dim = cfg.d_model + cfg.n_generators + cfg.d_action;
        let hidden = cfg.d_model * 2;
        Self {
            n_generators: cfg.n_generators,
            fc1: LinearParam::init(in_dim, hidden, rng, device),
            fc2: LinearParam::init(hidden, hidden, rng, device),
            latent_delta: LinearParam::init(hidden, cfg.d_model, rng, device),
            lift_out: LinearParam::init(hidden, cfg.n_generators, rng, device),
            norm: LayerNormParam::init(cfg.d_model, device),
            max_impulse: 0.5,
        }
    }

    pub fn predict(
        &self,
        h_ego: &Tensor<B, 1>,
        x_core: &DVector<f64>,
        action_emb: &Tensor<B, 1>,
        device: &B::Device,
    ) -> Result<(Tensor<B, 1>, Tensor<B, 1>), QnmError> {
        let [d_model] = h_ego.dims();
        let [d_action] = action_emb.dims();
        let (next_ego, next_lift) = self.predict_batch(
            &h_ego.clone().reshape([1, d_model]),
            std::slice::from_ref(x_core),
            &action_emb.clone().reshape([1, d_action]),
            device,
        )?;
        Ok((
            next_ego.reshape([d_model]),
            next_lift.reshape([self.n_generators]),
        ))
    }

    /// Predicts $(\hat{H}_{t+1}^{\text{ego}}, \hat{\xi}_{t+1})$ for `C` parallel candidate rollouts.
    pub fn predict_batch(
        &self,
        h_ego_batch: &Tensor<B, 2>,
        x_cores: &[DVector<f64>],
        action_embs: &Tensor<B, 2>,
        device: &B::Device,
    ) -> Result<(Tensor<B, 2>, Tensor<B, 2>), QnmError> {
        let n_cands = x_cores.len();
        let mut x_flat = Vec::with_capacity(n_cands * self.n_generators);
        for x in x_cores {
            if x.len() != self.n_generators {
                return Err(QnmError::DimensionMismatch {
                    expected: self.n_generators,
                    actual: x.len(),
                    context: "LatentWorldPredictor x_core",
                });
            }
            x_flat.extend(x.iter().map(|&v| v as f32));
        }
        let x_t = Tensor::<B, 2>::from_data(
            TensorData::new(x_flat, [n_cands, self.n_generators]),
            device,
        );
        let inp = Tensor::cat(vec![h_ego_batch.clone(), x_t, action_embs.clone()], 1);
        let h1 = gelu(self.fc1.forward_2d(inp));
        let h2 = gelu(self.fc2.forward_2d(h1));
        let next_ego = self
            .norm
            .forward_2d(h_ego_batch.clone() + self.latent_delta.forward_2d(h2.clone()));
        let next_lift = self.lift_out.forward_2d(h2).tanh() * self.max_impulse;
        Ok((next_ego, next_lift))
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        self.fc1.grad_sq_norm::<B>(grads)
            + self.fc2.grad_sq_norm::<B>(grads)
            + self.latent_delta.grad_sq_norm::<B>(grads)
            + self.lift_out.grad_sq_norm::<B>(grads)
            + self.norm.grad_sq_norm(grads)
    }

    pub(crate) fn step_adamw(
        &mut self,
        tracker: &mut AdamWTracker<B::InnerBackend>,
        grads: &B::Gradients,
        lr: f32,
        wd: f32,
        scale: f32,
    ) where
        B: AutodiffBackend,
    {
        self.fc1.step_adamw(tracker, grads, lr, wd, scale);
        self.fc2.step_adamw(tracker, grads, lr, wd, scale);
        self.latent_delta.step_adamw(tracker, grads, lr, wd, scale);
        self.lift_out.step_adamw(tracker, grads, lr, wd, scale);
        self.norm.step_adamw(tracker, grads, lr, scale);
    }

    pub fn to_inner(&self) -> LatentWorldPredictor<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        LatentWorldPredictor {
            n_generators: self.n_generators,
            fc1: self.fc1.to_inner(),
            fc2: self.fc2.to_inner(),
            latent_delta: self.latent_delta.to_inner(),
            lift_out: self.lift_out.to_inner(),
            norm: self.norm.to_inner(),
            max_impulse: self.max_impulse,
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        self.fc1.export_tensors(out);
        self.fc2.export_tensors(out);
        self.latent_delta.export_tensors(out);
        self.lift_out.export_tensors(out);
        self.norm.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        self.fc1.restore_tensors(blobs, cursor, device)?;
        self.fc2.restore_tensors(blobs, cursor, device)?;
        self.latent_delta.restore_tensors(blobs, cursor, device)?;
        self.lift_out.restore_tensors(blobs, cursor, device)?;
        self.norm.restore_tensors(blobs, cursor, device)
    }
}

/// 5-Metric operational cost head $g_\phi(\hat{H}_{t+1}^{\text{ego}}, \hat{x}_{t+1})$
/// (`QNM-BRIDGE-SPEC.md` §3.4):
/// `[norm_latency_raw, failure_logit, resource_raw, budget_raw, guardian_block_logit]`.
#[derive(Debug, Clone)]
pub struct OperationalCostHead<B: Backend> {
    n_generators: usize,
    fc1: LinearParam<B>,
    fc2: LinearParam<B>,
}

impl<B: Backend> OperationalCostHead<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let in_dim = cfg.d_model + cfg.n_generators;
        Self {
            n_generators: cfg.n_generators,
            fc1: LinearParam::init(in_dim, cfg.d_model, rng, device),
            fc2: LinearParam::init(cfg.d_model, NUM_COST_METRICS, rng, device),
        }
    }

    pub fn forward_raw(
        &self,
        h_next: &Tensor<B, 1>,
        x_next: &DVector<f64>,
        device: &B::Device,
    ) -> Result<Tensor<B, 1>, QnmError> {
        if x_next.len() != self.n_generators {
            return Err(QnmError::DimensionMismatch {
                expected: self.n_generators,
                actual: x_next.len(),
                context: "OperationalCostHead x_next",
            });
        }
        let x_f32: Vec<f32> = x_next.iter().map(|&v| v as f32).collect();
        let x_t = Tensor::<B, 1>::from_data(TensorData::new(x_f32, [self.n_generators]), device);
        let inp = Tensor::cat(vec![h_next.clone(), x_t], 0);
        let hidden = gelu(self.fc1.forward_1d(inp));
        Ok(self.fc2.forward_1d(hidden))
    }

    pub fn predict_metrics(
        &self,
        h_next: &Tensor<B, 1>,
        x_next: &DVector<f64>,
        device: &B::Device,
    ) -> Result<OperationalCostMetrics, QnmError> {
        let raw = self.forward_raw(h_next, x_next, device)?;
        let vals = tensor_to_f32_vec(&raw);
        Ok(Self::decode_raw_slice(&vals))
    }

    /// Evaluates 5-metric operational cost predictions across `C` candidate rollouts in one batch.
    pub fn predict_metrics_batch(
        &self,
        h_next_batch: &Tensor<B, 2>,
        x_next_batch: &[DVector<f64>],
        device: &B::Device,
    ) -> Result<Vec<OperationalCostMetrics>, QnmError> {
        let n_cands = x_next_batch.len();
        let mut x_flat = Vec::with_capacity(n_cands * self.n_generators);
        for x in x_next_batch {
            if x.len() != self.n_generators {
                return Err(QnmError::DimensionMismatch {
                    expected: self.n_generators,
                    actual: x.len(),
                    context: "OperationalCostHead x_next",
                });
            }
            x_flat.extend(x.iter().map(|&v| v as f32));
        }
        let x_t = Tensor::<B, 2>::from_data(
            TensorData::new(x_flat, [n_cands, self.n_generators]),
            device,
        );
        let inp = Tensor::cat(vec![h_next_batch.clone(), x_t], 1);
        let raw = self.fc2.forward_2d(gelu(self.fc1.forward_2d(inp)));
        let vals = tensor_to_f32_vec(&raw);
        Ok((0..n_cands)
            .map(|c| {
                Self::decode_raw_slice(&vals[c * NUM_COST_METRICS..(c + 1) * NUM_COST_METRICS])
            })
            .collect())
    }

    pub fn decode_raw_slice(raw: &[f32]) -> OperationalCostMetrics {
        debug_assert_eq!(raw.len(), NUM_COST_METRICS);
        OperationalCostMetrics {
            predicted_latency_ms: softplus_f32(raw[0]) * LATENCY_MS_SCALE,
            predicted_failure_prob: sigmoid_f32(raw[1]),
            predicted_resource_pressure: softplus_f32(raw[2]),
            predicted_swarm_budget_burn: softplus_f32(raw[3]),
            predicted_guardian_block_prob: sigmoid_f32(raw[4]),
        }
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        self.fc1.grad_sq_norm::<B>(grads) + self.fc2.grad_sq_norm::<B>(grads)
    }

    pub(crate) fn step_adamw(
        &mut self,
        tracker: &mut AdamWTracker<B::InnerBackend>,
        grads: &B::Gradients,
        lr: f32,
        wd: f32,
        scale: f32,
    ) where
        B: AutodiffBackend,
    {
        self.fc1.step_adamw(tracker, grads, lr, wd, scale);
        self.fc2.step_adamw(tracker, grads, lr, wd, scale);
    }

    pub fn to_inner(&self) -> OperationalCostHead<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        OperationalCostHead {
            n_generators: self.n_generators,
            fc1: self.fc1.to_inner(),
            fc2: self.fc2.to_inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        self.fc1.export_tensors(out);
        self.fc2.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        self.fc1.restore_tensors(blobs, cursor, device)?;
        self.fc2.restore_tensors(blobs, cursor, device)
    }
}

/// Complete online/active neuro-geometric QNM world model $(\theta, \phi)$.
#[derive(Debug, Clone)]
pub struct QnmWorldModel<B: Backend> {
    pub cfg: CouplingConfig,
    /// Baseline kinetic metric weight $\varepsilon_0$ (`1.0` per `QNM-BRIDGE-SPEC.md` §3.3.3).
    pub eps0: f64,
    /// Monotonically increasing checkpoint generation counter.
    pub generation: u64,
    pub encoder: CouplingEncoder<B>,
    pub potential: ConditionedPotential<B>,
    pub lift_head: ImpulseLiftHead<B>,
    pub probe_head: ForceProbeHead<B>,
    pub action_encoder: ActionEncoder<B>,
    pub predictor: LatentWorldPredictor<B>,
    pub cost_head: OperationalCostHead<B>,
}

impl<B: Backend> QnmWorldModel<B> {
    pub fn init(cfg: CouplingConfig, seed: u64, device: &B::Device) -> Self {
        let mut rng = DeterministicRng::new(seed);
        let encoder = CouplingEncoder::init(cfg.clone(), &mut rng, device);
        let potential = ConditionedPotential::init(&cfg, &mut rng, device);
        let lift_head = ImpulseLiftHead::init(&cfg, &mut rng, device);
        let probe_head = ForceProbeHead::init(&cfg, &mut rng, device);
        let action_encoder = ActionEncoder::init(&cfg, &mut rng, device);
        let predictor = LatentWorldPredictor::init(&cfg, &mut rng, device);
        let cost_head = OperationalCostHead::init(&cfg, &mut rng, device);

        Self {
            cfg,
            eps0: 1.0,
            generation: 0,
            encoder,
            potential,
            lift_head,
            probe_head,
            action_encoder,
            predictor,
            cost_head,
        }
    }

    /// Strips autodiff tracking wrapper for lock-free hot-path inference publication (`ArcSwap`).
    pub fn to_inner(&self) -> QnmWorldModel<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        QnmWorldModel {
            cfg: self.cfg.clone(),
            eps0: self.eps0,
            generation: self.generation,
            encoder: self.encoder.to_inner(),
            potential: self.potential.to_inner(),
            lift_head: self.lift_head.to_inner(),
            probe_head: self.probe_head.to_inner(),
            action_encoder: self.action_encoder.to_inner(),
            predictor: self.predictor.to_inner(),
            cost_head: self.cost_head.to_inner(),
        }
    }

    /// Exports all model parameters (and optional EMA target encoder parameters) into a
    /// portable, shape-tagged [`QnmModelCheckpointDto`].
    pub fn export_checkpoint_dto(
        &self,
        ema: Option<&EmaTargetEncoder<B>>,
    ) -> QnmModelCheckpointDto {
        let mut model_tensors = Vec::new();
        self.encoder.export_tensors(&mut model_tensors);
        self.potential.export_tensors(&mut model_tensors);
        self.lift_head.export_tensors(&mut model_tensors);
        self.probe_head.export_tensors(&mut model_tensors);
        self.action_encoder.export_tensors(&mut model_tensors);
        self.predictor.export_tensors(&mut model_tensors);
        self.cost_head.export_tensors(&mut model_tensors);

        let mut ema_tensors = Vec::new();
        let ema_tau = match ema {
            Some(target) => {
                target.target_encoder.export_tensors(&mut ema_tensors);
                target.tau
            }
            None => DEFAULT_EMA_TAU,
        };

        QnmModelCheckpointDto {
            format_version: QNM_CHECKPOINT_FORMAT_VERSION,
            cfg: self.cfg.clone(),
            eps0: self.eps0,
            generation: self.generation,
            ema_tau,
            model_tensors,
            ema_tensors,
        }
    }

    /// Reconstructs a [`QnmWorldModel`] and [`EmaTargetEncoder`] from a [`QnmModelCheckpointDto`],
    /// validating schema version, dimensions against `expected_cfg`, tensor shapes, and finiteness.
    pub fn from_checkpoint_dto(
        dto: &QnmModelCheckpointDto,
        expected_cfg: &CouplingConfig,
        device: &B::Device,
    ) -> Result<(Self, EmaTargetEncoder<B>), QnmError> {
        if dto.format_version != QNM_CHECKPOINT_FORMAT_VERSION {
            return Err(QnmError::InvalidWeightTable(format!(
                "unsupported checkpoint format_version {}, expected {QNM_CHECKPOINT_FORMAT_VERSION}",
                dto.format_version
            )));
        }
        if &dto.cfg != expected_cfg {
            return Err(QnmError::InvalidWeightTable(
                "checkpoint CouplingConfig does not match sealed algebra configuration".to_string(),
            ));
        }
        if !dto.eps0.is_finite() || dto.eps0 <= 0.0 {
            return Err(QnmError::NonFiniteState("checkpoint eps0"));
        }

        let mut model = Self::init(dto.cfg.clone(), 0, device);
        model.eps0 = dto.eps0;
        model.generation = dto.generation;

        let mut cursor = 0usize;
        model
            .encoder
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        model
            .potential
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        model
            .lift_head
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        model
            .probe_head
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        model
            .action_encoder
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        model
            .predictor
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        model
            .cost_head
            .restore_tensors(&dto.model_tensors, &mut cursor, device)?;
        if cursor != dto.model_tensors.len() {
            return Err(QnmError::DimensionMismatch {
                expected: cursor,
                actual: dto.model_tensors.len(),
                context: "checkpoint model_tensors count",
            });
        }

        let mut ema = EmaTargetEncoder::from_online(&model.encoder, dto.ema_tau);
        if !dto.ema_tensors.is_empty() {
            let mut ema_cursor = 0usize;
            ema.target_encoder
                .restore_tensors(&dto.ema_tensors, &mut ema_cursor, device)?;
            if ema_cursor != dto.ema_tensors.len() {
                return Err(QnmError::DimensionMismatch {
                    expected: ema_cursor,
                    actual: dto.ema_tensors.len(),
                    context: "checkpoint ema_tensors count",
                });
            }
            // Detach restored EMA tensors from autodiff
            ema.target_encoder
                .ema_update_from(&ema.target_encoder.clone(), 1.0);
        }

        Ok((model, ema))
    }

    fn total_grad_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        let sq = self.encoder.grad_sq_norm(grads)
            + self.potential.grad_sq_norm(grads)
            + self.lift_head.grad_sq_norm(grads)
            + self.probe_head.grad_sq_norm(grads)
            + self.action_encoder.grad_sq_norm(grads)
            + self.predictor.grad_sq_norm(grads)
            + self.cost_head.grad_sq_norm(grads);
        sq.max(0.0).sqrt()
    }

    fn step_adamw(
        &mut self,
        tracker: &mut AdamWTracker<B::InnerBackend>,
        grads: &B::Gradients,
        lr: f32,
        wd: f32,
        scale: f32,
    ) where
        B: AutodiffBackend,
    {
        tracker.begin_step();
        self.encoder.step_adamw(tracker, grads, lr, wd, scale);
        self.potential.step_adamw(tracker, grads, lr, wd, scale);
        self.lift_head.step_adamw(tracker, grads, lr, wd, scale);
        self.probe_head.step_adamw(tracker, grads, lr, wd, scale);
        self.action_encoder.step_adamw(tracker, grads, lr, wd, scale);
        self.predictor.step_adamw(tracker, grads, lr, wd, scale);
        self.cost_head.step_adamw(tracker, grads, lr, wd, scale);
    }
}

/// Detached Exponential-Moving-Average target encoder ($\tau_{\text{EMA}} = 0.996$) preventing
/// Graph-JEPA target drift and trivial representation collapse (`QNM-BRIDGE-SPEC.md` §3.4).
#[derive(Debug, Clone)]
pub struct EmaTargetEncoder<B: Backend> {
    tau: f32,
    target_encoder: CouplingEncoder<B>,
}

impl<B: Backend> EmaTargetEncoder<B> {
    pub fn from_online(online: &CouplingEncoder<B>, tau: f32) -> Self {
        let mut target_encoder = online.clone();
        // Force an immediate `tau = 0.0` copy so every parameter tensor is detached from autodiff.
        target_encoder.ema_update_from(online, 0.0);
        Self {
            tau: tau.clamp(0.0, 0.99999),
            target_encoder,
        }
    }

    pub const fn tau(&self) -> f32 {
        self.tau
    }

    pub const fn encoder(&self) -> &CouplingEncoder<B> {
        &self.target_encoder
    }

    /// Updates $\phi_{\text{target}} \leftarrow \tau \phi_{\text{target}} + (1 - \tau) \phi_{\text{online}}$.
    pub fn update(&mut self, online: &CouplingEncoder<B>) {
        self.target_encoder.ema_update_from(online, self.tau);
    }

    /// Encodes `(ego, x_core)` with all returned tensors detached from reverse-mode autodiff.
    pub fn encode_detached(
        &self,
        ego: &EgoSubgraph,
        x_core: &DVector<f64>,
        device: &B::Device,
    ) -> Result<EncodedEgoState<B>, QnmError> {
        let enc = self.target_encoder.encode(ego, x_core, device)?;
        Ok(EncodedEgoState {
            node_embeddings: enc.node_embeddings.detach(),
            attention_weights: enc.attention_weights.detach(),
            generator_context: enc.generator_context.detach(),
            ego_latent: enc.ego_latent.detach(),
        })
    }

    pub fn to_inner(&self) -> EmaTargetEncoder<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        EmaTargetEncoder {
            tau: self.tau,
            target_encoder: self.target_encoder.to_inner(),
        }
    }
}

/// Loss weights and optimizer hyperparameters for Shadow Learner Graph-JEPA updates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ShadowLossConfig {
    pub jepa_weight: f32,
    pub cost_weight: f32,
    pub hamiltonian_weight: f32,
    pub variance_weight: f32,
    /// Minimum per-feature standard deviation floor $\gamma_{\text{std}}$ across mini-batch latents.
    pub variance_std_floor: f32,
    /// Target upper bound for $U_\theta(x_{t+1}, Z_{t+1})$ on clean succeeded transitions.
    pub clean_energy_ceiling: f32,
    /// Target lower bound for $U_\theta(x_{t+1}, Z_{t+1})$ on failed or Guardian-blocked transitions.
    pub unsafe_energy_floor: f32,
    /// Contrastive margin separating unsafe minus clean $U_\theta$ values within a batch.
    pub contrastive_energy_margin: f32,
    pub learning_rate: f32,
    pub weight_decay: f32,
    pub max_grad_norm: f32,
}

impl Default for ShadowLossConfig {
    fn default() -> Self {
        Self {
            jepa_weight: 1.0,
            cost_weight: 1.0,
            hamiltonian_weight: 1.0,
            variance_weight: 1.5,
            variance_std_floor: 0.35,
            clean_energy_ceiling: 0.35,
            unsafe_energy_floor: 1.35,
            contrastive_energy_margin: 0.75,
            learning_rate: 2.5e-3,
            weight_decay: 1e-4,
            max_grad_norm: 2.0,
        }
    }
}

/// Scalar loss & latent-health diagnostics from one Shadow Learner batch evaluation or step.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ShadowLossBreakdown {
    pub total_loss: f32,
    pub jepa_loss: f32,
    pub cost_loss: f32,
    pub hamiltonian_loss: f32,
    pub variance_loss: f32,
    /// Holdout gate objective (`jepa_weight * jepa_loss + cost_weight * cost_loss`).
    pub holdout_jepa_cost_loss: f32,
    pub mean_clean_potential: Option<f32>,
    pub mean_unsafe_potential: Option<f32>,
    /// Minimum per-dimension standard deviation across batch online ego-latents.
    pub min_latent_std: f32,
    /// Mean per-dimension standard deviation across batch online ego-latents.
    pub mean_latent_std: f32,
    pub grad_norm: f32,
}

/// Online/Shadow optimizer managing AdamW moments and coordinated EMA target updates.
#[derive(Debug, Clone)]
pub struct ShadowTrainer<B: AutodiffBackend> {
    pub config: ShadowLossConfig,
    tracker: AdamWTracker<B::InnerBackend>,
}

impl<B: AutodiffBackend> ShadowTrainer<B> {
    pub fn new(config: ShadowLossConfig) -> Self {
        Self {
            config,
            tracker: AdamWTracker::new(),
        }
    }

    /// Executes one reverse-mode autodiff + clipped AdamW + EMA target update step over `batch`.
    pub fn train_step(
        &mut self,
        model: &mut QnmWorldModel<B>,
        ema_target: &mut EmaTargetEncoder<B>,
        batch: &[TransitionSample],
        device: &B::Device,
    ) -> Result<ShadowLossBreakdown, QnmError> {
        let (total_tensor, mut breakdown) =
            compute_shadow_loss_graph(model, ema_target, batch, &self.config, device)?;
        let grads = total_tensor.backward();
        let grad_norm = model.total_grad_norm(&grads);
        let clip_scale = if grad_norm > self.config.max_grad_norm && grad_norm.is_finite() {
            self.config.max_grad_norm / grad_norm
        } else {
            1.0
        };
        model.step_adamw(
            &mut self.tracker,
            &grads,
            self.config.learning_rate,
            self.config.weight_decay,
            clip_scale,
        );
        ema_target.update(&model.encoder);
        model.generation += 1;
        breakdown.grad_norm = grad_norm;
        Ok(breakdown)
    }
}

/// Evaluates the full Graph-JEPA + cost + contrastive Hamiltonian + variance-floor objective
/// without mutating weights (works on any `Backend`, including non-autodiff inner backends).
pub fn evaluate_shadow_loss<B: Backend>(
    model: &QnmWorldModel<B>,
    ema_target: &EmaTargetEncoder<B>,
    batch: &[TransitionSample],
    cfg: &ShadowLossConfig,
    device: &B::Device,
) -> Result<ShadowLossBreakdown, QnmError> {
    let (_, breakdown) = compute_shadow_loss_graph(model, ema_target, batch, cfg, device)?;
    Ok(breakdown)
}

fn compute_shadow_loss_graph<B: Backend>(
    model: &QnmWorldModel<B>,
    ema_target: &EmaTargetEncoder<B>,
    batch: &[TransitionSample],
    cfg: &ShadowLossConfig,
    device: &B::Device,
) -> Result<(Tensor<B, 1>, ShadowLossBreakdown), QnmError> {
    if batch.is_empty() {
        return Err(QnmError::InvalidGraph(
            "Shadow loss batch must contain at least one TransitionSample".to_string(),
        ));
    }

    let b_len = batch.len();
    let d_model = model.cfg.d_model;
    let n_gen = model.cfg.n_generators;

    let mut jepa_acc = Tensor::<B, 1>::zeros([1], device);
    let mut cost_acc = Tensor::<B, 1>::zeros([1], device);
    let mut lift_reg_acc = Tensor::<B, 1>::zeros([1], device);

    let mut online_latents: Vec<Tensor<B, 2>> = Vec::with_capacity(b_len * 2);
    let mut clean_potentials: Vec<Tensor<B, 1>> = Vec::new();
    let mut unsafe_potentials: Vec<Tensor<B, 1>> = Vec::new();

    for sample in batch {
        let enc_t = model.encoder.encode(&sample.ego_t, &sample.x_t, device)?;
        let enc_next_online = model
            .encoder
            .encode(&sample.ego_next, &sample.x_next, device)?;
        let enc_next_target =
            ema_target.encode_detached(&sample.ego_next, &sample.x_next, device)?;

        online_latents.push(enc_t.ego_latent.clone().reshape([1, d_model]));
        online_latents.push(enc_next_online.ego_latent.clone().reshape([1, d_model]));

        let touched_pos: Vec<usize> = sample
            .action
            .touched_node_ids
            .iter()
            .filter_map(|id| sample.ego_t.node_position(id))
            .collect();

        let action_emb = model.action_encoder.encode_action(
            &sample.action,
            &enc_t.node_embeddings,
            &touched_pos,
            device,
        );
        let (pred_h_next, pred_xi) =
            model
                .predictor
                .predict(&enc_t.ego_latent, &sample.x_t, &action_emb, device)?;

        // 1. Pseudo-Huber (C^inf Smooth-L1) JEPA latent loss against detached EMA target
        let latent_diff = pred_h_next.clone() - enc_next_target.ego_latent;
        let sample_jepa = pseudo_huber_mean(latent_diff);
        jepa_acc = jepa_acc + sample_jepa;

        // Gentle L2 regularization tying ImpulseLiftHead and predictor lift together
        let delta_xi = model
            .lift_head
            .forward_lift_tensor(&enc_next_online, &[], device);
        let xi_diff = pred_xi - delta_xi;
        lift_reg_acc = lift_reg_acc + (xi_diff.clone() * xi_diff).mean() * 0.05;

        // 2. 5-metric operational cost loss (Pseudo-Huber continuous + stabilized BCE logits)
        let raw_cost = model
            .cost_head
            .forward_raw(&pred_h_next, &sample.x_next, device)?;
        let lat_raw = raw_cost.clone().slice(0..1);
        let fail_logit = raw_cost.clone().slice(1..2);
        let res_raw = raw_cost.clone().slice(2..3);
        let bud_raw = raw_cost.clone().slice(3..4);
        let block_logit = raw_cost.slice(4..5);

        let lat_target = sample.outcome.observed_latency_ms.max(0.0) / LATENCY_MS_SCALE;
        let res_target = sample.outcome.resource_delta.max(0.0);
        let bud_target = sample.outcome.swarm_budget_delta.max(0.0);
        let fail_target = if sample.outcome.succeeded { 0.0 } else { 1.0 };
        let block_target = if sample.outcome.guardian_blocked {
            1.0
        } else {
            0.0
        };

        let c_lat = pseudo_huber_mean(softplus(lat_raw, 1.0) - lat_target);
        let c_res = pseudo_huber_mean(softplus(res_raw, 1.0) - res_target);
        let c_bud = pseudo_huber_mean(softplus(bud_raw, 1.0) - bud_target);
        let c_fail = bce_with_logits_1d(fail_logit, fail_target);
        let c_block = bce_with_logits_1d(block_logit, block_target);
        cost_acc = cost_acc + (c_lat + c_res + c_bud + c_fail + c_block) * 0.2;

        // 3. Conditioned potential U_theta(x_{t+1}, Z_{t+1}) contrastive shaping
        let x_next_f32: Vec<f32> = sample.x_next.iter().map(|&v| v as f32).collect();
        let x_next_t =
            Tensor::<B, 1>::from_data(TensorData::new(x_next_f32, [n_gen]), device);
        let u_val = model
            .potential
            .forward_single(x_next_t, &enc_next_online.generator_context);
        if sample.outcome.succeeded && !sample.outcome.guardian_blocked {
            clean_potentials.push(u_val);
        } else {
            unsafe_potentials.push(u_val);
        }
    }

    let inv_b = 1.0 / (b_len as f32);
    let jepa_loss_t = (jepa_acc + lift_reg_acc) * inv_b;
    let cost_loss_t = cost_acc * inv_b;

    // Contrastive Hamiltonian margin loss
    let mut ham_loss_t = Tensor::<B, 1>::zeros([1], device);
    let mean_clean = if !clean_potentials.is_empty() {
        let cat = Tensor::cat(clean_potentials, 0);
        let m = cat.clone().mean();
        let excess = relu(cat - cfg.clean_energy_ceiling);
        ham_loss_t = ham_loss_t + (excess.clone() * excess).mean();
        Some(m)
    } else {
        None
    };

    let mean_unsafe = if !unsafe_potentials.is_empty() {
        let cat = Tensor::cat(unsafe_potentials, 0);
        let m = cat.clone().mean();
        let deficit = relu(cat * (-1.0) + cfg.unsafe_energy_floor);
        ham_loss_t = ham_loss_t + (deficit.clone() * deficit).mean();
        Some(m)
    } else {
        None
    };

    if let (Some(u_clean), Some(u_unsafe)) = (&mean_clean, &mean_unsafe) {
        let pair_hinge = relu((u_clean.clone() - u_unsafe.clone()) + cfg.contrastive_energy_margin);
        ham_loss_t = ham_loss_t + pair_hinge;
    }

    // 4. VICReg per-feature variance floor across batch online latents [2*B, d_model]
    let latent_mat = Tensor::cat(online_latents, 0);
    let [n_rows, _] = latent_mat.dims();
    let (var_loss_t, min_std, mean_std) = if n_rows >= 2 {
        let mean_row = latent_mat.clone().mean_dim(0);
        let centered = latent_mat - mean_row;
        let var_per_dim = (centered.clone() * centered)
            .sum_dim(0)
            .reshape([d_model])
            / ((n_rows - 1) as f32);
        let std_per_dim = (var_per_dim + 1e-4).sqrt();
        let std_vals = tensor_to_f32_vec(&std_per_dim);
        let min_s = std_vals.iter().copied().fold(f32::INFINITY, f32::min);
        let mean_s = std_vals.iter().sum::<f32>() / (std_vals.len().max(1) as f32);
        let hinge = relu(std_per_dim * (-1.0) + cfg.variance_std_floor)
            .mean()
            .reshape([1]);
        (hinge, min_s, mean_s)
    } else {
        (Tensor::<B, 1>::zeros([1], device), 0.0, 0.0)
    };

    let total_t = jepa_loss_t.clone() * cfg.jepa_weight
        + cost_loss_t.clone() * cfg.cost_weight
        + ham_loss_t.clone() * cfg.hamiltonian_weight
        + var_loss_t.clone() * cfg.variance_weight;

    let jepa_s = tensor_to_f32_vec(&jepa_loss_t)[0];
    let cost_s = tensor_to_f32_vec(&cost_loss_t)[0];
    let ham_s = tensor_to_f32_vec(&ham_loss_t)[0];
    let var_s = tensor_to_f32_vec(&var_loss_t)[0];
    let total_s = tensor_to_f32_vec(&total_t)[0];

    let breakdown = ShadowLossBreakdown {
        total_loss: total_s,
        jepa_loss: jepa_s,
        cost_loss: cost_s,
        hamiltonian_loss: ham_s,
        variance_loss: var_s,
        holdout_jepa_cost_loss: cfg.jepa_weight * jepa_s + cfg.cost_weight * cost_s,
        mean_clean_potential: mean_clean.map(|t| tensor_to_f32_vec(&t)[0]),
        mean_unsafe_potential: mean_unsafe.map(|t| tensor_to_f32_vec(&t)[0]),
        min_latent_std: min_std,
        mean_latent_std: mean_std,
        grad_norm: 0.0,
    };

    Ok((total_t, breakdown))
}

/// Configuration for the 3-stage Shadow Learner [`InvariantGate`] (`QNM-BRIDGE-SPEC.md` §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InvariantGateConfig {
    /// Number of unprojected rollout steps per anchor case (`64`).
    pub rollout_steps: usize,
    /// Symplectic integration step size (`0.01`).
    pub dt: f64,
    /// Maximum tolerated Casimir / leaf residual across all 64 steps (`1e-10`).
    pub max_psi_residual: f64,
    /// Maximum Picard iterations permitted per midpoint step (`16`, calibrated for 480+ unweighted generators).
    pub max_midpoint_iters: usize,
    /// Implicit-midpoint convergence threshold (`1e-12`).
    pub midpoint_tol: f64,
    /// Maximum tolerated holdout JEPA + cost loss ratio relative to active baseline (`1.02`).
    pub max_loss_ratio: f64,
}

impl Default for InvariantGateConfig {
    fn default() -> Self {
        Self {
            rollout_steps: 64,
            dt: 0.01,
            max_psi_residual: 1e-10,
            max_midpoint_iters: 16,
            midpoint_tol: 1e-12,
            max_loss_ratio: 1.02,
        }
    }
}

/// Single 64-step dynamical anchor case inside an [`AnchorValidationSet`].
#[derive(Debug, Clone)]
pub struct AnchorRolloutCase {
    pub label: String,
    pub ego: EgoSubgraph,
    pub initial_state: DVector<f64>,
    /// Optional candidate charge snapshot $w$ accompanying the checkpoint (verified against `alg.w_seal()`).
    pub candidate_charge: Option<Vec<f64>>,
    /// Optional sealed reference vertex-nullspace invariant $\psi_{\ker,0}$ (defaults to `alg.vertex_casimir_coords(&initial_state)`).
    pub expected_vertex_casimir: Option<DVector<f64>>,
}

/// Protected anchor validation set guarding `ArcSwap` shadow-to-active promotion.
#[derive(Debug, Clone)]
pub struct AnchorValidationSet {
    pub rollout_cases: Vec<AnchorRolloutCase>,
    pub holdout_transitions: Vec<TransitionSample>,
}

/// Structured reason explaining why [`InvariantGate`] blocked a candidate shadow checkpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GateRejection {
    EmptyValidationSet,
    CasimirDrift {
        case_label: String,
        step: usize,
        psi_residual: f64,
        limit: f64,
    },
    MidpointStiffness {
        case_label: String,
        step: usize,
        iterations: usize,
        initial_residual: f64,
        residual: f64,
    },
    HoldoutLossRegression {
        candidate_loss: f32,
        active_loss: f32,
        ratio: f64,
        max_ratio: f64,
    },
}

/// Complete outcome returned by [`InvariantGate::validate_candidate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateVerdict {
    pub accepted: bool,
    pub max_psi_residual: f64,
    pub max_midpoint_iters_observed: usize,
    pub first_step_initial_residual: f64,
    pub max_step_residual_observed: f64,
    pub candidate_holdout_loss: f32,
    pub active_holdout_loss: f32,
    pub rejection: Option<GateRejection>,
}

/// 3-Stage Invariant Gate blocking ill-conditioned, Casimir-drifting, or regressed shadow models
/// prior to `ArcSwap` hot-path publication (`QNM-BRIDGE-SPEC.md` §3.4).
#[derive(Debug, Clone, Copy, Default)]
pub struct InvariantGate {
    config: InvariantGateConfig,
}

impl InvariantGate {
    pub const fn new(config: InvariantGateConfig) -> Self {
        Self { config }
    }

    pub const fn config(&self) -> &InvariantGateConfig {
        &self.config
    }

    #[expect(clippy::too_many_arguments, reason = "the check takes the candidate, what it is held against and how, each of which a caller names")]
    pub fn validate_candidate<B: Backend>(
        &self,
        alg: &GraphPoissonAlgebra,
        candidate: &QnmWorldModel<B>,
        candidate_ema: &EmaTargetEncoder<B>,
        active_holdout_loss: f32,
        anchors: &AnchorValidationSet,
        loss_cfg: &ShadowLossConfig,
        device: &B::Device,
    ) -> Result<GateVerdict, QnmError> {
        if anchors.rollout_cases.is_empty() || anchors.holdout_transitions.is_empty() {
            return Ok(GateVerdict {
                accepted: false,
                max_psi_residual: 0.0,
                max_midpoint_iters_observed: 0,
                first_step_initial_residual: 0.0,
                max_step_residual_observed: 0.0,
                candidate_holdout_loss: f32::NAN,
                active_holdout_loss,
                rejection: Some(GateRejection::EmptyValidationSet),
            });
        }

        // Unprojected midpoint integrator: candidate must stay on leaf & converge in <= k_max natively!
        let integrator = MidpointIntegrator::new(MidpointConfig {
            max_iter: self.config.max_midpoint_iters,
            tol: self.config.midpoint_tol,
            damping: 1.0,
            newton_fallback: false,
            max_newton_iter: 0,
            leaf_projection_threshold: None,
        });

        let mut max_psi_obs = 0.0_f64;
        let mut max_iters_obs = 0usize;
        let mut first_r0_obs: Option<f64> = None;
        let mut max_res_obs = 0.0_f64;

        for case in &anchors.rollout_cases {
            let charge_drift = match &case.candidate_charge {
                Some(w) => alg.charge_deviation(w)?,
                None => 0.0,
            };
            if charge_drift > self.config.max_psi_residual {
                return Ok(GateVerdict {
                    accepted: false,
                    max_psi_residual: charge_drift,
                    max_midpoint_iters_observed: max_iters_obs,
                    first_step_initial_residual: first_r0_obs.unwrap_or(0.0),
                    max_step_residual_observed: max_res_obs,
                    candidate_holdout_loss: f32::NAN,
                    active_holdout_loss,
                    rejection: Some(GateRejection::CasimirDrift {
                        case_label: case.label.clone(),
                        step: 0,
                        psi_residual: charge_drift,
                        limit: self.config.max_psi_residual,
                    }),
                });
            }

            let psi_ker_0 = match &case.expected_vertex_casimir {
                Some(expected) => {
                    if expected.len() != alg.vertex_casimir_dim() {
                        return Err(QnmError::DimensionMismatch {
                            expected: alg.vertex_casimir_dim(),
                            actual: expected.len(),
                            context: "AnchorRolloutCase expected_vertex_casimir",
                        });
                    }
                    expected.clone()
                }
                None => alg.vertex_casimir_coords(&case.initial_state),
            };

            let encoded = candidate
                .encoder
                .encode(&case.ego, &case.initial_state, device)?;
            let frozen_u = candidate
                .potential
                .snapshot_f64(&encoded.generator_context)?;
            let xi = candidate.lift_head.compute_lift_f64(&encoded, &[], device);
            let h_eff = EffectiveHamiltonian::new(alg.m_seal_diag().clone(), candidate.eps0)
                .with_potential(&frozen_u)
                .with_impulse_lift(xi);

            let mut x_curr = case.initial_state.clone();
            for step in 1..=self.config.rollout_steps {
                let outcome = match integrator.step_graph(
                    alg,
                    &h_eff,
                    &x_curr,
                    self.config.dt,
                    Some(&psi_ker_0),
                ) {
                    Ok(out) => out,
                    Err(QnmError::MidpointNonConvergence {
                        max_iter,
                        initial_residual,
                        residual,
                        ..
                    }) => {
                        let r0 = *first_r0_obs.get_or_insert(initial_residual);
                        return Ok(GateVerdict {
                            accepted: false,
                            max_psi_residual: max_psi_obs,
                            max_midpoint_iters_observed: max_iter,
                            first_step_initial_residual: r0,
                            max_step_residual_observed: max_res_obs.max(residual),
                            candidate_holdout_loss: f32::NAN,
                            active_holdout_loss,
                            rejection: Some(GateRejection::MidpointStiffness {
                                case_label: case.label.clone(),
                                step,
                                iterations: max_iter,
                                initial_residual,
                                residual,
                            }),
                        });
                    }
                    Err(QnmError::NonFiniteState(_)) => {
                        return Ok(GateVerdict {
                            accepted: false,
                            max_psi_residual: max_psi_obs,
                            max_midpoint_iters_observed: self.config.max_midpoint_iters,
                            first_step_initial_residual: first_r0_obs.unwrap_or(f64::INFINITY),
                            max_step_residual_observed: f64::INFINITY,
                            candidate_holdout_loss: f32::NAN,
                            active_holdout_loss,
                            rejection: Some(GateRejection::MidpointStiffness {
                                case_label: case.label.clone(),
                                step,
                                iterations: self.config.max_midpoint_iters,
                                initial_residual: first_r0_obs.unwrap_or(f64::INFINITY),
                                residual: f64::INFINITY,
                            }),
                        });
                    }
                    Err(e) => return Err(e),
                };

                first_r0_obs.get_or_insert(outcome.initial_residual);
                max_res_obs = max_res_obs.max(outcome.residual);
                max_iters_obs = max_iters_obs.max(outcome.iterations);
                if outcome.iterations > self.config.max_midpoint_iters {
                    return Ok(GateVerdict {
                        accepted: false,
                        max_psi_residual: max_psi_obs,
                        max_midpoint_iters_observed: outcome.iterations,
                        first_step_initial_residual: first_r0_obs.unwrap_or(outcome.initial_residual),
                        max_step_residual_observed: max_res_obs,
                        candidate_holdout_loss: f32::NAN,
                        active_holdout_loss,
                        rejection: Some(GateRejection::MidpointStiffness {
                            case_label: case.label.clone(),
                            step,
                            iterations: outcome.iterations,
                            initial_residual: outcome.initial_residual,
                            residual: outcome.residual,
                        }),
                    });
                }

                let step_psi = outcome.psi_residual.max(charge_drift);
                max_psi_obs = max_psi_obs.max(step_psi);
                if step_psi > self.config.max_psi_residual {
                    return Ok(GateVerdict {
                        accepted: false,
                        max_psi_residual: max_psi_obs,
                        max_midpoint_iters_observed: max_iters_obs,
                        first_step_initial_residual: first_r0_obs.unwrap_or(0.0),
                        max_step_residual_observed: max_res_obs,
                        candidate_holdout_loss: f32::NAN,
                        active_holdout_loss,
                        rejection: Some(GateRejection::CasimirDrift {
                            case_label: case.label.clone(),
                            step,
                            psi_residual: step_psi,
                            limit: self.config.max_psi_residual,
                        }),
                    });
                }
                x_curr = outcome.next_state;
            }
        }

        // Stage 3: Holdout JEPA + cost loss non-regression check
        let holdout = evaluate_shadow_loss(
            candidate,
            candidate_ema,
            &anchors.holdout_transitions,
            loss_cfg,
            device,
        )?;
        let cand_loss = holdout.holdout_jepa_cost_loss;
        let denom = f64::from(active_holdout_loss.max(1e-6));
        let ratio = f64::from(cand_loss) / denom;
        if !cand_loss.is_finite() || ratio > self.config.max_loss_ratio {
            return Ok(GateVerdict {
                accepted: false,
                max_psi_residual: max_psi_obs,
                max_midpoint_iters_observed: max_iters_obs,
                first_step_initial_residual: first_r0_obs.unwrap_or(0.0),
                max_step_residual_observed: max_res_obs,
                candidate_holdout_loss: cand_loss,
                active_holdout_loss,
                rejection: Some(GateRejection::HoldoutLossRegression {
                    candidate_loss: cand_loss,
                    active_loss: active_holdout_loss,
                    ratio,
                    max_ratio: self.config.max_loss_ratio,
                }),
            });
        }

        Ok(GateVerdict {
            accepted: true,
            max_psi_residual: max_psi_obs,
            max_midpoint_iters_observed: max_iters_obs,
            first_step_initial_residual: first_r0_obs.unwrap_or(0.0),
            max_step_residual_observed: max_res_obs,
            candidate_holdout_loss: cand_loss,
            active_holdout_loss,
            rejection: None,
        })
    }
}

/// Smooth $C^\infty$ pseudo-Huber loss $\text{mean}(\sqrt{1 + e^2} - 1)$ with unit slope asymptotically.
fn pseudo_huber_mean<B: Backend>(diff: Tensor<B, 1>) -> Tensor<B, 1> {
    ((diff.clone() * diff + 1.0).sqrt() - 1.0).mean()
}

/// Numerically stable binary cross-entropy on a 1-element logit tensor and target $y \in [0, 1]$.
fn bce_with_logits_1d<B: Backend>(logit: Tensor<B, 1>, target: f32) -> Tensor<B, 1> {
    let pos = log_sigmoid(logit.clone()) * target;
    let neg = log_sigmoid(logit * (-1.0)) * (1.0 - target);
    (pos + neg) * (-1.0)
}

fn softplus_f32(x: f32) -> f32 {
    if x > 0.0 {
        x + (-x).exp().ln_1p()
    } else {
        x.exp().ln_1p()
    }
}

fn sigmoid_f32(x: f32) -> f32 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

/// Deterministic FNV-1a hash mapping `target_name` into `[-1.0, 1.0]`.
fn hash_target_to_unit(target_name: &str) -> f32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in target_name.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let unit = ((h >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
    (unit * 2.0 - 1.0) as f32
}
