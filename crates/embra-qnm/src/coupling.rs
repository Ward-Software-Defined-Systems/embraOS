//! Relation-Typed Temporal GNN, Generator-Aligned Cross-Attention, Conditioned Potential
//! $U_\theta(x, Z_t)$, Driven Impulse Lift $L_\phi(\Delta \mathcal{G}_t)$, and Counterfactual
//! Force Probe $\tilde{f}_\phi(Z_t, a_t)$ (`QNM-BRIDGE-SPEC.md` §3.3).

use burn_tensor::activation::{gelu, softplus};
use burn_tensor::backend::{AutodiffBackend, Backend};
use burn_tensor::{IndexingUpdateOp, Int, Tensor, TensorData};
use nalgebra::{DMatrix, DVector};
use serde::{Deserialize, Serialize};

use crate::multigraph::{
    DEFAULT_EXTERNAL_FEATURE_DIM, DEFAULT_NODE_MEMORY_DIM, EgoSubgraph, NUM_NODE_KINDS,
    NUM_RELATION_KINDS, NUM_STRATA,
};
use crate::{CoalgebraForceProbe, FrozenMlpPotential, QnmError};

/// Architectural hyperparameters for the 3-stratum GNN, generator cross-attention, and coupling heads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouplingConfig {
    /// Number of sealed vertex generators $n = |V|$ (`100` on Embra).
    pub n_generators: usize,
    /// Number of sealed central edge-charge generators $m = |E|$ (`321` on Embra).
    pub m_edges: usize,
    /// Contextual node embedding & ego-graph latent dimension $d$ (`128`).
    pub d_model: usize,
    /// External pre-computed embedding width (`384` for `bge-small-en-v1.5`).
    pub d_ext: usize,
    /// Number of relational message-passing layers (`2`).
    pub n_gnn_layers: usize,
    /// Number of attention heads in relational message passing (`4`, must divide `d_model`).
    pub n_heads: usize,
    /// Generator-aligned cross-attention key/value/context dimension $d_k = d_c$ (`64`).
    pub d_cross: usize,
    /// Encoded candidate-action dimension $d_a$ (`64`).
    pub d_action: usize,
    /// Number of log-spaced continuous time-delta frequencies (`8` -> `16` sin/cos components).
    pub n_time_freqs: usize,
    /// Hidden width of the conditioned Hamiltonian potential $U_\theta(x, Z_t)$ (`64`).
    pub potential_hidden: usize,
}

impl CouplingConfig {
    pub fn for_algebra_dims(n_generators: usize, m_edges: usize) -> Self {
        Self {
            n_generators,
            m_edges,
            d_model: DEFAULT_NODE_MEMORY_DIM,
            d_ext: DEFAULT_EXTERNAL_FEATURE_DIM,
            n_gnn_layers: 2,
            n_heads: 4,
            d_cross: 64,
            d_action: 64,
            n_time_freqs: 8,
            potential_hidden: 64,
        }
    }
}

/// Platform-independent SplitMix64 pseudo-random weight initializer (free of OS entropy syscalls).
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    pub const fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9e37_79b9_7f4a_7c15,
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform sample in `(-bound, bound)`.
    pub fn uniform(&mut self, bound: f32) -> f32 {
        let u = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        ((u * 2.0 - 1.0) as f32) * bound
    }

    pub fn xavier_vec(&mut self, rows: usize, cols: usize) -> Vec<f32> {
        let limit = (6.0 / ((rows + cols).max(1) as f32)).sqrt();
        (0..rows * cols).map(|_| self.uniform(limit)).collect()
    }
}

/// Helper to convert a 1D or 2D float tensor to `Vec<f32>`.
pub(crate) fn tensor_to_f32_vec<B: Backend, const D: usize>(t: &Tensor<B, D>) -> Vec<f32> {
    t.clone()
        .into_data()
        .convert::<f32>()
        .to_vec::<f32>()
        .expect("f32 tensor conversion")
}

/// Portable shape-checked `f32` parameter blob used by `QnmModelCheckpointDto` (free of OS/file I/O).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TensorBlobDto {
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

pub(crate) fn export_tensor_1d<B: Backend>(t: &Tensor<B, 1>, out: &mut Vec<TensorBlobDto>) {
    let [d0] = t.dims();
    out.push(TensorBlobDto {
        shape: vec![d0],
        data: tensor_to_f32_vec(t),
    });
}

pub(crate) fn export_tensor_2d<B: Backend>(t: &Tensor<B, 2>, out: &mut Vec<TensorBlobDto>) {
    let [d0, d1] = t.dims();
    out.push(TensorBlobDto {
        shape: vec![d0, d1],
        data: tensor_to_f32_vec(t),
    });
}

pub(crate) fn restore_tensor_1d<B: Backend>(
    target: &mut Tensor<B, 1>,
    blobs: &[TensorBlobDto],
    cursor: &mut usize,
    device: &B::Device,
) -> Result<(), QnmError> {
    let Some(blob) = blobs.get(*cursor) else {
        return Err(QnmError::InvalidWeightTable(
            "checkpoint truncated (missing 1D tensor)".to_string(),
        ));
    };
    *cursor += 1;
    let [d0] = target.dims();
    if blob.shape.as_slice() != [d0] || blob.data.len() != d0 {
        return Err(QnmError::DimensionMismatch {
            expected: d0,
            actual: blob.data.len(),
            context: "checkpoint 1D tensor shape/length",
        });
    }
    if !blob.data.iter().all(|v| v.is_finite()) {
        return Err(QnmError::NonFiniteState("checkpoint 1D tensor"));
    }
    *target = Tensor::<B, 1>::from_data(TensorData::new(blob.data.clone(), [d0]), device)
        .require_grad();
    Ok(())
}

pub(crate) fn restore_tensor_2d<B: Backend>(
    target: &mut Tensor<B, 2>,
    blobs: &[TensorBlobDto],
    cursor: &mut usize,
    device: &B::Device,
) -> Result<(), QnmError> {
    let Some(blob) = blobs.get(*cursor) else {
        return Err(QnmError::InvalidWeightTable(
            "checkpoint truncated (missing 2D tensor)".to_string(),
        ));
    };
    *cursor += 1;
    let [d0, d1] = target.dims();
    let expected = d0 * d1;
    if blob.shape.as_slice() != [d0, d1] || blob.data.len() != expected {
        return Err(QnmError::DimensionMismatch {
            expected,
            actual: blob.data.len(),
            context: "checkpoint 2D tensor shape/length",
        });
    }
    if !blob.data.iter().all(|v| v.is_finite()) {
        return Err(QnmError::NonFiniteState("checkpoint 2D tensor"));
    }
    *target = Tensor::<B, 2>::from_data(TensorData::new(blob.data.clone(), [d0, d1]), device)
        .require_grad();
    Ok(())
}

/// Per-parameter first and second moment buffers for decoupled AdamW updates on `AutodiffBackend`.
#[derive(Debug, Clone, Default)]
pub struct AdamWTracker<B: Backend> {
    step: usize,
    moments_1d: Vec<Option<(Tensor<B, 1>, Tensor<B, 1>)>>,
    moments_2d: Vec<Option<(Tensor<B, 2>, Tensor<B, 2>)>>,
    cursor_1d: usize,
    cursor_2d: usize,
}

impl<B: Backend> AdamWTracker<B> {
    pub fn new() -> Self {
        Self {
            step: 0,
            moments_1d: Vec::new(),
            moments_2d: Vec::new(),
            cursor_1d: 0,
            cursor_2d: 0,
        }
    }

    pub(crate) fn begin_step(&mut self) {
        self.step += 1;
        self.cursor_1d = 0;
        self.cursor_2d = 0;
    }

    pub(crate) fn update_1d<AD: AutodiffBackend<InnerBackend = B>>(
        &mut self,
        param: &mut Tensor<AD, 1>,
        grads: &AD::Gradients,
        lr: f32,
        weight_decay: f32,
        grad_scale: f32,
    ) {
        let idx = self.cursor_1d;
        self.cursor_1d += 1;
        if self.moments_1d.len() <= idx {
            self.moments_1d.resize_with(idx + 1, || None);
        }
        let Some(raw_g) = param.grad(grads) else {
            return;
        };
        let g = raw_g * grad_scale;
        let p_inner = param.clone().inner();
        let device = p_inner.device();
        let shape = p_inner.dims();

        let (m_prev, v_prev) = self.moments_1d[idx].take().unwrap_or_else(|| {
            (
                Tensor::<B, 1>::zeros(shape, &device),
                Tensor::<B, 1>::zeros(shape, &device),
            )
        });
        let (beta1, beta2, eps) = (0.9_f32, 0.999_f32, 1e-8_f32);
        let m_new = m_prev * beta1 + g.clone() * (1.0 - beta1);
        let v_new = v_prev * beta2 + (g.clone() * g) * (1.0 - beta2);

        let bc1 = 1.0 - beta1.powi(self.step as i32);
        let bc2 = 1.0 - beta2.powi(self.step as i32);
        let m_hat = m_new.clone() / bc1;
        let v_hat = v_new.clone() / bc2;

        let p_updated =
            p_inner * (1.0 - lr * weight_decay) - (m_hat / (v_hat.sqrt() + eps)) * lr;
        self.moments_1d[idx] = Some((m_new, v_new));
        *param = Tensor::<AD, 1>::from_inner(p_updated).require_grad();
    }

