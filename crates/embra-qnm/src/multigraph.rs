//! Unified 3-Stratum Heterogeneous Temporal Multigraph (`QNM-BRIDGE-SPEC.md` §3.2).
//!
//! Maintains bounded in-memory state across the **Cognitive**, **Somatic**, and **Collective**
//! strata, applies event-driven node/edge deltas with exponential-decay temporal node memory
//! $s_v(t) \in \mathbb{R}^d$, enforces stratum-specific pinning and LRU/windowed eviction, and
//! extracts canonical, insertion-order-independent $L$-hop active ego-subgraphs with anchor
//! topological biases $b_{\text{topo}}(i, v)$.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::{GraphPoissonAlgebra, QnmError};

/// Number of architectural graph strata (`Cognitive`, `Somatic`, `Collective`).
pub const NUM_STRATA: usize = 3;

/// Number of indexed node kinds (`18` canonical kinds + `Other`).
pub const NUM_NODE_KINDS: usize = 19;

/// Number of indexed relation kinds (`26` canonical kinds + `Other`).
pub const NUM_RELATION_KINDS: usize = 27;

/// Default node temporal memory dimension $d$ (`QNM-BRIDGE-SPEC.md` §3.2).
pub const DEFAULT_NODE_MEMORY_DIM: usize = 128;

/// Default external feature vector dimension (`embra-brain` `bge-small-en-v1.5` `EMBEDDING_DIM`).
pub const DEFAULT_EXTERNAL_FEATURE_DIM: usize = 384;

/// Default $L$-hop radius for active ego-subgraph extraction (`QNM-BRIDGE-SPEC.md` §3.3).
pub const DEFAULT_EGO_HOPS: usize = 2;

/// Default active ego-subgraph node cap $|\mathcal{V}_t^{\text{act}}| \le 512$.
pub const DEFAULT_MAX_EGO_NODES: usize = 512;

/// Default active ego-subgraph edge cap.
pub const DEFAULT_MAX_EGO_EDGES: usize = 2048;

/// Default trailing `SwarmFrame` window cap $N_{\text{frames}} = 256$.
pub const DEFAULT_MAX_SWARM_FRAMES: usize = 256;

/// Default unpinned Cognitive node RAM cache cap (backed upstream by `wardsondb`).
pub const DEFAULT_MAX_UNPINNED_COGNITIVE_NODES: usize = 2048;

/// Architectural stratum of a multigraph vertex (`QNM-BRIDGE-SPEC.md` §3.2 & §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Stratum {
    Cognitive = 0,
    Somatic = 1,
    Collective = 2,
}

impl Stratum {
    pub const fn as_index(self) -> usize {
        self as usize
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cognitive => "cognitive",
            Self::Somatic => "somatic",
            Self::Collective => "collective",
        }
    }

    pub fn from_wire_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cognitive" | "stratum_cognitive" => Some(Self::Cognitive),
            "somatic" | "stratum_somatic" => Some(Self::Somatic),
            "collective" | "stratum_collective" => Some(Self::Collective),
            _ => None,
        }
    }
}

/// Typed vertex category $\tau_V(v)$ across the 3 strata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NodeKind {
    // Cognitive (0..=6)
    IdentityAnchor = 0,
    KgSemantic = 1,
    KgProcedural = 2,
    KgEntry = 3,
    SessionTurn = 4,
    ToolCall = 5,
    GuardianCap = 6,
    // Somatic (7..=11)
    ServiceUnit = 7,
    ComputeDevice = 8,
    NetInterface = 9,
    ProviderEndpoint = 10,
    StorageSlot = 11,
    // Collective (12..=17)
    SwarmPeer = 12,
    SwarmCharter = 13,
    SwarmFrame = 14,
    ClearanceGrant = 15,
    SwarmBudget = 16,
    LedgerHead = 17,
    // Forward-compatible bucket (18)
    Other = 18,
}

impl NodeKind {
    pub const fn as_index(self) -> usize {
        self as usize
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim() {
            "IdentityAnchor" | "identity_anchor" => Self::IdentityAnchor,
            "KgSemantic" | "kg_semantic" => Self::KgSemantic,
            "KgProcedural" | "kg_procedural" => Self::KgProcedural,
            "KgEntry" | "kg_entry" => Self::KgEntry,
            "SessionTurn" | "session_turn" => Self::SessionTurn,
            "ToolCall" | "tool_call" => Self::ToolCall,
            "GuardianCap" | "guardian_cap" => Self::GuardianCap,
            "ServiceUnit" | "service_unit" => Self::ServiceUnit,
            "ComputeDevice" | "compute_device" => Self::ComputeDevice,
            "NetInterface" | "net_interface" => Self::NetInterface,
            "ProviderEndpoint" | "provider_endpoint" => Self::ProviderEndpoint,
            "StorageSlot" | "storage_slot" => Self::StorageSlot,
            "SwarmPeer" | "swarm_peer" => Self::SwarmPeer,
            "SwarmCharter" | "swarm_charter" => Self::SwarmCharter,
            "SwarmFrame" | "swarm_frame" => Self::SwarmFrame,
            "ClearanceGrant" | "clearance_grant" => Self::ClearanceGrant,
            "SwarmBudget" | "swarm_budget" => Self::SwarmBudget,
            "LedgerHead" | "ledger_head" => Self::LedgerHead,
            _ => Self::Other,
        }
    }

    pub const fn default_stratum(self) -> Stratum {
        match self {
            Self::IdentityAnchor
            | Self::KgSemantic
            | Self::KgProcedural
            | Self::KgEntry
            | Self::SessionTurn
            | Self::ToolCall
            | Self::GuardianCap
            | Self::Other => Stratum::Cognitive,
            Self::ServiceUnit
            | Self::ComputeDevice
            | Self::NetInterface
            | Self::ProviderEndpoint
            | Self::StorageSlot => Stratum::Somatic,
            Self::SwarmPeer
            | Self::SwarmCharter
            | Self::SwarmFrame
            | Self::ClearanceGrant
            | Self::SwarmBudget
            | Self::LedgerHead => Stratum::Collective,
        }
    }

