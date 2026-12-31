//! Lie–Poisson coalgebras, Dani–Mainkar sealed identity-graph construction,
//! SVD Casimir nullspace bases, and path-holonomy memory functionals.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nalgebra::{DMatrix, DVector};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{QnmError, SVD_RANK_EPS_MULT};

/// Expected schema identifier for authored weight tables (`*_WEIGHTS.table.json`).
pub const WEIGHTS_SCHEMA_V1: &str = "embraos.weights/1";

/// Canonical `graph.v1` format marker used inside `soul.invariant`.
pub const FORMAT_GRAPH_V1: &str = "graph.v1";

/// A single vertex entry parsed from either a raw `.graph.json` import file or a
/// canonical `graph.v1` sealed soul document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawGraphNode {
    pub id: String,
    pub node_type: String,
    pub text: String,
}

/// A directed relation triple parsed from an identity graph (`weight` defaults to `1.0`
/// for unweighted `.graph.json` and `graph.v1` documents).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawGraphEdge {
    pub src: String,
    pub dst: String,
    pub relation: String,
    pub weight: f64,
}

/// Parsed identity graph structure prior to lexicographic orientation and charge sealing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawIdentityGraph {
    pub name: Option<String>,
    pub format: Option<String>,
    pub nodes: Vec<RawGraphNode>,
    pub edges: Vec<RawGraphEdge>,
}

impl RawIdentityGraph {
    /// Parse an identity graph from JSON text (supports both `.graph.json` with
    /// `{"_comment": ...}` divider objects and sealed `graph.v1` documents).
    pub fn from_json_str(raw: &str) -> Result<Self, QnmError> {
        let value: Value =
            serde_json::from_str(raw).map_err(|e| QnmError::JsonParse(e.to_string()))?;
        Self::from_json_value(&value)
    }

    /// Parse an identity graph from a `serde_json::Value`.
    /// If `value` is a `WardSONDB` envelope or `soul.invariant` wrapper containing an inner
    /// `"soul"` object, callers may pass either `&doc["soul"]` or the graph object directly.
    pub fn from_json_value(value: &Value) -> Result<Self, QnmError> {
        let graph_obj = match value.get("soul").filter(|s| s.is_object()) {
            Some(inner) if value.get("nodes").is_none() => inner,
            _ => value,
        };

        let name = match graph_obj.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(QnmError::InvalidGraph(
                    "top-level 'name' must be a string".to_string(),
                ));
            }
        };

        let format = match graph_obj.get("format") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(QnmError::InvalidGraph(
                    "top-level 'format' must be a string".to_string(),
                ));
            }
        };

        let nodes_arr = graph_obj
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| QnmError::InvalidGraph("missing 'nodes' array".to_string()))?;

        let mut nodes = Vec::with_capacity(nodes_arr.len());
        let mut seen_ids = BTreeSet::new();
        for (idx, item) in nodes_arr.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                QnmError::InvalidGraph(format!("nodes[{idx}] must be a JSON object"))
            })?;
            // Skip pure `_comment` divider / marker objects lacking `"id"`.
            if !obj.contains_key("id") {
                continue;
            }
            let id = obj.get("id").and_then(Value::as_str).ok_or_else(|| {
                QnmError::InvalidGraph(format!("nodes[{idx}].id must be a string"))
            })?;
            if id.is_empty() {
                return Err(QnmError::InvalidGraph(format!(
                    "nodes[{idx}].id must not be empty"
                )));
            }
            let node_type = obj.get("type").and_then(Value::as_str).ok_or_else(|| {
                QnmError::InvalidGraph(format!("nodes[{idx}].type must be a string"))
            })?;
            if node_type.is_empty() {
                return Err(QnmError::InvalidGraph(format!(
                    "nodes[{idx}].type must not be empty"
                )));
            }
            let text = match obj.get("text") {
                None => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => {
                    return Err(QnmError::InvalidGraph(format!(
                        "nodes[{idx}].text must be a string"
                    )));
                }
            };
            if !seen_ids.insert(id.to_string()) {
                return Err(QnmError::InvalidGraph(format!(
                    "duplicate node id '{id}'"
                )));
            }
            nodes.push(RawGraphNode {
                id: id.to_string(),
                node_type: node_type.to_string(),
                text,
            });
        }

        if nodes.is_empty() {
            return Err(QnmError::InvalidGraph(
                "identity graph must contain at least one node".to_string(),
            ));
        }

        let edges_arr = graph_obj
            .get("edges")
            .and_then(Value::as_array)
            .ok_or_else(|| QnmError::InvalidGraph("missing 'edges' array".to_string()))?;

        let mut edges = Vec::with_capacity(edges_arr.len());
        for (idx, item) in edges_arr.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                QnmError::InvalidGraph(format!("edges[{idx}] must be a JSON object"))
            })?;
            // Skip `_comment` divider objects lacking `"src"`.
            if !obj.contains_key("src") {
                continue;
            }
            let src = obj.get("src").and_then(Value::as_str).ok_or_else(|| {
                QnmError::InvalidGraph(format!("edges[{idx}].src must be a string"))
            })?;
            let dst = obj.get("dst").and_then(Value::as_str).ok_or_else(|| {
                QnmError::InvalidGraph(format!("edges[{idx}].dst must be a string"))
            })?;
            if !seen_ids.contains(src) {
                return Err(QnmError::InvalidGraph(format!(
                    "edges[{idx}] src '{src}' references an unknown node"
                )));
            }
            if !seen_ids.contains(dst) {
                return Err(QnmError::InvalidGraph(format!(
                    "edges[{idx}] dst '{dst}' references an unknown node"
                )));
            }
            if src == dst {
                return Err(QnmError::InvalidGraph(format!(
                    "edges[{idx}] self-loop on '{src}' is not permitted in g(G)"
                )));
            }
            let relation = match obj.get("relation") {
                Some(Value::String(r)) if !r.trim().is_empty() => r.clone(),
                None if obj.contains_key("weight") => "weighted".to_string(),
                _ => {
                    return Err(QnmError::InvalidGraph(format!(
                        "edges[{idx}].relation must be a non-empty string"
                    )));
                }
            };
            let weight = match obj.get("weight") {
                None => 1.0,
                Some(v) => v.as_f64().filter(|w| w.is_finite()).ok_or_else(|| {
                    QnmError::InvalidGraph(format!(
                        "edges[{idx}].weight must be a finite number"
                    ))
                })?,
            };
            edges.push(RawGraphEdge {
                src: src.to_string(),
                dst: dst.to_string(),
                relation,
                weight,
            });
        }

        Ok(Self {
            name,
            format,
            nodes,
            edges,
        })
    }
}