    pub(crate) fn update_2d<AD: AutodiffBackend<InnerBackend = B>>(
        &mut self,
        param: &mut Tensor<AD, 2>,
        grads: &AD::Gradients,
        lr: f32,
        weight_decay: f32,
        grad_scale: f32,
    ) {
        let idx = self.cursor_2d;
        self.cursor_2d += 1;
        if self.moments_2d.len() <= idx {
            self.moments_2d.resize_with(idx + 1, || None);
        }
        let Some(raw_g) = param.grad(grads) else {
            return;
        };
        let g = raw_g * grad_scale;
        let p_inner = param.clone().inner();
        let device = p_inner.device();
        let shape = p_inner.dims();

        let (m_prev, v_prev) = self.moments_2d[idx].take().unwrap_or_else(|| {
            (
                Tensor::<B, 2>::zeros(shape, &device),
                Tensor::<B, 2>::zeros(shape, &device),
            )
        });
        let (beta1, beta2, eps) = (0.9_f32, 0.999_f32, 1e-8_f32);
        let m_new = m_prev * beta1 + g.clone() * (1.0 - beta1);
        let v_new = v_prev * beta2 + (g.clone() * g) * (1.0 - beta2);

        let bc1 = 1.0 - beta1.powi(self.step as i32);
        let bc2 = 1.0 - beta2.powi(self.step as i32);
        let m_hat = m_new.clone() / bc1;
        let v_hat = v_new.clone() / bc2;

        let p_updated =
            p_inner * (1.0 - lr * weight_decay) - (m_hat / (v_hat.sqrt() + eps)) * lr;
        self.moments_2d[idx] = Some((m_new, v_new));
        *param = Tensor::<AD, 2>::from_inner(p_updated).require_grad();
    }
}

/// Dense affine transformation $y = x W + b$ (`weight` shape `[in_dim, out_dim]`).
#[derive(Debug, Clone)]
pub struct LinearParam<B: Backend> {
    pub weight: Tensor<B, 2>,
    pub bias: Tensor<B, 1>,
}

impl<B: Backend> LinearParam<B> {
    pub fn init(in_dim: usize, out_dim: usize, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let w = Tensor::<B, 2>::from_data(
            TensorData::new(rng.xavier_vec(in_dim, out_dim), [in_dim, out_dim]),
            device,
        )
        .require_grad();
        let b = Tensor::<B, 1>::zeros([out_dim], device).require_grad();
        Self { weight: w, bias: b }
    }

    pub fn forward_2d(&self, x: Tensor<B, 2>) -> Tensor<B, 2> {
        let [_, out_dim] = self.weight.dims();
        x.matmul(self.weight.clone()) + self.bias.clone().reshape([1, out_dim])
    }

    pub fn forward_1d(&self, x: Tensor<B, 1>) -> Tensor<B, 1> {
        let [in_dim] = x.dims();
        let [_, out_dim] = self.weight.dims();
        x.reshape([1, in_dim])
            .matmul(self.weight.clone())
            .reshape([out_dim])
            + self.bias.clone()
    }

    pub fn ema_update_from(&mut self, online: &Self, tau: f32) {
        self.weight =
            (self.weight.clone() * tau + online.weight.clone().detach() * (1.0 - tau)).detach();
        self.bias =
            (self.bias.clone() * tau + online.bias.clone().detach() * (1.0 - tau)).detach();
    }

    pub(crate) fn grad_sq_norm<AD>(&self, grads: &AD::Gradients) -> f32
    where
        B: AutodiffBackend,
        AD: AutodiffBackend<Gradients = B::Gradients, InnerBackend = B::InnerBackend>,
    {
        let mut acc = 0.0_f32;
        if let Some(gw) = self.weight.grad(grads) {
            acc += tensor_to_f32_vec(&(gw.clone() * gw).sum())[0];
        }
        if let Some(gb) = self.bias.grad(grads) {
            acc += tensor_to_f32_vec(&(gb.clone() * gb).sum())[0];
        }
        acc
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
        tracker.update_2d::<B>(&mut self.weight, grads, lr, wd, scale);
        tracker.update_1d::<B>(&mut self.bias, grads, lr, 0.0, scale);
    }

    pub fn to_inner(&self) -> LinearParam<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        LinearParam {
            weight: self.weight.clone().inner(),
            bias: self.bias.clone().inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        export_tensor_2d(&self.weight, out);
        export_tensor_1d(&self.bias, out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        restore_tensor_2d(&mut self.weight, blobs, cursor, device)?;
        restore_tensor_1d(&mut self.bias, blobs, cursor, device)
    }
}

/// Lookup embedding table (`table` shape `[vocab, dim]`).
#[derive(Debug, Clone)]
pub struct EmbeddingParam<B: Backend> {
    pub table: Tensor<B, 2>,
}

impl<B: Backend> EmbeddingParam<B> {
    pub fn init(vocab: usize, dim: usize, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let data = (0..vocab * dim).map(|_| rng.uniform(0.15)).collect();
        let table = Tensor::<B, 2>::from_data(TensorData::new(data, [vocab, dim]), device)
            .require_grad();
        Self { table }
    }

    pub fn forward(&self, indices: Tensor<B, 1, Int>) -> Tensor<B, 2> {
        self.table.clone().select(0, indices)
    }

    pub fn ema_update_from(&mut self, online: &Self, tau: f32) {
        self.table =
            (self.table.clone() * tau + online.table.clone().detach() * (1.0 - tau)).detach();
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        self.table
            .grad(grads)
            .map_or(0.0, |g| tensor_to_f32_vec(&(g.clone() * g).sum())[0])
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
        tracker.update_2d::<B>(&mut self.table, grads, lr, wd, scale);
    }

    pub fn to_inner(&self) -> EmbeddingParam<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        EmbeddingParam {
            table: self.table.clone().inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        export_tensor_2d(&self.table, out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        restore_tensor_2d(&mut self.table, blobs, cursor, device)
    }
}

/// Feature-axis LayerNorm over 1D (`[d]`) or 2D (`[N, d]`) tensors.
#[derive(Debug, Clone)]
pub struct LayerNormParam<B: Backend> {
    pub gamma: Tensor<B, 1>,
    pub beta: Tensor<B, 1>,
    pub eps: f32,
}

impl<B: Backend> LayerNormParam<B> {
    pub fn init(dim: usize, device: &B::Device) -> Self {
        Self {
            gamma: Tensor::<B, 1>::ones([dim], device).require_grad(),
            beta: Tensor::<B, 1>::zeros([dim], device).require_grad(),
            eps: 1e-5,
        }
    }

    pub fn forward_2d(&self, x: Tensor<B, 2>) -> Tensor<B, 2> {
        let [_, cols] = x.dims();
        let mean = x.clone().mean_dim(1);
        let centered = x - mean;
        let var = (centered.clone() * centered.clone()).mean_dim(1);
        let normed = centered / (var + self.eps).sqrt();
        normed * self.gamma.clone().reshape([1, cols]) + self.beta.clone().reshape([1, cols])
    }

    pub fn forward_1d(&self, x: Tensor<B, 1>) -> Tensor<B, 1> {
        let [cols] = x.dims();
        self.forward_2d(x.reshape([1, cols])).reshape([cols])
    }

    pub fn ema_update_from(&mut self, online: &Self, tau: f32) {
        self.gamma =
            (self.gamma.clone() * tau + online.gamma.clone().detach() * (1.0 - tau)).detach();
        self.beta =
            (self.beta.clone() * tau + online.beta.clone().detach() * (1.0 - tau)).detach();
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        let mut acc = 0.0_f32;
        if let Some(gg) = self.gamma.grad(grads) {
            acc += tensor_to_f32_vec(&(gg.clone() * gg).sum())[0];
        }
        if let Some(gb) = self.beta.grad(grads) {
            acc += tensor_to_f32_vec(&(gb.clone() * gb).sum())[0];
        }
        acc
    }