    /// True if this node kind is pinned resident by default eviction policy (`QNM-BRIDGE-SPEC.md` §3.2).
    pub const fn is_pinned_by_policy(self, stratum: Stratum) -> bool {
        match stratum {
            Stratum::Somatic => true,
            Stratum::Cognitive => matches!(self, Self::IdentityAnchor),
            Stratum::Collective => !matches!(self, Self::SwarmFrame | Self::Other),
        }
    }

    /// True if this node kind is an actionable Knowledge Graph node eligible for `QueryCognitiveFrame` foresight.
    pub const fn is_foresight_kg_kind(self) -> bool {
        matches!(self, Self::KgSemantic | Self::KgProcedural | Self::KgEntry)
    }

    /// Eviction priority tier for unpinned Cognitive nodes (`0` = evicted earliest, e.g. `KgEntry`).
    const fn cognitive_eviction_tier(self) -> u8 {
        match self {
            Self::KgEntry | Self::ToolCall | Self::SessionTurn | Self::Other => 0,
            Self::KgSemantic | Self::KgProcedural | Self::GuardianCap => 1,
            Self::IdentityAnchor => u8::MAX,
            _ => 0,
        }
    }
}

/// Typed edge relation $\tau_E(e)$ across the 3 strata and sealed identity vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RelationKind {
    // Cognitive (0..=4)
    ProjectedFrom = 0,
    Supersedes = 1,
    InvokesTool = 2,
    RequiresCap = 3,
    CitesMemory = 4,
    // Somatic (5..=9)
    SupervisedBy = 5,
    HostedOnDevice = 6,
    RoutedVia = 7,
    Throttles = 8,
    BacksDb = 9,
    // Collective (10..=14)
    AttestedByLink = 10,
    GovernedByCharter = 11,
    DelegatesAct = 12,
    ConsumesBudget = 13,
    CommitsLedger = 14,
    // Knowledge & Sealed Identity Relations (15..=25)
    RelatedTo = 15,
    Enables = 16,
    Refines = 17,
    Contradicts = 18,
    DependsOn = 19,
    DerivedFrom = 20,
    HasTrait = 21,
    HoldsValue = 22,
    Serves = 23,
    LoyalTo = 24,
    DerivesFormFrom = 25,
    // Forward-compatible bucket (26)
    Other = 26,
}

impl RelationKind {
    pub const fn as_index(self) -> usize {
        self as usize
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim() {
            "projected_from" => Self::ProjectedFrom,
            "supersedes" => Self::Supersedes,
            "invokes_tool" => Self::InvokesTool,
            "requires_cap" => Self::RequiresCap,
            "cites_memory" => Self::CitesMemory,
            "supervised_by" => Self::SupervisedBy,
            "hosted_on_device" => Self::HostedOnDevice,
            "routed_via" => Self::RoutedVia,
            "throttles" => Self::Throttles,
            "backs_db" => Self::BacksDb,
            "attested_by_link" => Self::AttestedByLink,
            "governed_by_charter" => Self::GovernedByCharter,
            "delegates_act" => Self::DelegatesAct,
            "consumes_budget" => Self::ConsumesBudget,
            "commits_ledger" => Self::CommitsLedger,
            "related_to" => Self::RelatedTo,
            "enables" => Self::Enables,
            "refines" => Self::Refines,
            "contradicts" => Self::Contradicts,
            "depends_on" => Self::DependsOn,
            "derived_from" => Self::DerivedFrom,
            "has_trait" => Self::HasTrait,
            "holds_value" => Self::HoldsValue,
            "serves" => Self::Serves,
            "loyal_to" => Self::LoyalTo,
            "derives_form_from" => Self::DerivesFormFrom,
            _ => Self::Other,
        }
    }
}

/// Configuration for [`TemporalMultigraph`] memory dimensions, eviction caps, and ego extraction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultigraphConfig {
    pub memory_dim: usize,
    pub external_feature_dim: usize,
    pub memory_decay_tau_sec: f32,
    pub ego_hops: usize,
    pub max_ego_nodes: usize,
    pub max_ego_edges: usize,
    pub max_unpinned_cognitive_nodes: usize,
    pub max_swarm_frames: usize,
    pub recent_root_budget: usize,
    pub topo_hop_penalty: f32,
    pub topo_far_penalty: f32,
}

impl Default for MultigraphConfig {
    fn default() -> Self {
        Self {
            memory_dim: DEFAULT_NODE_MEMORY_DIM,
            external_feature_dim: DEFAULT_EXTERNAL_FEATURE_DIM,
            memory_decay_tau_sec: 300.0,
            ego_hops: DEFAULT_EGO_HOPS,
            max_ego_nodes: DEFAULT_MAX_EGO_NODES,
            max_ego_edges: DEFAULT_MAX_EGO_EDGES,
            max_unpinned_cognitive_nodes: DEFAULT_MAX_UNPINNED_COGNITIVE_NODES,
            max_swarm_frames: DEFAULT_MAX_SWARM_FRAMES,
            recent_root_budget: 32,
            topo_hop_penalty: 0.75,
            topo_far_penalty: 3.0,
        }
    }
}

/// Portable node mutation delta mirroring `embra.qnm.v1.NodeDelta`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeDeltaSpec {
    pub node_id: String,
    pub stratum: Stratum,
    pub node_kind: String,
    pub removed: bool,
    pub feature_vec: Vec<f32>,
    pub attrs: BTreeMap<String, String>,
    pub timestamp_ms: u64,
}

/// Portable edge mutation delta mirroring `embra.qnm.v1.EdgeDelta`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeDeltaSpec {
    pub src_id: String,
    pub dst_id: String,
    pub relation: String,
    pub removed: bool,
    pub weight: f32,
    pub timestamp_ms: u64,
}