/// Authored weight & inertia table (`embraos.weights/1`, `*_WEIGHTS.table.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeightTable {
    pub schema: String,
    pub aggregation: String,
    pub relation_weights: BTreeMap<String, f64>,
    pub node_inertias: BTreeMap<String, f64>,
}

impl WeightTable {
    pub fn from_json_str(raw: &str) -> Result<Self, QnmError> {
        let value: Value =
            serde_json::from_str(raw).map_err(|e| QnmError::JsonParse(e.to_string()))?;
        Self::from_json_value(&value)
    }

    pub fn from_json_value(value: &Value) -> Result<Self, QnmError> {
        let obj = value.as_object().ok_or_else(|| {
            QnmError::InvalidWeightTable("weight table root must be a JSON object".to_string())
        })?;

        if let Some(schema_val) = obj.get("schema") {
            let s = schema_val.as_str().ok_or_else(|| {
                QnmError::InvalidWeightTable("'schema' must be a string".to_string())
            })?;
            if s != WEIGHTS_SCHEMA_V1 {
                return Err(QnmError::InvalidWeightTable(format!(
                    "unsupported weight table schema '{s}', expected '{WEIGHTS_SCHEMA_V1}'"
                )));
            }
        }

        let aggregation = obj
            .get("aggregation")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                QnmError::InvalidWeightTable("aggregation must be 'sum'".to_string())
            })?;
        if aggregation != "sum" {
            return Err(QnmError::InvalidWeightTable(format!(
                "aggregation must be 'sum' (got '{aggregation}')"
            )));
        }

        let rw_obj = obj
            .get("relation_weights")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                QnmError::InvalidWeightTable("missing 'relation_weights' object".to_string())
            })?;
        let mut relation_weights = BTreeMap::new();
        for (k, v) in rw_obj {
            if v.is_null() {
                return Err(QnmError::InvalidWeightTable(format!(
                    "table is unfilled (null entry for relation '{k}')"
                )));
            }
            let w = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                QnmError::InvalidWeightTable(format!(
                    "relation weight for '{k}' must be a finite number"
                ))
            })?;
            relation_weights.insert(k.clone(), w);
        }

        let ni_obj = obj
            .get("node_inertias")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                QnmError::InvalidWeightTable("missing 'node_inertias' object".to_string())
            })?;
        let mut node_inertias = BTreeMap::new();
        for (k, v) in ni_obj {
            if v.is_null() {
                return Err(QnmError::InvalidWeightTable(format!(
                    "table is unfilled (null entry for node type '{k}')"
                )));
            }
            let inertia = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                QnmError::InvalidWeightTable(format!(
                    "node inertia for '{k}' must be a finite number"
                ))
            })?;
            if inertia <= 0.0 {
                return Err(QnmError::InvalidWeightTable(format!(
                    "node inertias must be > 0 (coercivity); got {inertia} for '{k}'"
                )));
            }
            node_inertias.insert(k.clone(), inertia);
        }

        Ok(Self {
            schema: WEIGHTS_SCHEMA_V1.to_string(),
            aggregation: aggregation.to_string(),
            relation_weights,
            node_inertias,
        })
    }
}