    pub(crate) fn step_adamw(
        &mut self,
        tracker: &mut AdamWTracker<B::InnerBackend>,
        grads: &B::Gradients,
        lr: f32,
        scale: f32,
    ) where
        B: AutodiffBackend,
    {
        tracker.update_1d::<B>(&mut self.gamma, grads, lr, 0.0, scale);
        tracker.update_1d::<B>(&mut self.beta, grads, lr, 0.0, scale);
    }

    pub fn to_inner(&self) -> LayerNormParam<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        LayerNormParam {
            gamma: self.gamma.clone().inner(),
            beta: self.beta.clone().inner(),
            eps: self.eps,
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        export_tensor_1d(&self.gamma, out);
        export_tensor_1d(&self.beta, out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        restore_tensor_1d(&mut self.gamma, blobs, cursor, device)?;
        restore_tensor_1d(&mut self.beta, blobs, cursor, device)
    }
}

/// One relation-typed multi-head temporal message-passing layer (`QNM-BRIDGE-SPEC.md` §3.3.1).
///
/// Uses edge-list `select` and 1D row-slice `select_assign` (`IndexingUpdateOp::Add`), guaranteeing
/// $O(E \cdot d)$ complexity and exact permutation equivariance over active ego vertices.
#[derive(Debug, Clone)]
pub struct RelationalGnnLayer<B: Backend> {
    n_heads: usize,
    d_model: usize,
    n_time_freqs: usize,
    q_proj: LinearParam<B>,
    kv_proj: LinearParam<B>,
    out_proj: LinearParam<B>,
    rel_attn_emb: EmbeddingParam<B>,
    rel_val_emb: EmbeddingParam<B>,
    time_proj: LinearParam<B>,
    attn_norm: LayerNormParam<B>,
    ffn_1: LinearParam<B>,
    ffn_2: LinearParam<B>,
    ffn_norm: LayerNormParam<B>,
}

impl<B: Backend> RelationalGnnLayer<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let d = cfg.d_model;
        let ffn_hidden = d;
        Self {
            n_heads: cfg.n_heads,
            d_model: d,
            n_time_freqs: cfg.n_time_freqs,
            q_proj: LinearParam::init(d, d, rng, device),
            kv_proj: LinearParam::init(d, d * 2, rng, device),
            out_proj: LinearParam::init(d, d, rng, device),
            rel_attn_emb: EmbeddingParam::init(NUM_RELATION_KINDS, cfg.n_heads, rng, device),
            rel_val_emb: EmbeddingParam::init(NUM_RELATION_KINDS, d, rng, device),
            time_proj: LinearParam::init(cfg.n_time_freqs * 2, cfg.n_heads, rng, device),
            attn_norm: LayerNormParam::init(d, device),
            ffn_1: LinearParam::init(d, ffn_hidden, rng, device),
            ffn_2: LinearParam::init(ffn_hidden, d, rng, device),
            ffn_norm: LayerNormParam::init(d, device),
        }
    }

    #[expect(clippy::too_many_arguments, reason = "a forward pass over the graph's tensors, each one an input of the layer")]
    pub fn forward(
        &self,
        h: Tensor<B, 2>,
        edge_src: &[usize],
        edge_dst: &[usize],
        src_idx_1d: &Tensor<B, 1, Int>,
        dst_idx_1d: &Tensor<B, 1, Int>,
        rel_idx_1d: &Tensor<B, 1, Int>,
        time_fourier: &Tensor<B, 2>,
        edge_log_mag: &Tensor<B, 2>,
        edge_sign: &Tensor<B, 2>,
        device: &B::Device,
    ) -> Tensor<B, 2> {
        let [n_nodes, d] = h.dims();
        let n_edges = edge_src.len();
        if n_edges == 0 || n_nodes == 0 {
            let ffn = self.ffn_2.forward_2d(gelu(self.ffn_1.forward_2d(h.clone())));
            return self.ffn_norm.forward_2d(h + ffn);
        }

        let d_head = d / self.n_heads;
        let inv_sqrt_dh = 1.0 / (d_head as f32).sqrt();

        let q_nodes = self.q_proj.forward_2d(h.clone());
        let kv_nodes = self.kv_proj.forward_2d(h.clone());

        let q_e = q_nodes
            .select(0, dst_idx_1d.clone())
            .reshape([n_edges, self.n_heads, d_head]);
        let kv_e = kv_nodes.select(0, src_idx_1d.clone());
        let k_e = kv_e
            .clone()
            .slice([0..n_edges, 0..d])
            .reshape([n_edges, self.n_heads, d_head]);
        let v_e = kv_e.slice([0..n_edges, d..d * 2]);

        // Relation-typed & continuous Fourier time-decayed attention logits [E, H]
        let logits = (q_e * k_e).sum_dim(2).reshape([n_edges, self.n_heads]) * inv_sqrt_dh
            + self.rel_attn_emb.forward(rel_idx_1d.clone())
            + self.time_proj.forward_2d(time_fourier.clone())
            + edge_log_mag.clone();

        // Shift-invariant per-destination max stabilization (gradient w.r.t. detached shift is 0)
        let logits_vec = tensor_to_f32_vec(&logits);
        let mut dst_max = vec![f32::NEG_INFINITY; n_nodes * self.n_heads];
        for (e, &dst) in edge_dst.iter().enumerate() {
            for head in 0..self.n_heads {
                let slot = dst * self.n_heads + head;
                let val = logits_vec[e * self.n_heads + head];
                if val > dst_max[slot] {
                    dst_max[slot] = val;
                }
            }
        }
        for val in &mut dst_max {
            if !val.is_finite() {
                *val = 0.0;
            }
        }
        let mut edge_shift = Vec::with_capacity(n_edges * self.n_heads);
        for &dst in edge_dst {
            edge_shift.extend_from_slice(&dst_max[dst * self.n_heads..(dst + 1) * self.n_heads]);
        }
        let shift_tensor = Tensor::<B, 2>::from_data(
            TensorData::new(edge_shift, [n_edges, self.n_heads]),
            device,
        );

        let exp_logits = (logits - shift_tensor).exp();
        let denom_nodes = Tensor::<B, 2>::zeros([n_nodes, self.n_heads], device).select_assign(
            0,
            dst_idx_1d.clone(),
            exp_logits.clone(),
            IndexingUpdateOp::Add,
        );
        let alpha = exp_logits / (denom_nodes.select(0, dst_idx_1d.clone()) + 1e-12);

        // Value messages [E, H, d_h] weighted by alpha [E, H, 1] and edge_sign [E, 1]
        let v_raw = (v_e + self.rel_val_emb.forward(rel_idx_1d.clone())) * edge_sign.clone();
        let v_weighted = (v_raw.reshape([n_edges, self.n_heads, d_head])
            * alpha.reshape([n_edges, self.n_heads, 1]))
        .reshape([n_edges, d]);

        let agg = Tensor::<B, 2>::zeros([n_nodes, d], device).select_assign(
            0,
            dst_idx_1d.clone(),
            v_weighted,
            IndexingUpdateOp::Add,
        );

        let h_mid = self
            .attn_norm
            .forward_2d(h + self.out_proj.forward_2d(agg));
        let ffn_out = self
            .ffn_2
            .forward_2d(gelu(self.ffn_1.forward_2d(h_mid.clone())));
        self.ffn_norm.forward_2d(h_mid + ffn_out)
    }

    pub fn ema_update_from(&mut self, online: &Self, tau: f32) {
        self.q_proj.ema_update_from(&online.q_proj, tau);
        self.kv_proj.ema_update_from(&online.kv_proj, tau);
        self.out_proj.ema_update_from(&online.out_proj, tau);
        self.rel_attn_emb.ema_update_from(&online.rel_attn_emb, tau);
        self.rel_val_emb.ema_update_from(&online.rel_val_emb, tau);
        self.time_proj.ema_update_from(&online.time_proj, tau);
        self.attn_norm.ema_update_from(&online.attn_norm, tau);
        self.ffn_1.ema_update_from(&online.ffn_1, tau);
        self.ffn_2.ema_update_from(&online.ffn_2, tau);
        self.ffn_norm.ema_update_from(&online.ffn_norm, tau);
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        self.q_proj.grad_sq_norm::<B>(grads)
            + self.kv_proj.grad_sq_norm::<B>(grads)
            + self.out_proj.grad_sq_norm::<B>(grads)
            + self.rel_attn_emb.grad_sq_norm(grads)
            + self.rel_val_emb.grad_sq_norm(grads)
            + self.time_proj.grad_sq_norm::<B>(grads)
            + self.attn_norm.grad_sq_norm(grads)
            + self.ffn_1.grad_sq_norm::<B>(grads)
            + self.ffn_2.grad_sq_norm::<B>(grads)
            + self.ffn_norm.grad_sq_norm(grads)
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
        self.q_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.kv_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.out_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.rel_attn_emb.step_adamw(tracker, grads, lr, wd, scale);
        self.rel_val_emb.step_adamw(tracker, grads, lr, wd, scale);
        self.time_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.attn_norm.step_adamw(tracker, grads, lr, scale);
        self.ffn_1.step_adamw(tracker, grads, lr, wd, scale);
        self.ffn_2.step_adamw(tracker, grads, lr, wd, scale);
        self.ffn_norm.step_adamw(tracker, grads, lr, scale);
    }