/// Stored vertex inside [`TemporalMultigraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultigraphNode {
    pub node_id: String,
    pub stratum: Stratum,
    pub kind: NodeKind,
    pub raw_kind: String,
    /// `Some(i)` ($i \in 0..n$) iff this vertex is the $i$-th sealed `IdentityAnchor` generator.
    pub anchor_index: Option<usize>,
    pub pinned: bool,
    pub last_timestamp_ms: u64,
    /// Temporal memory vector $s_v(t) \in \mathbb{R}^d$.
    pub memory_vec: Vec<f32>,
    /// Fixed-width (`external_feature_dim`) adapted external embedding / telemetry vector.
    pub adapted_features: Vec<f32>,
    pub attrs: BTreeMap<String, String>,
}

/// Stored directed edge inside [`TemporalMultigraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultigraphEdge {
    pub src_id: String,
    pub dst_id: String,
    pub kind: RelationKind,
    pub raw_relation: String,
    pub weight: f32,
    pub timestamp_ms: u64,
    /// True for sealed identity-graph edges seeded at initialization (never removed by world churn).
    pub sealed: bool,
}

/// Summary statistics returned after applying a batch of world deltas.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaIngestStats {
    pub nodes_upserted: usize,
    pub nodes_removed: usize,
    pub edges_upserted: usize,
    pub edges_removed: usize,
    pub cognitive_evicted: usize,
    pub swarm_frames_evicted: usize,
    pub touched_node_ids: Vec<String>,
}

/// Extracted $L$-hop active ego-subgraph ready for relational GNN & generator cross-attention.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EgoSubgraph {
    pub now_ms: u64,
    pub n_anchors: usize,
    pub memory_dim: usize,
    pub external_feature_dim: usize,
    /// Canonical ordered active node IDs ($|\mathcal{V}_t^{\text{act}}| \le \text{max\_ego\_nodes}$).
    pub node_ids: Vec<String>,
    pub strata: Vec<Stratum>,
    pub node_kinds: Vec<NodeKind>,
    pub anchor_indices: Vec<Option<usize>>,
    pub last_timestamps_ms: Vec<u64>,
    /// Flattened row-major `[N_act, memory_dim]` temporal memory matrix.
    pub node_memories: Vec<f32>,
    /// Flattened row-major `[N_act, external_feature_dim]` adapted external features.
    pub external_features: Vec<f32>,
    /// Directed edge source indices in `0..node_ids.len()`.
    pub edge_src: Vec<usize>,
    /// Directed edge destination indices in `0..node_ids.len()`.
    pub edge_dst: Vec<usize>,
    pub edge_kinds: Vec<RelationKind>,
    pub edge_weights: Vec<f32>,
    /// Elapsed milliseconds $\max(0, t_{\text{now}} - t_u)$ per edge source vertex.
    pub edge_dt_ms: Vec<f32>,
    /// Flattened row-major `[n_anchors, N_act]` topological bias matrix $b_{\text{topo}}(i, v)$.
    pub topo_bias: Vec<f32>,
}

impl EgoSubgraph {
    pub fn num_nodes(&self) -> usize {
        self.node_ids.len()
    }

    pub fn num_edges(&self) -> usize {
        self.edge_src.len()
    }

    pub fn node_position(&self, node_id: &str) -> Option<usize> {
        self.node_ids.iter().position(|id| id == node_id)
    }

    /// Returns a vertex-permuted copy of this `EgoSubgraph` where `new_pos = inv_perm[old_pos]`
    /// (`new_nodes[k] = old_nodes[perm[k]]`), remapping all edge endpoints and `topo_bias` columns.
    /// Used in tests to certify strict GNN equivariance and Cross-Attention / JEPA permutation invariance.
    pub fn permuted(&self, perm: &[usize]) -> Result<Self, QnmError> {
        let n_act = self.num_nodes();
        if perm.len() != n_act {
            return Err(QnmError::DimensionMismatch {
                expected: n_act,
                actual: perm.len(),
                context: "EgoSubgraph::permuted perm length",
            });
        }
        let mut inv_perm = vec![usize::MAX; n_act];
        for (new_idx, &old_idx) in perm.iter().enumerate() {
            if old_idx >= n_act || inv_perm[old_idx] != usize::MAX {
                return Err(QnmError::InvalidGraph(
                    "EgoSubgraph::permuted requires a valid bijection of 0..num_nodes".to_string(),
                ));
            }
            inv_perm[old_idx] = new_idx;
        }

        let mut node_memories = vec![0.0_f32; n_act * self.memory_dim];
        let mut external_features = vec![0.0_f32; n_act * self.external_feature_dim];
        for (new_idx, &old_idx) in perm.iter().enumerate() {
            node_memories[new_idx * self.memory_dim..(new_idx + 1) * self.memory_dim]
                .copy_from_slice(
                    &self.node_memories[old_idx * self.memory_dim..(old_idx + 1) * self.memory_dim],
                );
            external_features
                [new_idx * self.external_feature_dim..(new_idx + 1) * self.external_feature_dim]
                .copy_from_slice(
                    &self.external_features[old_idx * self.external_feature_dim
                        ..(old_idx + 1) * self.external_feature_dim],
                );
        }

        let mut topo_bias = vec![0.0_f32; self.n_anchors * n_act];
        for anchor_i in 0..self.n_anchors {
            for (new_idx, &old_idx) in perm.iter().enumerate() {
                topo_bias[anchor_i * n_act + new_idx] =
                    self.topo_bias[anchor_i * n_act + old_idx];
            }
        }

        // Remap edge vertex indices (keeping edge order or sorting canonically; GNN scatter is invariant to both)
        let edge_src = self.edge_src.iter().map(|&u| inv_perm[u]).collect();
        let edge_dst = self.edge_dst.iter().map(|&v| inv_perm[v]).collect();

        Ok(Self {
            now_ms: self.now_ms,
            n_anchors: self.n_anchors,
            memory_dim: self.memory_dim,
            external_feature_dim: self.external_feature_dim,
            node_ids: perm.iter().map(|&i| self.node_ids[i].clone()).collect(),
            strata: perm.iter().map(|&i| self.strata[i]).collect(),
            node_kinds: perm.iter().map(|&i| self.node_kinds[i]).collect(),
            anchor_indices: perm.iter().map(|&i| self.anchor_indices[i]).collect(),
            last_timestamps_ms: perm.iter().map(|&i| self.last_timestamps_ms[i]).collect(),
            node_memories,
            external_features,
            edge_src,
            edge_dst,
            edge_kinds: self.edge_kinds.clone(),
            edge_weights: self.edge_weights.clone(),
            edge_dt_ms: self.edge_dt_ms.clone(),
            topo_bias,
        })
    }
}