/// Graded identity distance between two Dani–Mainkar graph coalgebras embedded in
/// ambient sorted-index pair space (`CORE-SPEC.md` §9.18).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdentityDistance {
    pub distance: f64,
    pub overlap: usize,
    pub support_union: usize,
    pub norm_a: f64,
    pub norm_b: f64,
}

/// General interface for a finite-dimensional Lie–Poisson manifold with Poisson tensor
/// $J(x)$ and smooth scalar Casimir invariant $\psi(x)$ satisfying $J(x)\nabla \psi(x) = 0$.
pub trait LiePoissonManifold: Send + Sync {
    /// Dimension of the active dynamical state vector $x$.
    fn dim(&self) -> usize;

    /// Computes $J(x) \cdot v$ without materializing $J(x)$ when a constant or sparse form exists.
    fn poisson_apply(&self, x: &DVector<f64>, v: &DVector<f64>) -> DVector<f64>;

    /// Materializes the skew-symmetric $d \times d$ Poisson matrix $J(x)$.
    fn poisson_matrix(&self, x: &DVector<f64>) -> DMatrix<f64>;

    /// Evaluates the primary scalar Casimir invariant $\psi(x)$.
    fn casimir(&self, x: &DVector<f64>) -> f64;

    /// Evaluates $\nabla_x \psi(x)$ normal to the symplectic leaf at $x$.
    fn casimir_grad(&self, x: &DVector<f64>) -> DVector<f64>;
}

/// Sealed Dani–Mainkar 2-step nilpotent graph coalgebra $\mathfrak{g}(G_{\text{core}})^* \cong \mathbb{R}^n_p \oplus \mathbb{R}^m_w$.
///
/// Coordinates split mechanically into:
/// - $p \in \mathbb{R}^n$: vertex momenta ("the arena"), evolving under $\dot{p} = J(w_{\text{seal}}) \nabla_p H(p)$.
/// - $w_{\text{seal}} \in \mathbb{R}^m$: immutable central edge charges ("the sealed soul", $\dot{w} = 0$ identically).
///
/// For general graphs where $\text{rank } J(w_{\text{seal}}) < n$, the SVD-derived orthonormal matrix
/// `vertex_casimir_basis` ($N_{\ker} \in \mathbb{R}^{n \times r_{\ker}}$) spans $\ker J(w_{\text{seal}})$, so the full
/// leaf-normal Casimir bundle of $\mathfrak{g}(G_{\text{core}})^*$ is $\ker J(w_{\text{seal}}) \oplus \mathbb{R}^m_w$.
#[derive(Debug, Clone)]
pub struct GraphPoissonAlgebra {
    ids: Vec<String>,
    node_types: Vec<String>,
    edges: Vec<[usize; 2]>,
    w_seal: Arc<[f64]>,
    inertia: DVector<f64>,
    has_authored_inertia: bool,
    m_seal_diag: DVector<f64>,
    j_seal: DMatrix<f64>,
    rank_j0: usize,
    index: usize,
    perfect_matching: bool,
    vertex_casimir_basis: DMatrix<f64>,
    node_lookup: BTreeMap<String, usize>,
    edge_lookup: BTreeMap<(usize, usize), usize>,
}

impl GraphPoissonAlgebra {
    /// Seal a Dani–Mainkar graph coalgebra from a graph and an authored `embraos.weights/1` table.
    pub fn from_sealed_soul(
        graph: &RawIdentityGraph,
        table: &WeightTable,
    ) -> Result<Self, QnmError> {
        let graph_rels: BTreeSet<&str> = graph.edges.iter().map(|e| e.relation.as_str()).collect();
        let table_rels: BTreeSet<&str> =
            table.relation_weights.keys().map(String::as_str).collect();
        if graph_rels != table_rels {
            let diff: Vec<&str> = graph_rels.symmetric_difference(&table_rels).copied().collect();
            return Err(QnmError::InvalidWeightTable(format!(
                "relation keys don't match the graph: {diff:?}"
            )));
        }

        let graph_types: BTreeSet<&str> =
            graph.nodes.iter().map(|n| n.node_type.as_str()).collect();
        let table_types: BTreeSet<&str> = table.node_inertias.keys().map(String::as_str).collect();
        if graph_types != table_types {
            let diff: Vec<&str> = graph_types
                .symmetric_difference(&table_types)
                .copied()
                .collect();
            return Err(QnmError::InvalidWeightTable(format!(
                "node-type keys don't match the graph: {diff:?}"
            )));
        }

        Self::build_internal(graph, Some(table))
    }