    pub fn to_inner(&self) -> RelationalGnnLayer<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        RelationalGnnLayer {
            n_heads: self.n_heads,
            d_model: self.d_model,
            n_time_freqs: self.n_time_freqs,
            q_proj: self.q_proj.to_inner(),
            kv_proj: self.kv_proj.to_inner(),
            out_proj: self.out_proj.to_inner(),
            rel_attn_emb: self.rel_attn_emb.to_inner(),
            rel_val_emb: self.rel_val_emb.to_inner(),
            time_proj: self.time_proj.to_inner(),
            attn_norm: self.attn_norm.to_inner(),
            ffn_1: self.ffn_1.to_inner(),
            ffn_2: self.ffn_2.to_inner(),
            ffn_norm: self.ffn_norm.to_inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        self.q_proj.export_tensors(out);
        self.kv_proj.export_tensors(out);
        self.out_proj.export_tensors(out);
        self.rel_attn_emb.export_tensors(out);
        self.rel_val_emb.export_tensors(out);
        self.time_proj.export_tensors(out);
        self.attn_norm.export_tensors(out);
        self.ffn_1.export_tensors(out);
        self.ffn_2.export_tensors(out);
        self.ffn_norm.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        self.q_proj.restore_tensors(blobs, cursor, device)?;
        self.kv_proj.restore_tensors(blobs, cursor, device)?;
        self.out_proj.restore_tensors(blobs, cursor, device)?;
        self.rel_attn_emb.restore_tensors(blobs, cursor, device)?;
        self.rel_val_emb.restore_tensors(blobs, cursor, device)?;
        self.time_proj.restore_tensors(blobs, cursor, device)?;
        self.attn_norm.restore_tensors(blobs, cursor, device)?;
        self.ffn_1.restore_tensors(blobs, cursor, device)?;
        self.ffn_2.restore_tensors(blobs, cursor, device)?;
        self.ffn_norm.restore_tensors(blobs, cursor, device)
    }
}

/// Generator-Aligned Cross-Attention (`QNM-BRIDGE-SPEC.md` §3.3.2) mapping variable-sized
/// $\{h_v(t)\}_{v \in \mathcal{V}_t^{\text{act}}}$ onto the $n$ fixed sealed core coordinates.
#[derive(Debug, Clone)]
pub struct AnchorCrossAttention<B: Backend> {
    n_generators: usize,
    d_cross: usize,
    seal_emb: Tensor<B, 2>,
    x_query_proj: LinearParam<B>,
    query_proj: LinearParam<B>,
    key_proj: LinearParam<B>,
    val_proj: LinearParam<B>,
    ego_pool_gate: LinearParam<B>,
    x_ego_proj: LinearParam<B>,
    ego_fusion_1: LinearParam<B>,
    ego_fusion_2: LinearParam<B>,
    ego_norm: LayerNormParam<B>,
}

/// Tuple `(attention_weights [n, N_act], generator_context [n, d_c], ego_latent [d])`.
type CrossAttnOutput<B> = (Tensor<B, 2>, Tensor<B, 2>, Tensor<B, 1>);

impl<B: Backend> AnchorCrossAttention<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let seal_data = rng.xavier_vec(cfg.n_generators, cfg.d_cross);
        let seal_emb = Tensor::<B, 2>::from_data(
            TensorData::new(seal_data, [cfg.n_generators, cfg.d_cross]),
            device,
        )
        .require_grad();

        Self {
            n_generators: cfg.n_generators,
            d_cross: cfg.d_cross,
            seal_emb,
            x_query_proj: LinearParam::init(1, cfg.d_cross, rng, device),
            query_proj: LinearParam::init(cfg.d_cross * 2, cfg.d_cross, rng, device),
            key_proj: LinearParam::init(cfg.d_model, cfg.d_cross, rng, device),
            val_proj: LinearParam::init(cfg.d_model, cfg.d_cross, rng, device),
            ego_pool_gate: LinearParam::init(cfg.d_model, 1, rng, device),
            x_ego_proj: LinearParam::init(cfg.n_generators, cfg.d_cross, rng, device),
            ego_fusion_1: LinearParam::init(
                cfg.d_model + cfg.d_cross * 2,
                cfg.d_model,
                rng,
                device,
            ),
            ego_fusion_2: LinearParam::init(cfg.d_model, cfg.d_model, rng, device),
            ego_norm: LayerNormParam::init(cfg.d_model, device),
        }
    }

    pub fn forward(
        &self,
        h_nodes: Tensor<B, 2>,
        x_core: &DVector<f64>,
        topo_bias_flat: &[f32],
        device: &B::Device,
    ) -> Result<CrossAttnOutput<B>, QnmError> {
        let [n_act, d_model] = h_nodes.dims();
        if x_core.len() != self.n_generators {
            return Err(QnmError::DimensionMismatch {
                expected: self.n_generators,
                actual: x_core.len(),
                context: "AnchorCrossAttention x_core",
            });
        }
        if topo_bias_flat.len() != self.n_generators * n_act {
            return Err(QnmError::DimensionMismatch {
                expected: self.n_generators * n_act,
                actual: topo_bias_flat.len(),
                context: "AnchorCrossAttention topo_bias",
            });
        }

        let x_col: Vec<f32> = x_core.iter().map(|&v| v as f32).collect();
        let x_tensor = Tensor::<B, 2>::from_data(
            TensorData::new(x_col.clone(), [self.n_generators, 1]),
            device,
        );
        let x_emb = self.x_query_proj.forward_2d(x_tensor);
        let q_in = Tensor::cat(vec![self.seal_emb.clone(), x_emb], 1);
        let queries = self.query_proj.forward_2d(q_in); // [n, d_cross]

        let keys = self.key_proj.forward_2d(h_nodes.clone()); // [N_act, d_cross]
        let vals = self.val_proj.forward_2d(h_nodes.clone()); // [N_act, d_cross]

        let topo_bias = Tensor::<B, 2>::from_data(
            TensorData::new(topo_bias_flat.to_vec(), [self.n_generators, n_act]),
            device,
        );
        let scale = 1.0 / (self.d_cross as f32).sqrt();
        let scores = queries.matmul(keys.transpose()) * scale + topo_bias;
        let beta = burn_tensor::activation::softmax(scores, 1); // [n, N_act]
        let z_t = beta.clone().matmul(vals); // [n, d_cross]

        // Permutation-invariant global ego-graph pooling H_t^ego in R^d
        let pool_scores = self.ego_pool_gate.forward_2d(h_nodes.clone()); // [N_act, 1]
        let pool_weights = burn_tensor::activation::softmax(pool_scores, 0); // [N_act, 1]
        let h_pooled = pool_weights
            .transpose()
            .matmul(h_nodes)
            .reshape([d_model]);
        let z_pooled = z_t.clone().mean_dim(0).reshape([self.d_cross]);
        let x_1d = Tensor::<B, 1>::from_data(TensorData::new(x_col, [self.n_generators]), device);
        let x_summary = self.x_ego_proj.forward_1d(x_1d);

        let fused = Tensor::cat(vec![h_pooled, z_pooled, x_summary], 0);
        // Linear projection into LayerNorm (no final GELU half-rectification, preserving two-sided feature variance)
        let hidden = gelu(self.ego_fusion_1.forward_1d(fused));
        let h_ego = self.ego_norm.forward_1d(self.ego_fusion_2.forward_1d(hidden));

        Ok((beta, z_t, h_ego))
    }

    pub fn ema_update_from(&mut self, online: &Self, tau: f32) {
        self.seal_emb =
            (self.seal_emb.clone() * tau + online.seal_emb.clone().detach() * (1.0 - tau)).detach();
        self.x_query_proj.ema_update_from(&online.x_query_proj, tau);
        self.query_proj.ema_update_from(&online.query_proj, tau);
        self.key_proj.ema_update_from(&online.key_proj, tau);
        self.val_proj.ema_update_from(&online.val_proj, tau);
        self.ego_pool_gate
            .ema_update_from(&online.ego_pool_gate, tau);
        self.x_ego_proj.ema_update_from(&online.x_ego_proj, tau);
        self.ego_fusion_1.ema_update_from(&online.ego_fusion_1, tau);
        self.ego_fusion_2.ema_update_from(&online.ego_fusion_2, tau);
        self.ego_norm.ema_update_from(&online.ego_norm, tau);
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        let s_norm = self
            .seal_emb
            .grad(grads)
            .map_or(0.0, |g| tensor_to_f32_vec(&(g.clone() * g).sum())[0]);
        s_norm
            + self.x_query_proj.grad_sq_norm::<B>(grads)
            + self.query_proj.grad_sq_norm::<B>(grads)
            + self.key_proj.grad_sq_norm::<B>(grads)
            + self.val_proj.grad_sq_norm::<B>(grads)
            + self.ego_pool_gate.grad_sq_norm::<B>(grads)
            + self.x_ego_proj.grad_sq_norm::<B>(grads)
            + self.ego_fusion_1.grad_sq_norm::<B>(grads)
            + self.ego_fusion_2.grad_sq_norm::<B>(grads)
            + self.ego_norm.grad_sq_norm(grads)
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
        tracker.update_2d::<B>(&mut self.seal_emb, grads, lr, wd, scale);
        self.x_query_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.query_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.key_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.val_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.ego_pool_gate.step_adamw(tracker, grads, lr, wd, scale);
        self.x_ego_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.ego_fusion_1.step_adamw(tracker, grads, lr, wd, scale);
        self.ego_fusion_2.step_adamw(tracker, grads, lr, wd, scale);
        self.ego_norm.step_adamw(tracker, grads, lr, scale);
    }

    pub fn to_inner(&self) -> AnchorCrossAttention<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        AnchorCrossAttention {
            n_generators: self.n_generators,
            d_cross: self.d_cross,
            seal_emb: self.seal_emb.clone().inner(),
            x_query_proj: self.x_query_proj.to_inner(),
            query_proj: self.query_proj.to_inner(),
            key_proj: self.key_proj.to_inner(),
            val_proj: self.val_proj.to_inner(),
            ego_pool_gate: self.ego_pool_gate.to_inner(),
            x_ego_proj: self.x_ego_proj.to_inner(),
            ego_fusion_1: self.ego_fusion_1.to_inner(),
            ego_fusion_2: self.ego_fusion_2.to_inner(),
            ego_norm: self.ego_norm.to_inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        export_tensor_2d(&self.seal_emb, out);
        self.x_query_proj.export_tensors(out);
        self.query_proj.export_tensors(out);
        self.key_proj.export_tensors(out);
        self.val_proj.export_tensors(out);
        self.ego_pool_gate.export_tensors(out);
        self.x_ego_proj.export_tensors(out);
        self.ego_fusion_1.export_tensors(out);
        self.ego_fusion_2.export_tensors(out);
        self.ego_norm.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        restore_tensor_2d(&mut self.seal_emb, blobs, cursor, device)?;
        self.x_query_proj.restore_tensors(blobs, cursor, device)?;
        self.query_proj.restore_tensors(blobs, cursor, device)?;
        self.key_proj.restore_tensors(blobs, cursor, device)?;
        self.val_proj.restore_tensors(blobs, cursor, device)?;
        self.ego_pool_gate.restore_tensors(blobs, cursor, device)?;
        self.x_ego_proj.restore_tensors(blobs, cursor, device)?;
        self.ego_fusion_1.restore_tensors(blobs, cursor, device)?;
        self.ego_fusion_2.restore_tensors(blobs, cursor, device)?;
        self.ego_norm.restore_tensors(blobs, cursor, device)
    }
}