/// Bounded 3-stratum temporal multigraph $\mathcal{G}_t = (\mathcal{V}_t, \mathcal{E}_t, \tau_V, \tau_E)$.
#[derive(Debug, Clone)]
pub struct TemporalMultigraph {
    config: MultigraphConfig,
    anchor_ids: Vec<String>,
    nodes: BTreeMap<String, MultigraphNode>,
    edges: BTreeMap<(String, String, String), MultigraphEdge>,
    outgoing: BTreeMap<String, BTreeSet<(String, String)>>,
    incoming: BTreeMap<String, BTreeSet<(String, String)>>,
    latest_timestamp_ms: u64,
}

impl TemporalMultigraph {
    /// Initialize a multigraph pre-seeded with the $n$ pinned `IdentityAnchor` vertices and
    /// $m$ bidirectional sealed edges of `alg`.
    pub fn from_sealed_algebra(alg: &GraphPoissonAlgebra, config: MultigraphConfig) -> Self {
        let mut nodes = BTreeMap::new();
        let mut edges = BTreeMap::new();
        let mut outgoing: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
        let mut incoming: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();

        let anchor_ids = alg.ids().to_vec();
        let n = anchor_ids.len();

        for (idx, (id, ntype)) in alg.ids().iter().zip(alg.node_types().iter()).enumerate() {
            // Deterministic orthogonal/Fourier anchor memory seed so distinct anchors carry distinct priors
            let mut mem = vec![0.0_f32; config.memory_dim];
            let mut ext = vec![0.0_f32; config.external_feature_dim];
            let inertia_f = alg.inertia()[idx] as f32;
            let phase = (idx as f32 + 1.0) / (n.max(1) as f32);
            for (d, slot) in mem.iter_mut().enumerate() {
                let freq = ((d / 2) + 1) as f32 * std::f32::consts::PI;
                *slot = if d % 2 == 0 {
                    (freq * phase).sin() * 0.25
                } else {
                    (freq * phase).cos() * 0.25
                };
            }
            if !ext.is_empty() {
                ext[0] = 1.0 / inertia_f.max(1e-3);
                if ext.len() > 1 {
                    ext[1] = phase;
                }
            }
            let mut attrs = BTreeMap::new();
            attrs.insert("sealed_type".to_string(), ntype.clone());

            nodes.insert(
                id.clone(),
                MultigraphNode {
                    node_id: id.clone(),
                    stratum: Stratum::Cognitive,
                    kind: NodeKind::IdentityAnchor,
                    raw_kind: "IdentityAnchor".to_string(),
                    anchor_index: Some(idx),
                    pinned: true,
                    last_timestamp_ms: 0,
                    memory_vec: mem,
                    adapted_features: ext,
                    attrs,
                },
            );
        }

        // Seed undirected/bidirectional sealed core edges weighted by w_seal
        for (edge_k, &[u, v]) in alg.edges().iter().enumerate() {
            let u_id = &anchor_ids[u];
            let v_id = &anchor_ids[v];
            let w = alg.w_seal()[edge_k] as f32;
            let rel_kind = if w < 0.0 {
                RelationKind::Contradicts
            } else {
                RelationKind::RelatedTo
            };
            let rel_str = if w < 0.0 {
                "contradicts".to_string()
            } else {
                "related_to".to_string()
            };

            for (src, dst) in [(u_id, v_id), (v_id, u_id)] {
                let key = (src.clone(), dst.clone(), rel_str.clone());
                edges.insert(
                    key,
                    MultigraphEdge {
                        src_id: src.clone(),
                        dst_id: dst.clone(),
                        kind: rel_kind,
                        raw_relation: rel_str.clone(),
                        weight: w,
                        timestamp_ms: 0,
                        sealed: true,
                    },
                );
                outgoing
                    .entry(src.clone())
                    .or_default()
                    .insert((dst.clone(), rel_str.clone()));
                incoming
                    .entry(dst.clone())
                    .or_default()
                    .insert((src.clone(), rel_str.clone()));
            }
        }

        Self {
            config,
            anchor_ids,
            nodes,
            edges,
            outgoing,
            incoming,
            latest_timestamp_ms: 0,
        }
    }

    pub const fn config(&self) -> &MultigraphConfig {
        &self.config
    }

    pub fn num_nodes(&self) -> usize {
        self.nodes.len()
    }

    pub fn num_edges(&self) -> usize {
        self.edges.len()
    }

    pub const fn latest_timestamp_ms(&self) -> u64 {
        self.latest_timestamp_ms
    }

    pub fn anchor_ids(&self) -> &[String] {
        &self.anchor_ids
    }

    pub fn get_node(&self, node_id: &str) -> Option<&MultigraphNode> {
        self.nodes.get(node_id)
    }

    pub fn nodes_iter(&self) -> impl Iterator<Item = &MultigraphNode> {
        self.nodes.values()
    }