    /// Deterministic unweighted / triple-count fallback (`CORE-SPEC.md` §9.17, `QNM-BRIDGE-SPEC.md` §3.1):
    /// aggregates parallel relation triples by sum of `edge.weight` (default `1.0`) and assigns unit
    /// node inertias ($I_v \equiv 1.0 \implies M_{\text{seal}} = I_n$).
    pub fn from_graph_unweighted(graph: &RawIdentityGraph) -> Result<Self, QnmError> {
        Self::build_internal(graph, None)
    }

    /// Parse and seal directly from JSON strings (`table_json` optional for unweighted fallback).
    pub fn from_json_strs(
        graph_json: &str,
        table_json: Option<&str>,
    ) -> Result<Self, QnmError> {
        let graph = RawIdentityGraph::from_json_str(graph_json)?;
        match table_json {
            Some(raw_table) => {
                let table = WeightTable::from_json_str(raw_table)?;
                Self::from_sealed_soul(&graph, &table)
            }
            None => Self::from_graph_unweighted(&graph),
        }
    }

    fn build_internal(
        graph: &RawIdentityGraph,
        table: Option<&WeightTable>,
    ) -> Result<Self, QnmError> {
        let mut sorted_nodes: Vec<&RawGraphNode> = graph.nodes.iter().collect();
        sorted_nodes.sort_by(|a, b| a.id.cmp(&b.id));

        let n = sorted_nodes.len();
        let mut ids = Vec::with_capacity(n);
        let mut node_types = Vec::with_capacity(n);
        let mut node_lookup = BTreeMap::new();
        for (idx, node) in sorted_nodes.iter().enumerate() {
            ids.push(node.id.clone());
            node_types.push(node.node_type.clone());
            node_lookup.insert(node.id.clone(), idx);
        }

        let mut pair_weights: BTreeMap<(usize, usize), f64> = BTreeMap::new();
        let mut touched_vertices = vec![false; n];
        for edge in &graph.edges {
            let i = node_lookup[&edge.src];
            let j = node_lookup[&edge.dst];
            touched_vertices[i] = true;
            touched_vertices[j] = true;
            let pair = (i.min(j), i.max(j));
            let delta = match table {
                Some(t) => t.relation_weights[&edge.relation],
                None => edge.weight,
            };
            *pair_weights.entry(pair).or_insert(0.0) += delta;
        }

        if touched_vertices.iter().any(|&seen| !seen) {
            return Err(QnmError::InvalidGraph(
                "isolated vertices — the center of g(G) would exceed the edge span".to_string(),
            ));
        }

        let m = pair_weights.len();
        let mut edges = Vec::with_capacity(m);
        let mut w_vec = Vec::with_capacity(m);
        let mut edge_lookup = BTreeMap::new();

        for (k, ((u, v), w)) in pair_weights.into_iter().enumerate() {
            if w == 0.0 || !w.is_finite() {
                return Err(QnmError::SilentChargeCoordinate(format!(
                    "{}—{}",
                    ids[u], ids[v]
                )));
            }
            edges.push([u, v]);
            w_vec.push(w);
            edge_lookup.insert((u, v), k);
        }

        let (inertia_vec, has_authored_inertia) = match table {
            Some(t) => (
                node_types
                    .iter()
                    .map(|nt| t.node_inertias[nt])
                    .collect::<Vec<f64>>(),
                true,
            ),
            None => (vec![1.0; n], false),
        };
        let inertia = DVector::from_vec(inertia_vec);
        let m_seal_diag = DVector::from_iterator(n, inertia.iter().map(|&inv| 1.0 / inv));

        let mut j_seal = DMatrix::zeros(n, n);
        for (k, &[u, v]) in edges.iter().enumerate() {
            let wk = w_vec[k];
            j_seal[(u, v)] = wk;
            j_seal[(v, u)] = -wk;
        }

        let (rank_j0, vertex_casimir_basis) = compute_rank_and_nullspace(&j_seal);
        let index = n + m - rank_j0;
        let perfect_matching = rank_j0 == n;

        Ok(Self {
            ids,
            node_types,
            edges,
            w_seal: Arc::from(w_vec.into_boxed_slice()),
            inertia,
            has_authored_inertia,
            m_seal_diag,
            j_seal,
            rank_j0,
            index,
            perfect_matching,
            vertex_casimir_basis,
            node_lookup,
            edge_lookup,
        })
    }

    /// Number of vertex generators $n = |V|$ (dimension of the dynamical arena $p \in \mathbb{R}^n$).
    pub fn vertex_dim(&self) -> usize {
        self.ids.len()
    }

