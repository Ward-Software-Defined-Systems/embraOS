//! Bounded delta ingestion channel and burst-coalescing helper for `embra-qnmd`.
//!
//! Coalesces back-to-back `PushWorldDeltas` mutations from `embra-brain`, `embrad`, and
//! `embra-swarmd` so high-frequency bursts amortize into a single multigraph update,
//! `EgoSubgraph` extraction, and symplectic midpoint step.

use embra_common::proto::qnm::v1::{
    EdgeDelta, EpochStateSummary, NodeDelta, PushWorldDeltasRequest, Stratum as WireStratum,
};
use embra_qnm::{EdgeDeltaSpec, NodeDeltaSpec, NodeKind, Stratum};
use tokio::sync::{mpsc, oneshot};

/// Bounded capacity of the delta ingestion queue before applying backpressure.
pub const INGEST_QUEUE_CAPACITY: usize = 256;

/// Maximum queued delta requests merged into a single symplectic actor tick.
pub const MAX_COALESCED_REQUESTS: usize = 32;

/// Single queued delta batch awaiting ingestion by the QNM state actor.
pub struct IngestItem {
    pub emitter_service: String,
    pub nodes: Vec<NodeDeltaSpec>,
    pub edges: Vec<EdgeDeltaSpec>,
    pub reply: oneshot::Sender<Result<EpochStateSummary, String>>,
}

/// Cloneable handle used by gRPC handlers to enqueue `PushWorldDeltas` requests.
#[derive(Clone)]
pub struct IngestHandle {
    tx: mpsc::Sender<IngestItem>,
}

impl IngestHandle {
    pub fn channel() -> (Self, mpsc::Receiver<IngestItem>) {
        let (tx, rx) = mpsc::channel(INGEST_QUEUE_CAPACITY);
        (Self { tx }, rx)
    }

    pub async fn submit(&self, req: PushWorldDeltasRequest) -> Result<EpochStateSummary, String> {
        let nodes = req.nodes.into_iter().map(convert_node_delta).collect();
        let edges = req.edges.into_iter().map(convert_edge_delta).collect();
        let (reply_tx, reply_rx) = oneshot::channel();
        let item = IngestItem {
            emitter_service: req.emitter_service,
            nodes,
            edges,
            reply: reply_tx,
        };
        self.tx
            .send(item)
            .await
            .map_err(|_| "embra-qnmd state actor is shutting down".to_string())?;
        reply_rx
            .await
            .map_err(|_| "embra-qnmd state actor dropped delta reply".to_string())?
    }
}

/// Coalesced delta batch `(nodes, edges, reply_channels)`.
pub type CoalescedDeltaBurst = (
    Vec<NodeDeltaSpec>,
    Vec<EdgeDeltaSpec>,
    Vec<oneshot::Sender<Result<EpochStateSummary, String>>>,
);

/// Drains `first` plus up to `MAX_COALESCED_REQUESTS - 1` immediately-ready items from `rx`.
pub fn drain_coalesced_burst(
    first: IngestItem,
    rx: &mut mpsc::Receiver<IngestItem>,
) -> CoalescedDeltaBurst {
    let mut nodes = first.nodes;
    let mut edges = first.edges;
    let mut replies = vec![first.reply];

    for _ in 1..MAX_COALESCED_REQUESTS {
        let Ok(next) = rx.try_recv() else {
            break;
        };
        nodes.extend(next.nodes);
        edges.extend(next.edges);
        replies.push(next.reply);
    }
    (nodes, edges, replies)
}

fn convert_node_delta(nd: NodeDelta) -> NodeDeltaSpec {
    let parsed_kind = NodeKind::from_wire_str(&nd.node_kind);
    let stratum = match WireStratum::try_from(nd.stratum).ok() {
        Some(WireStratum::Cognitive) => Stratum::Cognitive,
        Some(WireStratum::Somatic) => Stratum::Somatic,
        Some(WireStratum::Collective) => Stratum::Collective,
        Some(WireStratum::Unspecified) | None => parsed_kind.default_stratum(),
    };
    NodeDeltaSpec {
        node_id: nd.node_id,
        stratum,
        node_kind: nd.node_kind,
        removed: nd.removed,
        feature_vec: nd.feature_vec,
        attrs: nd.attrs.into_iter().collect(),
        timestamp_ms: nd.timestamp_ms,
    }
}

fn convert_edge_delta(ed: EdgeDelta) -> EdgeDeltaSpec {
    EdgeDeltaSpec {
        src_id: ed.src_id,
        dst_id: ed.dst_id,
        relation: ed.relation,
        removed: ed.removed,
        weight: ed.weight,
        timestamp_ms: ed.timestamp_ms,
    }
}