    /// Apply a batch of node and edge deltas in an insertion-order-independent manner:
    /// deltas within a batch are canonically sorted by `(timestamp_ms, removed, id)` before
    /// application, and stratum eviction policies run deterministically afterward.
    pub fn apply_deltas(
        &mut self,
        node_deltas: &[NodeDeltaSpec],
        edge_deltas: &[EdgeDeltaSpec],
    ) -> DeltaIngestStats {
        let mut stats = DeltaIngestStats::default();
        let mut touched = BTreeSet::new();

        let mut sorted_nodes: Vec<&NodeDeltaSpec> = node_deltas.iter().collect();
        sorted_nodes.sort_by(|a, b| {
            (a.timestamp_ms, a.removed, &a.node_id).cmp(&(b.timestamp_ms, b.removed, &b.node_id))
        });

        for nd in sorted_nodes {
            if nd.node_id.is_empty() {
                continue;
            }
            self.latest_timestamp_ms = self.latest_timestamp_ms.max(nd.timestamp_ms);
            if nd.removed {
                // Never allow world deltas to delete sealed IdentityAnchor nodes.
                if self
                    .nodes
                    .get(&nd.node_id)
                    .is_some_and(|existing| existing.anchor_index.is_some())
                {
                    continue;
                }
                if self.remove_node_internal(&nd.node_id) {
                    stats.nodes_removed += 1;
                }
                continue;
            }

            self.upsert_node_internal(nd);
            touched.insert(nd.node_id.clone());
            stats.nodes_upserted += 1;
        }

        let mut sorted_edges: Vec<&EdgeDeltaSpec> = edge_deltas.iter().collect();
        sorted_edges.sort_by(|a, b| {
            (a.timestamp_ms, a.removed, &a.src_id, &a.dst_id, &a.relation).cmp(&(
                b.timestamp_ms,
                b.removed,
                &b.src_id,
                &b.dst_id,
                &b.relation,
            ))
        });

        for ed in sorted_edges {
            if ed.src_id.is_empty() || ed.dst_id.is_empty() || ed.relation.is_empty() {
                continue;
            }
            self.latest_timestamp_ms = self.latest_timestamp_ms.max(ed.timestamp_ms);
            let key = (ed.src_id.clone(), ed.dst_id.clone(), ed.relation.clone());
            if ed.removed {
                if self.edges.get(&key).is_some_and(|e| e.sealed) {
                    continue;
                }
                if self.edges.remove(&key).is_some() {
                    if let Some(out) = self.outgoing.get_mut(&ed.src_id) {
                        out.remove(&(ed.dst_id.clone(), ed.relation.clone()));
                    }
                    if let Some(inc) = self.incoming.get_mut(&ed.dst_id) {
                        inc.remove(&(ed.src_id.clone(), ed.relation.clone()));
                    }
                    stats.edges_removed += 1;
                }
                continue;
            }

            // Ensure placeholder endpoints exist if an edge arrives ahead of its node delta.
            self.ensure_implicit_endpoint(&ed.src_id, ed.timestamp_ms);
            self.ensure_implicit_endpoint(&ed.dst_id, ed.timestamp_ms);

            let preserve_sealed = self.edges.get(&key).is_some_and(|e| e.sealed);
            let weight = if ed.weight == 0.0 { 1.0 } else { ed.weight };
            self.edges.insert(
                key,
                MultigraphEdge {
                    src_id: ed.src_id.clone(),
                    dst_id: ed.dst_id.clone(),
                    kind: RelationKind::from_wire_str(&ed.relation),
                    raw_relation: ed.relation.clone(),
                    weight,
                    timestamp_ms: ed.timestamp_ms,
                    sealed: preserve_sealed,
                },
            );
            self.outgoing
                .entry(ed.src_id.clone())
                .or_default()
                .insert((ed.dst_id.clone(), ed.relation.clone()));
            self.incoming
                .entry(ed.dst_id.clone())
                .or_default()
                .insert((ed.src_id.clone(), ed.relation.clone()));
            touched.insert(ed.src_id.clone());
            touched.insert(ed.dst_id.clone());
            stats.edges_upserted += 1;
        }

        let (cog_evicted, frame_evicted) = self.enforce_eviction_budgets();
        stats.cognitive_evicted = cog_evicted;
        stats.swarm_frames_evicted = frame_evicted;
        touched.retain(|id| self.nodes.contains_key(id));
        stats.touched_node_ids = touched.into_iter().collect();
        stats
    }

    /// Smoothly fold updated contextual GNN embeddings $h_v(t) \in \mathbb{R}^d$ back into
    /// persistent node memories $s_v(t) \leftarrow (1 - \alpha) s_v(t) + \alpha h_v(t)$.
    pub fn write_back_memories(
        &mut self,
        node_ids: &[String],
        contextual_flat: &[f32],
        alpha: f32,
    ) -> Result<(), QnmError> {
        let d = self.config.memory_dim;
        if contextual_flat.len() != node_ids.len() * d {
            return Err(QnmError::DimensionMismatch {
                expected: node_ids.len() * d,
                actual: contextual_flat.len(),
                context: "TemporalMultigraph::write_back_memories",
            });
        }
        let blend = alpha.clamp(0.0, 1.0);
        for (i, id) in node_ids.iter().enumerate() {
            if let Some(node) = self.nodes.get_mut(id) {
                let slice = &contextual_flat[i * d..(i + 1) * d];
                for (m_slot, &h_val) in node.memory_vec.iter_mut().zip(slice.iter()) {
                    if h_val.is_finite() {
                        *m_slot = (1.0 - blend) * (*m_slot) + blend * h_val;
                    }
                }
            }
        }
        Ok(())
    }