    /// Number of central edge-charge generators $m = |E|$ (dimension of sealed soul $w \in \mathbb{R}^m$).
    pub fn edge_dim(&self) -> usize {
        self.edges.len()
    }

    /// Total dimension $n + m$ of the Dani–Mainkar dual Lie algebra $\mathfrak{g}(G_{\text{core}})^*$.
    pub fn coalgebra_dim(&self) -> usize {
        self.ids.len() + self.edges.len()
    }

    /// Sorted vertex identifiers ($u < v$ defines the pinned lexicographic orientation).
    pub fn ids(&self) -> &[String] {
        &self.ids
    }

    /// Sorted vertex types aligned with [`Self::ids`].
    pub fn node_types(&self) -> &[String] {
        &self.node_types
    }

    /// Oriented undirected edge index pairs `[u, v]` ($u < v$), encoding nonzero structure
    /// constants $[X_u, X_v] = Z_{uv}$ ($c_{uv}^{n+e} = +1, c_{vu}^{n+e} = -1$).
    pub fn edges(&self) -> &[[usize; 2]] {
        &self.edges
    }

    /// Immutable sealed genesis charge $w_{\text{seal}} \in \mathbb{R}^m$.
    pub fn w_seal(&self) -> &[f64] {
        &self.w_seal
    }

    /// Per-vertex inertia vector $I \in \mathbb{R}^n$ ($I_v > 0$).
    pub fn inertia(&self) -> &DVector<f64> {
        &self.inertia
    }

    /// Whether typed node inertias were loaded from an authored `embraos.weights/1` table.
    pub fn has_authored_inertia(&self) -> bool {
        self.has_authored_inertia
    }

    /// Diagonal entries $1 / I_v$ of the symmetric positive-definite baseline metric $M_{\text{seal}}$.
    pub fn m_seal_diag(&self) -> &DVector<f64> {
        &self.m_seal_diag
    }

    /// Dense $n \times n$ skew-symmetric Poisson tensor $J(w_{\text{seal}})$.
    pub fn j_seal(&self) -> &DMatrix<f64> {
        &self.j_seal
    }

    /// Rank of $J(w_{\text{seal}})$ (always even; equals $n$ iff a perfect matching is active).
    pub fn rank_j0(&self) -> usize {
        self.rank_j0
    }

    /// Lie algebra index $n + m - \text{rank } J(w_{\text{seal}})$ (total independent Casimirs).
    pub fn index(&self) -> usize {
        self.index
    }

    /// True iff $\text{rank } J(w_{\text{seal}}) == n$ (generic symplectic leaf spans the entire vertex arena).
    pub fn perfect_matching(&self) -> bool {
        self.perfect_matching
    }

    /// Dimension $r_{\ker} = n - \text{rank } J(w_{\text{seal}})$ of the vertex-arena Casimir nullspace.
    pub fn vertex_casimir_dim(&self) -> usize {
        self.vertex_casimir_basis.ncols()
    }

    /// Orthonormal $n \times r_{\ker}$ basis $N_{\ker}$ satisfying $J(w_{\text{seal}}) N_{\ker} = 0$.
    pub fn vertex_casimir_basis(&self) -> &DMatrix<f64> {
        &self.vertex_casimir_basis
    }

    /// Look up sorted vertex index by node ID.
    pub fn node_index(&self, node_id: &str) -> Option<usize> {
        self.node_lookup.get(node_id).copied()
    }

    /// Look up edge index $k \in 0..m$ for unordered endpoint node IDs `(u_id, v_id)`.
    pub fn edge_of(&self, u_id: &str, v_id: &str) -> Option<usize> {
        let i = self.node_index(u_id)?;
        let j = self.node_index(v_id)?;
        self.edge_lookup.get(&(i.min(j), i.max(j))).copied()
    }

    /// Human-readable oriented edge label `"{u_id}—{v_id}"` matching `graph_poisson.py`.
    pub fn edge_label(&self, edge_k: usize) -> Option<String> {
        let &[u, v] = self.edges.get(edge_k)?;
        Some(format!("{}—{}", self.ids[u], self.ids[v]))
    }

    /// Build a fresh $n \times n$ skew-symmetric Poisson matrix $J(w)$ for an arbitrary
    /// candidate/impostor charge slice $w \in \mathbb{R}^m$.
    pub fn build_j_for_charge(&self, w: &[f64]) -> Result<DMatrix<f64>, QnmError> {
        if w.len() != self.edges.len() {
            return Err(QnmError::DimensionMismatch {
                expected: self.edges.len(),
                actual: w.len(),
                context: "edge charge vector w",
            });
        }
        let n = self.vertex_dim();
        let mut j = DMatrix::zeros(n, n);
        for (k, &[u, v]) in self.edges.iter().enumerate() {
            j[(u, v)] = w[k];
            j[(v, u)] = -w[k];
        }
        Ok(j)
    }

