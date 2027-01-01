//! What the service is told, and how it is taken in.
//!
//! Two programs tell it something, each known by the certificate of its call: the brain, of this
//! instance's turns, memories, tool calls and machine, and the swarm service, of the swarm.
//! `embra_common::qnm_wire::admit` holds what they send at the wire, before anything is queued
//! (`grpc.rs`): the swarm service to the swarm's kinds and ids, both to its sizes, and nobody to
//! a node or a link of the sealed soul. What passes is queued here, and back-to-back requests
//! are merged into one update of the world graph and one step.
//!
//! The queue has an end. A request that finds it full is refused at once, and its teller goes
//! on without it: a teller that waited would hold its request in this process's memory, and
//! there is no bound on how many wait.

use embra_common::proto::qnm::v1::{
    EdgeDelta, EpochStateSummary, NodeDelta, PushWorldDeltasRequest, Stratum as WireStratum,
};
use embra_qnm::{EdgeDeltaSpec, NodeDeltaSpec, NodeKind, Stratum};
use tokio::sync::{mpsc, oneshot};

/// How many requests wait for the actor at most. (An estimate: the actor takes up to
/// [`MAX_COALESCED_REQUESTS`] of them in one step, and each of the two tellers sends one at a
/// time.)
pub const INGEST_QUEUE_CAPACITY: usize = 64;

/// Why a request was not taken in.
#[derive(Debug, PartialEq, Eq)]
pub enum NotTaken {
    /// As many wait for the actor as the queue holds.
    Full,
    /// The actor is gone, or going.
    Stopping,
    /// The actor took it and could not make its step.
    Failed(String),
}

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

    /// Queues a request for the actor without waiting, and hands back where its answer comes.
    pub fn queue(&self, req: PushWorldDeltasRequest) -> Result<oneshot::Receiver<Result<EpochStateSummary, String>>, NotTaken> {
        let nodes = req.nodes.into_iter().map(convert_node_delta).collect();
        let edges = req.edges.into_iter().map(convert_edge_delta).collect();
        let (reply_tx, reply_rx) = oneshot::channel();
        let item = IngestItem {
            emitter_service: req.emitter_service,
            nodes,
            edges,
            reply: reply_tx,
        };
        match self.tx.try_send(item) {
            Ok(()) => Ok(reply_rx),
            Err(mpsc::error::TrySendError::Full(_)) => Err(NotTaken::Full),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(NotTaken::Stopping),
        }
    }

    pub async fn submit(&self, req: PushWorldDeltasRequest) -> Result<EpochStateSummary, NotTaken> {
        match self.queue(req)?.await {
            Ok(Ok(summary)) => Ok(summary),
            Ok(Err(why)) => Err(NotTaken::Failed(why)),
            Err(_) => Err(NotTaken::Stopping),
        }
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

#[cfg(test)]
mod tests {
    use super::{INGEST_QUEUE_CAPACITY, IngestHandle, NotTaken};
    use embra_common::proto::qnm::v1::PushWorldDeltasRequest;
    use embra_common::qnm_wire::SEALED_KINDS;
    use embra_qnm::NodeKind;

    /// The queue has an end: a request that finds it full is refused at once, with nothing of
    /// it kept, and the next is taken once the actor has taken one off. A queue whose actor is
    /// gone takes nothing and says so.
    #[test]
    fn a_request_that_finds_the_queue_full_is_refused_at_once_and_taken_once_there_is_room() {
        let (handle, mut actor_side) = IngestHandle::channel();
        let told = || PushWorldDeltasRequest { emitter_service: "embra-brain".to_string(), nodes: Vec::new(), edges: Vec::new() };
        let waiting: Vec<_> = (0..INGEST_QUEUE_CAPACITY).map(|at| handle.queue(told()).unwrap_or_else(|why| panic!("request {at}: {why:?}"))).collect();
        assert_eq!(handle.queue(told()).err(), Some(NotTaken::Full));
        assert_eq!(handle.queue(told()).err(), Some(NotTaken::Full), "and again, for as long as it is full");
        assert_eq!(waiting.len(), INGEST_QUEUE_CAPACITY);

        assert!(actor_side.try_recv().is_ok(), "the actor takes one off");
        assert!(handle.queue(told()).is_ok(), "and there is room for one");
        assert_eq!(handle.queue(told()).err(), Some(NotTaken::Full));

        drop(actor_side);
        assert_eq!(handle.queue(told()).err(), Some(NotTaken::Stopping));
    }

    /// The wire's rules refuse the sealed soul's kind by its spellings, and those are the ones
    /// the world graph reads as that kind: a spelling added there is added to the rules.
    #[test]
    fn the_kind_the_wire_refuses_is_the_one_the_world_graph_reads_as_the_souls() {
        for spelling in SEALED_KINDS {
            assert_eq!(NodeKind::from_wire_str(spelling), NodeKind::IdentityAnchor, "{spelling}");
            assert_eq!(NodeKind::from_wire_str(&format!("  {spelling} ")), NodeKind::IdentityAnchor, "white space around it is trimmed there");
        }
        for other in ["KgSemantic", "SwarmPeer", "ToolCall", "anything else", "IDENTITYANCHOR", "identityanchor"] {
            assert_ne!(NodeKind::from_wire_str(other), NodeKind::IdentityAnchor, "{other}");
        }
    }
}