    /// Extract the bounded $L$-hop active ego-subgraph $\mathcal{V}_t^{\text{act}}$
    /// (`QNM-BRIDGE-SPEC.md` §3.3) around `seed_node_ids`, sealed `IdentityAnchor` nodes, and
    /// recent activity across all 3 strata.
    pub fn extract_ego_subgraph(&self, now_ms: u64, seed_node_ids: &[String]) -> EgoSubgraph {
        let effective_now = now_ms.max(self.latest_timestamp_ms);
        let seed_set: BTreeSet<&str> = seed_node_ids
            .iter()
            .map(String::as_str)
            .filter(|id| self.nodes.contains_key(*id))
            .collect();

        // Collect recent roots across non-anchor world nodes so active Somatic/Collective/Cognitive
        // nodes participate even before explicit edges tie them to an anchor.
        let mut non_anchor_recency: Vec<(Reverse<u64>, &str)> = self
            .nodes
            .values()
            .filter(|n| n.anchor_index.is_none())
            .map(|n| (Reverse(n.last_timestamp_ms), n.node_id.as_str()))
            .collect();
        non_anchor_recency.sort_unstable();
        let recent_roots: BTreeSet<&str> = non_anchor_recency
            .into_iter()
            .take(self.config.recent_root_budget)
            .map(|(_, id)| id)
            .collect();

        // Multi-source undirected L-hop BFS from seeds + anchors + recent roots
        let mut hop_dist: BTreeMap<&str, usize> = BTreeMap::new();
        let mut queue: VecDeque<(&str, usize)> = VecDeque::new();

        for id in self.nodes.keys() {
            let s = id.as_str();
            let is_root = seed_set.contains(s)
                || recent_roots.contains(s)
                || self.nodes[s].anchor_index.is_some();
            if is_root {
                hop_dist.insert(s, 0);
                queue.push_back((s, 0));
            }
        }

        while let Some((curr, dist)) = queue.pop_front() {
            if dist >= self.config.ego_hops {
                continue;
            }
            for neighbor in self.undirected_neighbors(curr) {
                if !hop_dist.contains_key(neighbor) {
                    hop_dist.insert(neighbor, dist + 1);
                    queue.push_back((neighbor, dist + 1));
                }
            }
        }

        // Canonical ranking of reachable nodes (100% independent of insertion order):
        //   tier 0: IdentityAnchor (ordered by anchor_index)
        //   tier 1: Explicit caller seed_node_ids
        //   tier 2: Pinned Somatic / Collective resident nodes
        //   tier 3: Dynamic reachable nodes by (hop_dist asc, last_timestamp_ms desc, node_id asc)
        type CandidateRankKey<'a> = (u8, usize, Reverse<u64>, &'a str);
        let mut ranked_candidates: Vec<(CandidateRankKey<'_>, &MultigraphNode)> =
            hop_dist
                .iter()
                .filter_map(|(&id, &dist)| {
                    let node = self.nodes.get(id)?;
                    let tier = if node.anchor_index.is_some() {
                        0
                    } else if seed_set.contains(id) {
                        1
                    } else if node.pinned {
                        2
                    } else {
                        3
                    };
                    let secondary = node.anchor_index.unwrap_or(dist);
                    Some((
                        (tier, secondary, Reverse(node.last_timestamp_ms), id),
                        node,
                    ))
                })
                .collect();
        ranked_candidates.sort_by(|a, b| a.0.cmp(&b.0));
        ranked_candidates.truncate(self.config.max_ego_nodes);

        // Final canonical vertex ordering within EgoSubgraph: sorted by node_id so any two runs
        // producing the same active vertex set emit identical row order.
        let mut active_nodes: Vec<&MultigraphNode> =
            ranked_candidates.into_iter().map(|(_, n)| n).collect();
        active_nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

        let n_act = active_nodes.len();
        let mut active_index: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, node) in active_nodes.iter().enumerate() {
            active_index.insert(node.node_id.as_str(), i);
        }

        let d_mem = self.config.memory_dim;
        let d_ext = self.config.external_feature_dim;
        let mut node_ids = Vec::with_capacity(n_act);
        let mut strata = Vec::with_capacity(n_act);
        let mut node_kinds = Vec::with_capacity(n_act);
        let mut anchor_indices = Vec::with_capacity(n_act);
        let mut last_timestamps_ms = Vec::with_capacity(n_act);
        let mut node_memories = Vec::with_capacity(n_act * d_mem);
        let mut external_features = Vec::with_capacity(n_act * d_ext);

        for node in &active_nodes {
            node_ids.push(node.node_id.clone());
            strata.push(node.stratum);
            node_kinds.push(node.kind);
            anchor_indices.push(node.anchor_index);
            last_timestamps_ms.push(node.last_timestamp_ms);
            node_memories.extend_from_slice(&node.memory_vec);
            external_features.extend_from_slice(&node.adapted_features);
        }

        // Collect active induced edges, ranked deterministically if capping at max_ego_edges
        let mut candidate_edges: Vec<(usize, usize, &MultigraphEdge)> = Vec::new();
        for edge in self.edges.values() {
            if let (Some(&u), Some(&v)) = (
                active_index.get(edge.src_id.as_str()),
                active_index.get(edge.dst_id.as_str()),
            ) {
                candidate_edges.push((u, v, edge));
            }
        }
        if candidate_edges.len() > self.config.max_ego_edges {
            candidate_edges.sort_by(|a, b| {
                (
                    Reverse(a.2.sealed),
                    Reverse(a.2.timestamp_ms),
                    &a.2.src_id,
                    &a.2.dst_id,
                    &a.2.raw_relation,
                )
                    .cmp(&(
                        Reverse(b.2.sealed),
                        Reverse(b.2.timestamp_ms),
                        &b.2.src_id,
                        &b.2.dst_id,
                        &b.2.raw_relation,
                    ))
            });
            candidate_edges.truncate(self.config.max_ego_edges);
        }

        let n_edges = candidate_edges.len();
        let mut edge_src = Vec::with_capacity(n_edges);
        let mut edge_dst = Vec::with_capacity(n_edges);
        let mut edge_kinds = Vec::with_capacity(n_edges);
        let mut edge_weights = Vec::with_capacity(n_edges);
        let mut edge_dt_ms = Vec::with_capacity(n_edges);

        for (u, v, edge) in candidate_edges {
            edge_src.push(u);
            edge_dst.push(v);
            edge_kinds.push(edge.kind);
            edge_weights.push(edge.weight);
            let src_ts = last_timestamps_ms[u].max(edge.timestamp_ms);
            let dt = effective_now.saturating_sub(src_ts) as f32;
            edge_dt_ms.push(dt);
        }

        let topo_bias = self.compute_topological_bias(&active_index, n_act);