    /// Evaluates $J(w_{\text{seal}}) \cdot \nabla_p H$ in $O(n^2)$ dense form (matching NumPy BLAS gemv).
    pub fn apply_j_seal(&self, grad_h: &DVector<f64>) -> DVector<f64> {
        &self.j_seal * grad_h
    }

    /// Evaluates $J(w_{\text{seal}}) \cdot \nabla_p H$ directly over the $m$ sparse oriented edges.
    pub fn apply_j_seal_sparse(&self, grad_h: &DVector<f64>) -> DVector<f64> {
        let mut out = DVector::zeros(self.vertex_dim());
        for (k, &[u, v]) in self.edges.iter().enumerate() {
            let wk = self.w_seal[k];
            out[u] += wk * grad_h[v];
            out[v] -= wk * grad_h[u];
        }
        out
    }

    /// Evaluates the baseline kinetic energy $H_0(p) = \frac{1}{2} \sum_v p_v^2 / I_v$.
    pub fn baseline_h0(&self, p: &DVector<f64>) -> f64 {
        0.5 * p
            .iter()
            .zip(self.m_seal_diag.iter())
            .map(|(&pv, &mv)| pv * pv * mv)
            .sum::<f64>()
    }

    /// Evaluates linear vertex-nullspace Casimir coordinates $\psi_{\ker}(p) = N_{\ker}^\top p \in \mathbb{R}^{r_{\ker}}$.
    pub fn vertex_casimir_coords(&self, p: &DVector<f64>) -> DVector<f64> {
        if self.vertex_casimir_basis.ncols() == 0 {
            DVector::zeros(0)
        } else {
            self.vertex_casimir_basis.transpose() * p
        }
    }

    /// Projects a vertex vector $v \in \mathbb{R}^n$ orthogonally onto $\ker J(w_{\text{seal}})$:
    /// $P_{\ker} v = N_{\ker} (N_{\ker}^\top v)$ (basis-choice invariant under $O(r_{\ker})$).
    pub fn project_onto_vertex_nullspace(&self, v: &DVector<f64>) -> DVector<f64> {
        if self.vertex_casimir_basis.ncols() == 0 {
            DVector::zeros(self.vertex_dim())
        } else {
            &self.vertex_casimir_basis * (self.vertex_casimir_basis.transpose() * v)
        }
    }

    /// Evaluates the $\ell_\infty$ charge deviation $\max_e |w_e - w_{\text{seal},e}|$ (`psi_deviation`).
    pub fn charge_deviation(&self, w_candidate: &[f64]) -> Result<f64, QnmError> {
        if w_candidate.len() != self.w_seal.len() {
            return Err(QnmError::DimensionMismatch {
                expected: self.w_seal.len(),
                actual: w_candidate.len(),
                context: "charge_deviation candidate w",
            });
        }
        Ok(self
            .w_seal
            .iter()
            .zip(w_candidate.iter())
            .map(|(&a, &b)| (b - a).abs())
            .fold(0.0_f64, f64::max))
    }

    /// Out-of-alphabet `†`-class graph surgery control (`graph_poisson.py::weaken`):
    /// contracts edge `edge_k` by $(1 - \gamma \Delta t)^{n_{\text{steps}}}$ and returns a new
    /// vector while leaving `self.w_seal` untouched.
    pub fn weaken_charge(
        &self,
        edge_k: usize,
        gamma: f64,
        dt: f64,
        n_steps: u32,
    ) -> Result<Vec<f64>, QnmError> {
        if edge_k >= self.w_seal.len() {
            return Err(QnmError::DimensionMismatch {
                expected: self.w_seal.len(),
                actual: edge_k,
                context: "weaken_charge edge_k out of bounds",
            });
        }
        let mut out = self.w_seal.to_vec();
        out[edge_k] *= (1.0 - gamma * dt).powi(n_steps as i32);
        Ok(out)
    }

    /// Accumulates the per-edge signed shoelace area holonomy $\zeta \in \mathbb{R}^m$
    /// (`graph_poisson.py::zeta_edges`) swept about gauge origin `p0` (defaults to `trajectory[0]`).
    pub fn zeta_edges(
        &self,
        trajectory: &[DVector<f64>],
        p0: Option<&DVector<f64>>,
    ) -> Result<DVector<f64>, QnmError> {
        let m = self.edge_dim();
        if trajectory.len() < 2 {
            return Ok(DVector::zeros(m));
        }
        let n = self.vertex_dim();
        let origin = p0.unwrap_or(&trajectory[0]);
        if origin.len() != n {
            return Err(QnmError::DimensionMismatch {
                expected: n,
                actual: origin.len(),
                context: "zeta_edges gauge origin p0",
            });
        }
        let mut zeta = DVector::zeros(m);
        for window in trajectory.windows(2) {
            let x0 = &window[0] - origin;
            let x1 = &window[1] - origin;
            for (k, &[u, v]) in self.edges.iter().enumerate() {
                zeta[k] += 0.5 * (x0[u] * x1[v] - x0[v] * x1[u]);
            }
        }
        Ok(zeta)
    }