/// Complete encoded frame output produced by [`CouplingEncoder`].
#[derive(Debug, Clone)]
pub struct EncodedEgoState<B: Backend> {
    /// Contextual vertex embeddings $\{h_v(t)\}$ (`[N_act, d_model]`).
    pub node_embeddings: Tensor<B, 2>,
    /// Cross-attention attribution matrix $\beta_{i,v}(t)$ (`[n_generators, N_act]`).
    pub attention_weights: Tensor<B, 2>,
    /// Generator-aligned context $Z_t$ (`[n_generators, d_cross]`).
    pub generator_context: Tensor<B, 2>,
    /// Permutation-invariant global ego-graph latent $H_t^{\text{ego}}$ (`[d_model]`).
    pub ego_latent: Tensor<B, 1>,
}

/// Combined 3-Stratum Relational GNN + Generator Cross-Attention Encoder.
#[derive(Debug, Clone)]
pub struct CouplingEncoder<B: Backend> {
    cfg: CouplingConfig,
    ext_proj: LinearParam<B>,
    mem_proj: LinearParam<B>,
    kind_emb: EmbeddingParam<B>,
    stratum_emb: EmbeddingParam<B>,
    input_norm: LayerNormParam<B>,
    gnn_layers: Vec<RelationalGnnLayer<B>>,
    cross_attn: AnchorCrossAttention<B>,
}

impl<B: Backend> CouplingEncoder<B> {
    pub fn init(cfg: CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        assert!(
            cfg.d_model.is_multiple_of(cfg.n_heads),
            "d_model must be divisible by n_heads"
        );
        let ext_proj = LinearParam::init(cfg.d_ext, cfg.d_model, rng, device);
        let mem_proj = LinearParam::init(cfg.d_model, cfg.d_model, rng, device);
        let kind_emb = EmbeddingParam::init(NUM_NODE_KINDS, cfg.d_model, rng, device);
        let stratum_emb = EmbeddingParam::init(NUM_STRATA, cfg.d_model, rng, device);
        let input_norm = LayerNormParam::init(cfg.d_model, device);

        let mut gnn_layers = Vec::with_capacity(cfg.n_gnn_layers);
        for _ in 0..cfg.n_gnn_layers {
            gnn_layers.push(RelationalGnnLayer::init(&cfg, rng, device));
        }
        let cross_attn = AnchorCrossAttention::init(&cfg, rng, device);

        Self {
            cfg,
            ext_proj,
            mem_proj,
            kind_emb,
            stratum_emb,
            input_norm,
            gnn_layers,
            cross_attn,
        }
    }

    pub const fn config(&self) -> &CouplingConfig {
        &self.cfg
    }