        EgoSubgraph {
            now_ms: effective_now,
            n_anchors: self.anchor_ids.len(),
            memory_dim: d_mem,
            external_feature_dim: d_ext,
            node_ids,
            strata,
            node_kinds,
            anchor_indices,
            last_timestamps_ms,
            node_memories,
            external_features,
            edge_src,
            edge_dst,
            edge_kinds,
            edge_weights,
            edge_dt_ms,
            topo_bias,
        }
    }

    fn compute_topological_bias(
        &self,
        active_index: &BTreeMap<&str, usize>,
        n_act: usize,
    ) -> Vec<f32> {
        let n_anchors = self.anchor_ids.len();
        let mut bias = vec![-self.config.topo_far_penalty; n_anchors * n_act];
        if n_act == 0 || n_anchors == 0 {
            return bias;
        }

        let max_hops = self.config.ego_hops;
        for (anchor_i, anchor_id) in self.anchor_ids.iter().enumerate() {
            if !self.nodes.contains_key(anchor_id) {
                continue;
            }
            let mut visited: BTreeMap<&str, usize> = BTreeMap::new();
            let mut q: VecDeque<(&str, usize)> = VecDeque::new();
            visited.insert(anchor_id.as_str(), 0);
            q.push_back((anchor_id.as_str(), 0));

            while let Some((curr, d)) = q.pop_front() {
                if let Some(&col) = active_index.get(curr) {
                    bias[anchor_i * n_act + col] = if d == 0 {
                        0.0
                    } else {
                        -self.config.topo_hop_penalty * (d as f32)
                    };
                }
                if d >= max_hops {
                    continue;
                }
                for nb in self.undirected_neighbors(curr) {
                    if !visited.contains_key(nb) {
                        visited.insert(nb, d + 1);
                        q.push_back((nb, d + 1));
                    }
                }
            }
        }
        bias
    }

    fn undirected_neighbors<'a>(&'a self, node_id: &str) -> Vec<&'a str> {
        let mut set = BTreeSet::new();
        if let Some(out) = self.outgoing.get(node_id) {
            for (dst, _) in out {
                set.insert(dst.as_str());
            }
        }
        if let Some(inc) = self.incoming.get(node_id) {
            for (src, _) in inc {
                set.insert(src.as_str());
            }
        }
        set.into_iter().collect()
    }

    fn upsert_node_internal(&mut self, nd: &NodeDeltaSpec) {
        let parsed_kind = NodeKind::from_wire_str(&nd.node_kind);
        let adapted = adapt_feature_slice(&nd.feature_vec, self.config.external_feature_dim);
        let folded_mem = fold_feature_to_memory(&nd.feature_vec, self.config.memory_dim, &nd.node_id);

        if let Some(existing) = self.nodes.get_mut(&nd.node_id) {
            if nd.timestamp_ms >= existing.last_timestamp_ms {
                let dt_sec =
                    (nd.timestamp_ms.saturating_sub(existing.last_timestamp_ms)) as f32 / 1000.0;
                let tau = self.config.memory_decay_tau_sec.max(1e-3);
                let decay = (-dt_sec / tau).exp();
                if !nd.feature_vec.is_empty() {
                    for (m_slot, &u_val) in existing.memory_vec.iter_mut().zip(folded_mem.iter()) {
                        *m_slot = decay * (*m_slot) + (1.0 - decay) * u_val;
                    }
                    existing.adapted_features = adapted;
                }
                existing.last_timestamp_ms = nd.timestamp_ms;
                if existing.anchor_index.is_none() {
                    existing.stratum = nd.stratum;
                    existing.kind = parsed_kind;
                    existing.raw_kind = nd.node_kind.clone();
                    existing.pinned = parsed_kind.is_pinned_by_policy(nd.stratum);
                }
                for (k, v) in &nd.attrs {
                    existing.attrs.insert(k.clone(), v.clone());
                }
            }
            return;
        }

        let pinned = parsed_kind.is_pinned_by_policy(nd.stratum);
        self.nodes.insert(
            nd.node_id.clone(),
            MultigraphNode {
                node_id: nd.node_id.clone(),
                stratum: nd.stratum,
                kind: parsed_kind,
                raw_kind: nd.node_kind.clone(),
                anchor_index: None,
                pinned,
                last_timestamp_ms: nd.timestamp_ms,
                memory_vec: folded_mem,
                adapted_features: adapted,
                attrs: nd.attrs.clone(),
            },
        );
    }

    fn ensure_implicit_endpoint(&mut self, node_id: &str, timestamp_ms: u64) {
        if self.nodes.contains_key(node_id) {
            return;
        }
        let (stratum, kind, raw_kind) = infer_implicit_endpoint_kind(node_id);
        let pinned = kind.is_pinned_by_policy(stratum);
        let folded_mem = fold_feature_to_memory(&[], self.config.memory_dim, node_id);
        let adapted = vec![0.0_f32; self.config.external_feature_dim];
        self.nodes.insert(
            node_id.to_string(),
            MultigraphNode {
                node_id: node_id.to_string(),
                stratum,
                kind,
                raw_kind: raw_kind.to_string(),
                anchor_index: None,
                pinned,
                last_timestamp_ms: timestamp_ms,
                memory_vec: folded_mem,
                adapted_features: adapted,
                attrs: BTreeMap::new(),
            },
        );
    }

    fn remove_node_internal(&mut self, node_id: &str) -> bool {
        let Some(existing) = self.nodes.get(node_id) else {
            return false;
        };
        if existing.anchor_index.is_some() {
            return false;
        }
        self.nodes.remove(node_id);

        if let Some(out_targets) = self.outgoing.remove(node_id) {
            for (dst, rel) in out_targets {
                self.edges
                    .remove(&(node_id.to_string(), dst.clone(), rel.clone()));
                if let Some(inc) = self.incoming.get_mut(&dst) {
                    inc.remove(&(node_id.to_string(), rel));
                }
            }
        }
        if let Some(in_sources) = self.incoming.remove(node_id) {
            for (src, rel) in in_sources {
                self.edges
                    .remove(&(src.clone(), node_id.to_string(), rel.clone()));
                if let Some(out) = self.outgoing.get_mut(&src) {
                    out.remove(&(node_id.to_string(), rel));
                }
            }
        }
        true
    }

    fn enforce_eviction_budgets(&mut self) -> (usize, usize) {
        // 1. Collective SwarmFrame trailing window eviction
        let mut frame_candidates: Vec<(u64, String)> = self
            .nodes
            .values()
            .filter(|n| n.stratum == Stratum::Collective && n.kind == NodeKind::SwarmFrame && !n.pinned)
            .map(|n| (n.last_timestamp_ms, n.node_id.clone()))
            .collect();
        let mut frames_evicted = 0usize;
        if frame_candidates.len() > self.config.max_swarm_frames {
            frame_candidates.sort();
            let excess = frame_candidates.len() - self.config.max_swarm_frames;
            for (_, id) in frame_candidates.into_iter().take(excess) {
                if self.remove_node_internal(&id) {
                    frames_evicted += 1;
                }
            }
        }

        // 2. Cognitive unpinned LRU eviction
        let mut cog_candidates: Vec<(u8, u64, String)> = self
            .nodes
            .values()
            .filter(|n| n.stratum == Stratum::Cognitive && !n.pinned && n.anchor_index.is_none())
            .map(|n| {
                (
                    n.kind.cognitive_eviction_tier(),
                    n.last_timestamp_ms,
                    n.node_id.clone(),
                )
            })
            .collect();
        let mut cog_evicted = 0usize;
        if cog_candidates.len() > self.config.max_unpinned_cognitive_nodes {
            cog_candidates.sort();
            let excess = cog_candidates.len() - self.config.max_unpinned_cognitive_nodes;
            for (_, _, id) in cog_candidates.into_iter().take(excess) {
                if self.remove_node_internal(&id) {
                    cog_evicted += 1;
                }
            }
        }

        (cog_evicted, frames_evicted)
    }
}