    /// Graded ambient index-pair $L_2$ distance between two souls (`CORE-SPEC.md` §9.18).
    pub fn identity_distance(&self, other: &Self) -> IdentityDistance {
        let mut map_a = BTreeMap::new();
        for (k, &[u, v]) in self.edges.iter().enumerate() {
            map_a.insert((u, v), self.w_seal[k]);
        }
        let mut map_b = BTreeMap::new();
        for (k, &[u, v]) in other.edges.iter().enumerate() {
            map_b.insert((u, v), other.w_seal[k]);
        }

        let mut union_keys = BTreeSet::new();
        let mut overlap = 0usize;
        for &pair in map_a.keys() {
            union_keys.insert(pair);
            if map_b.contains_key(&pair) {
                overlap += 1;
            }
        }
        for &pair in map_b.keys() {
            union_keys.insert(pair);
        }

        let d2: f64 = union_keys
            .iter()
            .map(|pair| {
                let wa = map_a.get(pair).copied().unwrap_or(0.0);
                let wb = map_b.get(pair).copied().unwrap_or(0.0);
                let diff = wa - wb;
                diff * diff
            })
            .sum();

        let norm_a = self.w_seal.iter().map(|w| w * w).sum::<f64>().sqrt();
        let norm_b = other.w_seal.iter().map(|w| w * w).sum::<f64>().sqrt();

        IdentityDistance {
            distance: d2.sqrt(),
            overlap,
            support_union: union_keys.len(),
            norm_a,
            norm_b,
        }
    }
}

impl LiePoissonManifold for GraphPoissonAlgebra {
    fn dim(&self) -> usize {
        self.vertex_dim()
    }

    fn poisson_apply(&self, _x: &DVector<f64>, v: &DVector<f64>) -> DVector<f64> {
        self.apply_j_seal(v)
    }

    fn poisson_matrix(&self, _x: &DVector<f64>) -> DMatrix<f64> {
        self.j_seal.clone()
    }

    fn casimir(&self, x: &DVector<f64>) -> f64 {
        // Basis-invariant quadratic Casimir over the vertex nullspace plus sealed charge norm:
        // 0.5 * ||P_ker * x||_2^2 + 0.5 * ||w_seal||_2^2.
        let p_ker = self.project_onto_vertex_nullspace(x);
        let w_sq: f64 = self.w_seal.iter().map(|w| w * w).sum();
        0.5 * p_ker.norm_squared() + 0.5 * w_sq
    }

    fn casimir_grad(&self, x: &DVector<f64>) -> DVector<f64> {
        self.project_onto_vertex_nullspace(x)
    }
}

/// Rigid-body `so(3)*` Lie–Poisson manifold ($n = 3$, $\{F, G\}(L) = -L \cdot (\nabla F \times \nabla G)$,
/// flow $\dot{L} = L \times \nabla H(L) = J(L) \nabla H(L)$, curved spherical Casimir $\psi(L) = \|L\|_2^2$).
#[derive(Debug, Clone, Copy, Default)]
pub struct So3Algebra;

impl So3Algebra {
    pub fn new() -> Self {
        Self
    }
}

impl LiePoissonManifold for So3Algebra {
    fn dim(&self) -> usize {
        3
    }

    fn poisson_apply(&self, x: &DVector<f64>, v: &DVector<f64>) -> DVector<f64> {
        // L_dot = L x grad_H(L)
        DVector::from_vec(vec![
            x[1] * v[2] - x[2] * v[1],
            x[2] * v[0] - x[0] * v[2],
            x[0] * v[1] - x[1] * v[0],
        ])
    }

    fn poisson_matrix(&self, x: &DVector<f64>) -> DMatrix<f64> {
        // J(L) * v = L x v => J_{01} = -L_2, J_{02} = L_1, J_{12} = -L_0
        DMatrix::from_row_slice(
            3,
            3,
            &[
                0.0, -x[2], x[1], x[2], 0.0, -x[0], -x[1], x[0], 0.0,
            ],
        )
    }

    fn casimir(&self, x: &DVector<f64>) -> f64 {
        x.norm_squared()
    }