    pub fn encode(
        &self,
        ego: &EgoSubgraph,
        x_core: &DVector<f64>,
        device: &B::Device,
    ) -> Result<EncodedEgoState<B>, QnmError> {
        let n_act = ego.num_nodes();
        if n_act == 0 {
            return Err(QnmError::InvalidGraph(
                "EgoSubgraph cannot have zero active vertices".to_string(),
            ));
        }
        if ego.memory_dim != self.cfg.d_model {
            return Err(QnmError::DimensionMismatch {
                expected: self.cfg.d_model,
                actual: ego.memory_dim,
                context: "CouplingEncoder ego.memory_dim",
            });
        }
        if ego.external_feature_dim != self.cfg.d_ext {
            return Err(QnmError::DimensionMismatch {
                expected: self.cfg.d_ext,
                actual: ego.external_feature_dim,
                context: "CouplingEncoder ego.external_feature_dim",
            });
        }

        let mem_t = Tensor::<B, 2>::from_data(
            TensorData::new(ego.node_memories.clone(), [n_act, self.cfg.d_model]),
            device,
        );
        let ext_t = Tensor::<B, 2>::from_data(
            TensorData::new(ego.external_features.clone(), [n_act, self.cfg.d_ext]),
            device,
        );
        let kind_ids: Vec<i64> = ego.node_kinds.iter().map(|k| k.as_index() as i64).collect();
        let strat_ids: Vec<i64> = ego.strata.iter().map(|s| s.as_index() as i64).collect();
        let kind_t = Tensor::<B, 1, Int>::from_data(TensorData::new(kind_ids, [n_act]), device);
        let strat_t = Tensor::<B, 1, Int>::from_data(TensorData::new(strat_ids, [n_act]), device);

        let mut h = self.input_norm.forward_2d(
            self.mem_proj.forward_2d(mem_t)
                + self.ext_proj.forward_2d(ext_t)
                + self.kind_emb.forward(kind_t)
                + self.stratum_emb.forward(strat_t),
        );

        let n_edges = ego.num_edges();
        if n_edges > 0 {
            let src_i64: Vec<i64> = ego.edge_src.iter().map(|&u| u as i64).collect();
            let dst_i64: Vec<i64> = ego.edge_dst.iter().map(|&v| v as i64).collect();
            let rel_i64: Vec<i64> = ego.edge_kinds.iter().map(|r| r.as_index() as i64).collect();

            let src_idx =
                Tensor::<B, 1, Int>::from_data(TensorData::new(src_i64, [n_edges]), device);
            let dst_idx =
                Tensor::<B, 1, Int>::from_data(TensorData::new(dst_i64, [n_edges]), device);
            let rel_idx =
                Tensor::<B, 1, Int>::from_data(TensorData::new(rel_i64, [n_edges]), device);

            let fourier_flat = build_time_fourier(&ego.edge_dt_ms, self.cfg.n_time_freqs);
            let time_fourier = Tensor::<B, 2>::from_data(
                TensorData::new(fourier_flat, [n_edges, self.cfg.n_time_freqs * 2]),
                device,
            );

            let log_mag: Vec<f32> = ego
                .edge_weights
                .iter()
                .map(|&w| w.abs().max(1e-3).ln())
                .collect();
            let signs: Vec<f32> = ego
                .edge_weights
                .iter()
                .map(|&w| if w < 0.0 { -1.0 } else { 1.0 })
                .collect();

            let edge_log_mag =
                Tensor::<B, 2>::from_data(TensorData::new(log_mag, [n_edges, 1]), device);
            let edge_sign =
                Tensor::<B, 2>::from_data(TensorData::new(signs, [n_edges, 1]), device);

            for layer in &self.gnn_layers {
                h = layer.forward(
                    h,
                    &ego.edge_src,
                    &ego.edge_dst,
                    &src_idx,
                    &dst_idx,
                    &rel_idx,
                    &time_fourier,
                    &edge_log_mag,
                    &edge_sign,
                    device,
                );
            }
        } else {
            let empty_idx = Tensor::<B, 1, Int>::zeros([0], device);
            let empty_2d = Tensor::<B, 2>::zeros([0, 1], device);
            let empty_tf = Tensor::<B, 2>::zeros([0, self.cfg.n_time_freqs * 2], device);
            for layer in &self.gnn_layers {
                h = layer.forward(
                    h,
                    &[],
                    &[],
                    &empty_idx,
                    &empty_idx,
                    &empty_idx,
                    &empty_tf,
                    &empty_2d,
                    &empty_2d,
                    device,
                );
            }
        }

        let (attention_weights, generator_context, ego_latent) =
            self.cross_attn
                .forward(h.clone(), x_core, &ego.topo_bias, device)?;

        Ok(EncodedEgoState {
            node_embeddings: h,
            attention_weights,
            generator_context,
            ego_latent,
        })
    }

    pub fn ema_update_from(&mut self, online: &Self, tau: f32) {
        self.ext_proj.ema_update_from(&online.ext_proj, tau);
        self.mem_proj.ema_update_from(&online.mem_proj, tau);
        self.kind_emb.ema_update_from(&online.kind_emb, tau);
        self.stratum_emb.ema_update_from(&online.stratum_emb, tau);
        self.input_norm.ema_update_from(&online.input_norm, tau);
        for (dst, src) in self.gnn_layers.iter_mut().zip(online.gnn_layers.iter()) {
            dst.ema_update_from(src, tau);
        }
        self.cross_attn.ema_update_from(&online.cross_attn, tau);
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        let mut acc = self.ext_proj.grad_sq_norm::<B>(grads)
            + self.mem_proj.grad_sq_norm::<B>(grads)
            + self.kind_emb.grad_sq_norm(grads)
            + self.stratum_emb.grad_sq_norm(grads)
            + self.input_norm.grad_sq_norm(grads)
            + self.cross_attn.grad_sq_norm(grads);
        for layer in &self.gnn_layers {
            acc += layer.grad_sq_norm(grads);
        }
        acc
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
        self.ext_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.mem_proj.step_adamw(tracker, grads, lr, wd, scale);
        self.kind_emb.step_adamw(tracker, grads, lr, wd, scale);
        self.stratum_emb.step_adamw(tracker, grads, lr, wd, scale);
        self.input_norm.step_adamw(tracker, grads, lr, scale);
        for layer in &mut self.gnn_layers {
            layer.step_adamw(tracker, grads, lr, wd, scale);
        }
        self.cross_attn.step_adamw(tracker, grads, lr, wd, scale);
    }

    pub fn to_inner(&self) -> CouplingEncoder<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        CouplingEncoder {
            cfg: self.cfg.clone(),
            ext_proj: self.ext_proj.to_inner(),
            mem_proj: self.mem_proj.to_inner(),
            kind_emb: self.kind_emb.to_inner(),
            stratum_emb: self.stratum_emb.to_inner(),
            input_norm: self.input_norm.to_inner(),
            gnn_layers: self.gnn_layers.iter().map(RelationalGnnLayer::to_inner).collect(),
            cross_attn: self.cross_attn.to_inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        self.ext_proj.export_tensors(out);
        self.mem_proj.export_tensors(out);
        self.kind_emb.export_tensors(out);
        self.stratum_emb.export_tensors(out);
        self.input_norm.export_tensors(out);
        for layer in &self.gnn_layers {
            layer.export_tensors(out);
        }
        self.cross_attn.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        self.ext_proj.restore_tensors(blobs, cursor, device)?;
        self.mem_proj.restore_tensors(blobs, cursor, device)?;
        self.kind_emb.restore_tensors(blobs, cursor, device)?;
        self.stratum_emb.restore_tensors(blobs, cursor, device)?;
        self.input_norm.restore_tensors(blobs, cursor, device)?;
        for layer in &mut self.gnn_layers {
            layer.restore_tensors(blobs, cursor, device)?;
        }
        self.cross_attn.restore_tensors(blobs, cursor, device)
    }
}

/// Conditioned Hamiltonian potential $U_\theta(x, Z_t) \ge 0$ (`QNM-BRIDGE-SPEC.md` §3.3.3).
///
/// Supports both:
/// - `forward_autodiff`: native `burn` forward pass for contrastive Hamiltonian margin loss.
/// - `snapshot_f64`: folds $c_\theta(Z_t) + b_1$ once and converts weights into M1's `f64`
///   [`FrozenMlpPotential`] so `MidpointIntegrator` converges smoothly to $< 10^{-12}$ on CPU.
#[derive(Debug, Clone)]
pub struct ConditionedPotential<B: Backend> {
    n_generators: usize,
    hidden: usize,
    d_cross: usize,
    /// `[n_generators, hidden]` (transposed to `[hidden, n_generators]` when snapshotted to `nalgebra`).
    w1: Tensor<B, 2>,
    b1: Tensor<B, 1>,
    /// Per-feature context projection `[d_cross, hidden]` applied to generator-averaged $Z_t$.
    z_mean_proj: LinearParam<B>,
    /// Per-generator context contraction `[n_generators, hidden]` applied to $\sum_c Z_{t, i, c} / \sqrt{d_c}$.
    z_gen_proj: Tensor<B, 2>,
    w2: Tensor<B, 2>,
    b2: Tensor<B, 1>,
    w3: Tensor<B, 2>,
    b3: Tensor<B, 1>,
}