/// Adapts an arbitrary-length external `feature_vec` into a fixed `target_dim` vector via
/// zero-padding (if shorter) or strided sum-folding (if longer), stripping any non-finite values.
pub fn adapt_feature_slice(raw: &[f32], target_dim: usize) -> Vec<f32> {
    let mut out = vec![0.0_f32; target_dim];
    if target_dim == 0 || raw.is_empty() {
        return out;
    }
    for (i, &val) in raw.iter().enumerate() {
        if val.is_finite() {
            out[i % target_dim] += val;
        }
    }
    if raw.len() > target_dim {
        let folds = (raw.len().div_ceil(target_dim)) as f32;
        for slot in &mut out {
            *slot /= folds;
        }
    }
    out
}

/// Infers `(Stratum, NodeKind, canonical_kind_name)` for an implicit edge endpoint created before
/// (or without) an explicit `NodeDelta`, preventing non-KG IDs like `turn:*` or `tool:*` from
/// polluting `QueryCognitiveFrame` foresight as phantom `KgEntry` vertices.
fn infer_implicit_endpoint_kind(node_id: &str) -> (Stratum, NodeKind, &'static str) {
    if node_id.starts_with("memory.semantic:") {
        (Stratum::Cognitive, NodeKind::KgSemantic, "KgSemantic")
    } else if node_id.starts_with("memory.procedural:") {
        (Stratum::Cognitive, NodeKind::KgProcedural, "KgProcedural")
    } else if node_id.starts_with("memory.entries:") {
        (Stratum::Cognitive, NodeKind::KgEntry, "KgEntry")
    } else if node_id.starts_with("turn:") {
        (Stratum::Cognitive, NodeKind::SessionTurn, "SessionTurn")
    } else if node_id.starts_with("tool:") {
        (Stratum::Cognitive, NodeKind::ToolCall, "ToolCall")
    } else if node_id.starts_with("cap:") {
        (Stratum::Cognitive, NodeKind::GuardianCap, "GuardianCap")
    } else if node_id.starts_with("swarm:charter:") {
        (Stratum::Collective, NodeKind::SwarmCharter, "SwarmCharter")
    } else if node_id.starts_with("swarm:peer:") || node_id.starts_with("col:peer:") {
        (Stratum::Collective, NodeKind::SwarmPeer, "SwarmPeer")
    } else if node_id.starts_with("swarm:frame:") || node_id.starts_with("col:frame:") {
        (Stratum::Collective, NodeKind::SwarmFrame, "SwarmFrame")
    } else if node_id.starts_with("swarm:clearance:") {
        (
            Stratum::Collective,
            NodeKind::ClearanceGrant,
            "ClearanceGrant",
        )
    } else if node_id.starts_with("swarm:budget:") {
        (Stratum::Collective, NodeKind::SwarmBudget, "SwarmBudget")
    } else if node_id.starts_with("swarm:ledger:") {
        (Stratum::Collective, NodeKind::LedgerHead, "LedgerHead")
    } else {
        (Stratum::Cognitive, NodeKind::Other, "Other")
    }
}

/// Deterministically folds an incoming `feature_vec` (or deterministic FNV-1a structural hash of
/// `node_id` when no embedding is supplied) into initial temporal memory $s_v(t_0) \in \mathbb{R}^d$.
fn fold_feature_to_memory(raw: &[f32], memory_dim: usize, node_id: &str) -> Vec<f32> {
    if memory_dim == 0 {
        return Vec::new();
    }
    if !raw.is_empty() {
        return adapt_feature_slice(raw, memory_dim);
    }
    // Deterministic platform-independent FNV-1a 64-bit hash seed when feature_vec is absent
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in node_id.as_bytes() {
        state ^= u64::from(b);
        state = state.wrapping_mul(0x0100_0000_01b3);
    }
    let mut out = Vec::with_capacity(memory_dim);
    for _ in 0..memory_dim {
        // SplitMix64 step -> [-0.1, 0.1]
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let unit = ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        out.push(((unit * 2.0 - 1.0) * 0.1) as f32);
    }
    out
}