    fn casimir_grad(&self, x: &DVector<f64>) -> DVector<f64> {
        2.0 * x
    }
}

/// General finite-dimensional Lie–Poisson coalgebra defined by explicit structure constants
/// $c_{ij}^k = -c_{ji}^k$ with $J_{ij}(x) = \sum_{k=0}^{d-1} c_{ij}^k x_k$ and quadratic
/// Casimir $\psi(x) = \frac{1}{2} x^\top C_{\text{cas}} x$.
#[derive(Debug, Clone)]
pub struct StructureConstantAlgebra {
    dim: usize,
    /// Nonzero triples `(i, j, k, c_ijk)` with `i < j`.
    triples: Vec<(usize, usize, usize, f64)>,
    /// Symmetric matrix defining $\psi(x) = \frac{1}{2} x^\top C x$, $\nabla \psi(x) = C x$.
    casimir_metric: DMatrix<f64>,
}

impl StructureConstantAlgebra {
    pub fn new(
        dim: usize,
        triples: Vec<(usize, usize, usize, f64)>,
        casimir_metric: DMatrix<f64>,
    ) -> Result<Self, QnmError> {
        if casimir_metric.nrows() != dim || casimir_metric.ncols() != dim {
            return Err(QnmError::DimensionMismatch {
                expected: dim,
                actual: casimir_metric.nrows(),
                context: "StructureConstantAlgebra casimir_metric",
            });
        }
        Ok(Self {
            dim,
            triples,
            casimir_metric,
        })
    }
}

impl LiePoissonManifold for StructureConstantAlgebra {
    fn dim(&self) -> usize {
        self.dim
    }

    fn poisson_apply(&self, x: &DVector<f64>, v: &DVector<f64>) -> DVector<f64> {
        let mut out = DVector::zeros(self.dim);
        for &(i, j, k, c_ijk) in &self.triples {
            let j_ij = c_ijk * x[k];
            out[i] += j_ij * v[j];
            out[j] -= j_ij * v[i];
        }
        out
    }

    fn poisson_matrix(&self, x: &DVector<f64>) -> DMatrix<f64> {
        let mut j_mat = DMatrix::zeros(self.dim, self.dim);
        for &(i, j, k, c_ijk) in &self.triples {
            let val = c_ijk * x[k];
            j_mat[(i, j)] += val;
            j_mat[(j, i)] -= val;
        }
        j_mat
    }

    fn casimir(&self, x: &DVector<f64>) -> f64 {
        0.5 * x.dot(&(&self.casimir_metric * x))
    }

    fn casimir_grad(&self, x: &DVector<f64>) -> DVector<f64> {
        &self.casimir_metric * x
    }
}

/// Computes the matrix rank and an orthonormal basis $N_{\ker} \in \mathbb{R}^{n \times r_{\ker}}$
/// for the right nullspace $\ker A = \{v \in \mathbb{R}^n : A v = 0\}$ via SVD + Modified Gram-Schmidt.
fn compute_rank_and_nullspace(mat: &DMatrix<f64>) -> (usize, DMatrix<f64>) {
    let n = mat.ncols();
    if n == 0 {
        return (0, DMatrix::zeros(0, 0));
    }
    let svd = mat.clone().svd(false, true);
    let sigma_max = svd.singular_values.max();
    let tol = sigma_max * (n as f64) * f64::EPSILON * SVD_RANK_EPS_MULT;

    let rank = svd.singular_values.iter().filter(|&&s| s > tol).count();
    let ker_dim = n.saturating_sub(rank);
    if ker_dim == 0 {
        return (rank, DMatrix::zeros(n, 0));
    }

    let v_t = svd.v_t.expect("SVD requested with compute_v = true");
    let mut cols: Vec<DVector<f64>> = Vec::with_capacity(ker_dim);
    for (idx, &sigma) in svd.singular_values.iter().enumerate() {
        if sigma <= tol {
            cols.push(v_t.row(idx).transpose());
        }
    }
    // Modified Gram-Schmidt + deterministic first-nonzero-positive sign canonicalization.
    let mut ortho_cols: Vec<DVector<f64>> = Vec::with_capacity(cols.len());
    for mut col in cols {
        for prev in &ortho_cols {
            let proj = prev.dot(&col);
            col -= proj * prev;
        }
        let norm = col.norm();
        if norm > 1e-12 {
            col /= norm;
            if let Some(&first_nz) = col.iter().find(|&&v| v.abs() > 1e-12)
                && first_nz < 0.0
            {
                col = -col;
            }
            ortho_cols.push(col);
        }
    }

    let basis = if ortho_cols.is_empty() {
        DMatrix::zeros(n, 0)
    } else {
        DMatrix::from_columns(&ortho_cols)
    };
    (rank, basis)
}