impl<B: Backend> ConditionedPotential<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let n = cfg.n_generators;
        let h = cfg.potential_hidden;
        // Modest initial scale keeps U_theta Lipschitz stiffness well inside k_max = 8 at cold start
        let scale = 0.35;
        let w1_vec: Vec<f32> = rng.xavier_vec(n, h).into_iter().map(|v| v * scale).collect();
        let w2_vec: Vec<f32> = rng.xavier_vec(h, h).into_iter().map(|v| v * scale).collect();
        let w3_vec: Vec<f32> = rng.xavier_vec(h, 1).into_iter().map(|v| v * scale).collect();
        let zg_vec: Vec<f32> = rng.xavier_vec(n, h).into_iter().map(|v| v * scale).collect();

        Self {
            n_generators: n,
            hidden: h,
            d_cross: cfg.d_cross,
            w1: Tensor::<B, 2>::from_data(TensorData::new(w1_vec, [n, h]), device).require_grad(),
            b1: Tensor::<B, 1>::zeros([h], device).require_grad(),
            z_mean_proj: LinearParam::init(cfg.d_cross, h, rng, device),
            z_gen_proj: Tensor::<B, 2>::from_data(TensorData::new(zg_vec, [n, h]), device)
                .require_grad(),
            w2: Tensor::<B, 2>::from_data(TensorData::new(w2_vec, [h, h]), device).require_grad(),
            b2: Tensor::<B, 1>::zeros([h], device).require_grad(),
            w3: Tensor::<B, 2>::from_data(TensorData::new(w3_vec, [h, 1]), device).require_grad(),
            b3: Tensor::<B, 1>::zeros([1], device).require_grad(),
        }
    }

    /// Computes context bias $c_\theta(Z_t) \in \mathbb{R}^{h}$ from $Z_t \in \mathbb{R}^{n \times d_c}$.
    pub fn context_bias(&self, z_t: &Tensor<B, 2>) -> Tensor<B, 1> {
        let z_mean = z_t.clone().mean_dim(0).reshape([self.d_cross]);
        let c_global = self.z_mean_proj.forward_1d(z_mean);
        let z_gen_scalar =
            z_t.clone().mean_dim(1).reshape([1, self.n_generators]); // [1, n]
        let c_gen = z_gen_scalar
            .matmul(self.z_gen_proj.clone())
            .reshape([self.hidden]);
        c_global + c_gen
    }

    /// Differentiable scalar evaluation $U_\theta(x, Z_t)$ for a single `(x, Z_t)` state pair.
    pub fn forward_single(&self, x: Tensor<B, 1>, z_t: &Tensor<B, 2>) -> Tensor<B, 1> {
        let c_z = self.context_bias(z_t);
        let h1 = (x
            .reshape([1, self.n_generators])
            .matmul(self.w1.clone())
            .reshape([self.hidden])
            + self.b1.clone()
            + c_z)
            .tanh();
        let h2 = (h1
            .reshape([1, self.hidden])
            .matmul(self.w2.clone())
            .reshape([self.hidden])
            + self.b2.clone())
        .tanh();
        let z3 = h2
            .reshape([1, self.hidden])
            .matmul(self.w3.clone())
            .reshape([1])
            + self.b3.clone();
        softplus(z3, 1.0)
    }

    /// Snapshots $U_\theta(\cdot, Z_t)$ into an `f64` [`FrozenMlpPotential`] for M1's `MidpointIntegrator`.
    pub fn snapshot_f64(&self, z_t: &Tensor<B, 2>) -> Result<FrozenMlpPotential, QnmError> {
        let effective_b1 = self.b1.clone() + self.context_bias(z_t);

        // Note: Linear/Burn weight is [in_dim, out_dim], whereas FrozenMlpPotential stores
        // W_k as [out_dim, in_dim] (`W_1 * p + b_1`). Transpose via DMatrix::from_row_slice!
        let w1_f64: Vec<f64> = tensor_to_f32_vec(&self.w1)
            .into_iter()
            .map(f64::from)
            .collect();
        let w1_mat = DMatrix::from_row_slice(self.n_generators, self.hidden, &w1_f64).transpose();

        let b1_f64: Vec<f64> = tensor_to_f32_vec(&effective_b1)
            .into_iter()
            .map(f64::from)
            .collect();
        let b1_vec = DVector::from_vec(b1_f64);

        let w2_f64: Vec<f64> = tensor_to_f32_vec(&self.w2)
            .into_iter()
            .map(f64::from)
            .collect();
        let w2_mat = DMatrix::from_row_slice(self.hidden, self.hidden, &w2_f64).transpose();

        let b2_f64: Vec<f64> = tensor_to_f32_vec(&self.b2)
            .into_iter()
            .map(f64::from)
            .collect();
        let b2_vec = DVector::from_vec(b2_f64);

        let w3_f64: Vec<f64> = tensor_to_f32_vec(&self.w3)
            .into_iter()
            .map(f64::from)
            .collect();
        let w3_vec = DVector::from_vec(w3_f64);

        let b3_scalar = f64::from(tensor_to_f32_vec(&self.b3)[0]);

        FrozenMlpPotential::new(w1_mat, b1_vec, w2_mat, b2_vec, w3_vec, b3_scalar)
    }

    /// Scales `w1`, `w2`, `w3` in-place (used in tests to construct stiff potentials for Invariant Gate drills).
    pub fn scale_weights_for_test(&mut self, factor: f32) {
        self.w1 = (self.w1.clone() * factor).detach().require_grad();
        self.w2 = (self.w2.clone() * factor).detach().require_grad();
        self.w3 = (self.w3.clone() * factor).detach().require_grad();
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        let mut acc = self.z_mean_proj.grad_sq_norm::<B>(grads);
        for t in [&self.w1, &self.z_gen_proj, &self.w2, &self.w3] {
            if let Some(g) = t.grad(grads) {
                acc += tensor_to_f32_vec(&(g.clone() * g).sum())[0];
            }
        }
        for t in [&self.b1, &self.b2, &self.b3] {
            if let Some(g) = t.grad(grads) {
                acc += tensor_to_f32_vec(&(g.clone() * g).sum())[0];
            }
        }
        acc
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
        tracker.update_2d::<B>(&mut self.w1, grads, lr, wd, scale);
        tracker.update_1d::<B>(&mut self.b1, grads, lr, 0.0, scale);
        self.z_mean_proj.step_adamw(tracker, grads, lr, wd, scale);
        tracker.update_2d::<B>(&mut self.z_gen_proj, grads, lr, wd, scale);
        tracker.update_2d::<B>(&mut self.w2, grads, lr, wd, scale);
        tracker.update_1d::<B>(&mut self.b2, grads, lr, 0.0, scale);
        tracker.update_2d::<B>(&mut self.w3, grads, lr, wd, scale);
        tracker.update_1d::<B>(&mut self.b3, grads, lr, 0.0, scale);
    }

    pub fn to_inner(&self) -> ConditionedPotential<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        ConditionedPotential {
            n_generators: self.n_generators,
            hidden: self.hidden,
            d_cross: self.d_cross,
            w1: self.w1.clone().inner(),
            b1: self.b1.clone().inner(),
            z_mean_proj: self.z_mean_proj.to_inner(),
            z_gen_proj: self.z_gen_proj.clone().inner(),
            w2: self.w2.clone().inner(),
            b2: self.b2.clone().inner(),
            w3: self.w3.clone().inner(),
            b3: self.b3.clone().inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        export_tensor_2d(&self.w1, out);
        export_tensor_1d(&self.b1, out);
        self.z_mean_proj.export_tensors(out);
        export_tensor_2d(&self.z_gen_proj, out);
        export_tensor_2d(&self.w2, out);
        export_tensor_1d(&self.b2, out);
        export_tensor_2d(&self.w3, out);
        export_tensor_1d(&self.b3, out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        restore_tensor_2d(&mut self.w1, blobs, cursor, device)?;
        restore_tensor_1d(&mut self.b1, blobs, cursor, device)?;
        self.z_mean_proj.restore_tensors(blobs, cursor, device)?;
        restore_tensor_2d(&mut self.z_gen_proj, blobs, cursor, device)?;
        restore_tensor_2d(&mut self.w2, blobs, cursor, device)?;
        restore_tensor_1d(&mut self.b2, blobs, cursor, device)?;
        restore_tensor_2d(&mut self.w3, blobs, cursor, device)?;
        restore_tensor_1d(&mut self.b3, blobs, cursor, device)
    }
}

/// Tangential impulse lift $\xi_t = L_\phi(\Delta \mathcal{G}_t) \in \mathbb{R}^n$ (`QNM-BRIDGE-SPEC.md` §3.3.3).
#[derive(Debug, Clone)]
pub struct ImpulseLiftHead<B: Backend> {
    n_generators: usize,
    fc1: LinearParam<B>,
    fc2: LinearParam<B>,
    max_impulse: f32,
}

impl<B: Backend> ImpulseLiftHead<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let in_dim = cfg.d_model * 2 + cfg.d_cross;
        Self {
            n_generators: cfg.n_generators,
            fc1: LinearParam::init(in_dim, cfg.d_model, rng, device),
            fc2: LinearParam::init(cfg.d_model, cfg.n_generators, rng, device),
            max_impulse: 0.5,
        }
    }

    /// Computes $\xi_t \in \mathbb{R}^n$ from `EncodedEgoState` and touched delta node positions.
    pub fn forward_lift_tensor(
        &self,
        encoded: &EncodedEgoState<B>,
        touched_positions: &[usize],
        device: &B::Device,
    ) -> Tensor<B, 1> {
        let [_, d_model] = encoded.node_embeddings.dims();
        let [_, d_cross] = encoded.generator_context.dims();
        let delta_summary = pool_positions_or_mean(&encoded.node_embeddings, touched_positions, device);
        let z_summary = encoded.generator_context.clone().mean_dim(0).reshape([d_cross]);
        let feat = Tensor::cat(
            vec![
                encoded.ego_latent.clone(),
                delta_summary.reshape([d_model]),
                z_summary,
            ],
            0,
        );
        let hidden = gelu(self.fc1.forward_1d(feat));
        self.fc2.forward_1d(hidden).tanh() * self.max_impulse
    }

    pub fn compute_lift_f64(
        &self,
        encoded: &EncodedEgoState<B>,
        touched_positions: &[usize],
        device: &B::Device,
    ) -> DVector<f64> {
        let t = self.forward_lift_tensor(encoded, touched_positions, device);
        let vec_f64: Vec<f64> = tensor_to_f32_vec(&t).into_iter().map(f64::from).collect();
        debug_assert_eq!(vec_f64.len(), self.n_generators);
        DVector::from_vec(vec_f64)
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

    pub fn to_inner(&self) -> ImpulseLiftHead<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        ImpulseLiftHead {
            n_generators: self.n_generators,
            fc1: self.fc1.to_inner(),
            fc2: self.fc2.to_inner(),
            max_impulse: self.max_impulse,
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

/// Unconstrained counterfactual coalgebra force probe $\tilde{f}_\phi(Z_t, a_t) = (\tilde{f}_p, \tilde{f}_w)$
/// (`QNM-BRIDGE-SPEC.md` §3.3.5) feeding M1's `boundary_stress_coalgebra`.
#[derive(Debug, Clone)]
pub struct ForceProbeHead<B: Backend> {
    n_generators: usize,
    m_edges: usize,
    trunk: LinearParam<B>,
    vertex_head: LinearParam<B>,
    edge_charge_head: LinearParam<B>,
}

impl<B: Backend> ForceProbeHead<B> {
    pub fn init(cfg: &CouplingConfig, rng: &mut DeterministicRng, device: &B::Device) -> Self {
        let in_dim = cfg.d_model * 2 + cfg.d_cross + cfg.d_action;
        Self {
            n_generators: cfg.n_generators,
            m_edges: cfg.m_edges,
            trunk: LinearParam::init(in_dim, cfg.d_model, rng, device),
            vertex_head: LinearParam::init(cfg.d_model, cfg.n_generators, rng, device),
            edge_charge_head: LinearParam::init(cfg.d_model, cfg.m_edges, rng, device),
        }
    }

    pub fn probe_f64(
        &self,
        encoded: &EncodedEgoState<B>,
        action_emb: &Tensor<B, 1>,
        touched_positions: &[usize],
        mutates_state: bool,
        device: &B::Device,
    ) -> CoalgebraForceProbe {
        let [_, d_model] = encoded.node_embeddings.dims();
        let touched = pool_positions_or_mean(&encoded.node_embeddings, touched_positions, device)
            .reshape([1, d_model]);
        let [_, d_action] = [1, action_emb.dims()[0]];
        let mut out = self.probe_batch_f64(
            encoded,
            &action_emb.clone().reshape([1, d_action]),
            &touched,
            &[mutates_state],
        );
        out.pop().expect("single probe")
    }

    /// Evaluates coalgebra force probes for a batch of `C` candidate actions in one GEMM pass.
    pub fn probe_batch_f64(
        &self,
        encoded: &EncodedEgoState<B>,
        action_embs: &Tensor<B, 2>,
        touched_pooled: &Tensor<B, 2>,
        mutates_flags: &[bool],
    ) -> Vec<CoalgebraForceProbe> {
        let [n_cands, _] = action_embs.dims();
        let [_, d_model] = encoded.node_embeddings.dims();
        let [_, d_cross] = encoded.generator_context.dims();
        let ego_rep = encoded
            .ego_latent
            .clone()
            .reshape([1, d_model])
            .repeat_dim(0, n_cands);
        let z_rep = encoded
            .generator_context
            .clone()
            .mean_dim(0)
            .reshape([1, d_cross])
            .repeat_dim(0, n_cands);
        let feat = Tensor::cat(
            vec![ego_rep, touched_pooled.clone(), z_rep, action_embs.clone()],
            1,
        );
        let h = gelu(self.trunk.forward_2d(feat));
        let fp_flat = tensor_to_f32_vec(&self.vertex_head.forward_2d(h.clone()));
        let fw_flat = tensor_to_f32_vec(&self.edge_charge_head.forward_2d(h));

        // Normalize by 1 / sqrt(n + m) so leaf-normal L2 stress is dimension-independent across souls
        let dim_norm = 1.0 / ((self.n_generators + self.m_edges).max(1) as f64).sqrt();
        let mut probes = Vec::with_capacity(n_cands);
        for c in 0..n_cands {
            let gain = (if mutates_flags[c] { 1.0_f64 } else { 0.25_f64 }) * dim_norm;
            let fp_slice = &fp_flat[c * self.n_generators..(c + 1) * self.n_generators];
            let fw_slice = &fw_flat[c * self.m_edges..(c + 1) * self.m_edges];
            probes.push(CoalgebraForceProbe {
                vertex_force: DVector::from_iterator(
                    self.n_generators,
                    fp_slice.iter().map(|&v| f64::from(v) * gain),
                ),
                edge_charge_force: DVector::from_iterator(
                    self.m_edges,
                    fw_slice.iter().map(|&v| f64::from(v) * gain),
                ),
            });
        }
        probes
    }

    pub(crate) fn grad_sq_norm(&self, grads: &B::Gradients) -> f32
    where
        B: AutodiffBackend,
    {
        self.trunk.grad_sq_norm::<B>(grads)
            + self.vertex_head.grad_sq_norm::<B>(grads)
            + self.edge_charge_head.grad_sq_norm::<B>(grads)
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
        self.trunk.step_adamw(tracker, grads, lr, wd, scale);
        self.vertex_head.step_adamw(tracker, grads, lr, wd, scale);
        self.edge_charge_head
            .step_adamw(tracker, grads, lr, wd, scale);
    }

    pub fn to_inner(&self) -> ForceProbeHead<B::InnerBackend>
    where
        B: AutodiffBackend,
    {
        ForceProbeHead {
            n_generators: self.n_generators,
            m_edges: self.m_edges,
            trunk: self.trunk.to_inner(),
            vertex_head: self.vertex_head.to_inner(),
            edge_charge_head: self.edge_charge_head.to_inner(),
        }
    }

    pub(crate) fn export_tensors(&self, out: &mut Vec<TensorBlobDto>) {
        self.trunk.export_tensors(out);
        self.vertex_head.export_tensors(out);
        self.edge_charge_head.export_tensors(out);
    }

    pub(crate) fn restore_tensors(
        &mut self,
        blobs: &[TensorBlobDto],
        cursor: &mut usize,
        device: &B::Device,
    ) -> Result<(), QnmError> {
        self.trunk.restore_tensors(blobs, cursor, device)?;
        self.vertex_head.restore_tensors(blobs, cursor, device)?;
        self.edge_charge_head.restore_tensors(blobs, cursor, device)
    }
}

/// Mean-pools specific node rows in `node_embeddings` (`[N_act, d]`), falling back to global mean
/// when `positions` is empty (strictly invariant to ordering of `positions`).
pub(crate) fn pool_positions_or_mean<B: Backend>(
    node_embeddings: &Tensor<B, 2>,
    positions: &[usize],
    device: &B::Device,
) -> Tensor<B, 2> {
    let [n_act, d] = node_embeddings.dims();
    let valid: Vec<i64> = positions
        .iter()
        .copied()
        .filter(|&idx| idx < n_act)
        .map(|idx| idx as i64)
        .collect();
    if valid.is_empty() {
        node_embeddings.clone().mean_dim(0).reshape([1, d])
    } else {
        let len = valid.len();
        let idx_t = Tensor::<B, 1, Int>::from_data(TensorData::new(valid, [len]), device);
        node_embeddings
            .clone()
            .select(0, idx_t)
            .mean_dim(0)
            .reshape([1, d])
    }
}

/// Multi-scale log-time continuous Fourier decay encoding $\gamma(\Delta t)$ (`[E, 2 * n_freqs]`).
fn build_time_fourier(dt_ms: &[f32], n_freqs: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(dt_ms.len() * n_freqs * 2);
    for &dt in dt_ms {
        let log_sec = (1.0 + (dt.max(0.0) / 1000.0)).ln();
        let recency = (-0.05 * log_sec).exp();
        for k in 0..n_freqs {
            let freq = 2.0_f32.powi(k as i32) * 0.25;
            let angle = freq * log_sec;
            out.push(recency * angle.cos());
            out.push(recency * angle.sin());
        }
    }
    out
}
