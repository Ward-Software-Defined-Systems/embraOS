//! What the swarm service tells the QNM service (embraOS-QNM, experimental; `embra-qnmd`,
//! `127.0.0.1:50004`) of the swarm: who is linked, the epoch and its phase, the frame, where
//! the ledger stands.
//!
//! Each change the watchers are told of (`WatchEvent`) becomes nodes and links of the
//! collective stratum and goes into a bounded queue (`try_send`), so nothing of the swarm
//! waits for the QNM service. A task of its own sends what is queued, as this service, over
//! TLS on loopback. It sends only while embrad's record says that the QNM service was started
//! ([`embra_boot::qnm::STATUS_PATH`]): embraOS-QNM is off until its operator switches it on,
//! and while it is off this service asks the trust service for no certificate, dials nothing,
//! and keeps nothing for later.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use embra_boot::swarm::SERVICE_NAME;
use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
use embra_common::proto::qnm::v1::{EdgeDelta, NodeDelta, PushWorldDeltasRequest, Stratum};
use embra_common::proto::trust::CertRole;
use embra_common::tls;
use embra_swarm::proto::watch_event::Change;
use embra_swarm::proto::{LedgerStand, MemberLink, Phase, WatchEvent};
use tokio::sync::{mpsc, watch};
use tonic::transport::Channel;

use crate::trust;

const QUEUE_CAPACITY: usize = 256;
const DIAL_TIMEOUT: Duration = Duration::from_millis(1500);
const PUSH_TIMEOUT: Duration = Duration::from_millis(1500);

/// Fire-and-forget sender attached to `Driver`.
#[derive(Clone)]
pub struct QnmSender {
    tx: mpsc::Sender<PushWorldDeltasRequest>,
    /// How many batches were let go because there was no QNM service to send them to.
    #[cfg_attr(not(test), expect(dead_code, reason = "the tests wait on it; the service itself reads no count of what it let go"))]
    let_go: watch::Receiver<u64>,
}

impl QnmSender {
    /// Enqueues a `WatchEvent` if it maps to a `STRATUM_COLLECTIVE` node or edge delta.
    pub fn observe_watch(&self, epoch_hex: Option<&str>, event: &WatchEvent) {
        if let Some(req) = deltas_from_watch(epoch_hex, event) {
            let _ = self.tx.try_send(req);
        }
    }

    /// Enqueues charter closure when an epoch is put away.
    pub fn observe_epoch_closed(&self, epoch_hex: &str) {
        if epoch_hex.is_empty() {
            return;
        }
        let req = PushWorldDeltasRequest {
            emitter_service: SERVICE_NAME.to_string(),
            nodes: vec![NodeDelta {
                node_id: format!("swarm:charter:{epoch_hex}"),
                stratum: Stratum::Collective as i32,
                node_kind: "SwarmCharter".to_string(),
                removed: true,
                feature_vec: Vec::new(),
                attrs: HashMap::new(),
                timestamp_ms: now_ms(),
            }],
            edges: Vec::new(),
        };
        let _ = self.tx.try_send(req);
    }
}

/// Whether there is a QNM service to send to, by embrad's record of it at `record`: it was
/// started, and runs or will answer. No record, one that does not read, and every other state
/// (switched off, off on the kernel line, waiting for a soul, given up) are "not there".
fn there(record: &Path) -> bool {
    embra_boot::qnm::read_status(record).ok().flatten().is_some_and(|status| status.state.is_coming())
}

/// Starts the task that sends what is queued, with this service's own client certificate, to
/// the QNM service at `qnm_addr` while embrad's record at `record` says that it is there.
pub fn spawn(trust_link: trust::Link, qnm_addr: SocketAddr, record: PathBuf) -> QnmSender {
    let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
    let (let_go_tx, let_go) = watch::channel(0);
    let tokens_dir = trust_link
        .token
        .parent()
        .map_or_else(|| std::path::PathBuf::from(tls::TOKENS_DIR), std::path::Path::to_path_buf);
    let trust_cfg = tls::Trust {
        address: trust_link.address,
        ca: trust_link.ca,
        tokens: tokens_dir,
    };
    tokio::spawn(worker(trust_cfg, qnm_addr, record, rx, let_go_tx));
    QnmSender { tx, let_go }
}

async fn worker(
    trust_cfg: tls::Trust,
    qnm_addr: SocketAddr,
    record: PathBuf,
    mut rx: mpsc::Receiver<PushWorldDeltasRequest>,
    let_go: watch::Sender<u64>,
) {
    let mut client_tls: Option<Arc<tls::ClientTls>> = None;
    let mut client: Option<QnmServiceClient<Channel>> = None;

    while let Some(mut batch) = rx.recv().await {
        // Coalesce immediately queued collective deltas into one gRPC burst
        while batch.nodes.len() + batch.edges.len() < 128 {
            let Ok(more) = rx.try_recv() else {
                break;
            };
            batch.nodes.extend(more.nodes);
            batch.edges.extend(more.edges);
        }

        // One small file on `/run` a batch: without a QNM service the batch is let go, and a
        // connection to one that went is given up, so that a later one is dialled anew.
        if !there(&record) {
            client = None;
            let_go.send_modify(|count| *count += 1);
            continue;
        }

        if client_tls.is_none() {
            client_tls = obtain_client_tls(&trust_cfg).await;
        }
        let Some(tls_cfg) = client_tls.as_ref() else {
            continue;
        };

        if client.is_none() {
            let dial = tls::channel_now(tls_cfg.clone(), qnm_addr, tls::QNM_SERVICE);
            if let Ok(Ok(ch)) = tokio::time::timeout(DIAL_TIMEOUT, dial).await {
                client = Some(QnmServiceClient::new(ch).max_decoding_message_size(64 * 1024));
            }
        }

        let Some(c) = client.as_mut() else {
            continue;
        };

        let mut req = tonic::Request::new(batch);
        req.set_timeout(PUSH_TIMEOUT);
        if let Err(status) = tokio::time::timeout(PUSH_TIMEOUT, c.push_world_deltas(req))
            .await
            .unwrap_or_else(|_| Err(tonic::Status::deadline_exceeded("push timeout")))
        {
            // Keep channel on FailedPrecondition (pre-seal standby); drop and reconnect on I/O break
            if status.code() != tonic::Code::FailedPrecondition {
                client = None;
            }
        }
    }
}

async fn obtain_client_tls(trust_cfg: &tls::Trust) -> Option<Arc<tls::ClientTls>> {
    let identity = tokio::time::timeout(
        DIAL_TIMEOUT,
        tls::own_identity(trust_cfg, SERVICE_NAME, CertRole::Client),
    )
    .await
    .ok()?
    .ok()?;
    tls::client_config(&trust_cfg.authority().ok()?, Some(&identity), tls::ALPN_H2).ok()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Pure translation from a `WatchEvent` into `STRATUM_COLLECTIVE` graph deltas.
pub fn deltas_from_watch(
    fallback_epoch_hex: Option<&str>,
    event: &WatchEvent,
) -> Option<PushWorldDeltasRequest> {
    let ts_ms = if event.at_ms > 0 { event.at_ms } else { now_ms() };
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let charter_key = |ep: &str| format!("swarm:charter:{ep}");

    match event.change.as_ref()? {
        Change::Epoch(change) => {
            let phase = change.phase();
            let ep_hex = change
                .epoch
                .as_ref()
                .filter(|e| !e.id.is_empty())
                .map(|e| crate::store::hex(&e.id))
                .or_else(|| fallback_epoch_hex.map(str::to_string))
                .unwrap_or_else(|| "active".to_string());
            let charter_id = charter_key(&ep_hex);
            let removed = matches!(phase, Phase::Idle);
            let phase_val = match phase {
                Phase::Running => 1.0,
                Phase::Paused | Phase::Suspended => 0.5,
                Phase::Forming | Phase::Invited => 0.25,
                _ => 0.0,
            };
            let mut attrs = HashMap::from([("phase".to_string(), format!("{phase:?}"))]);
            if let Some(info) = &change.epoch {
                attrs.insert("term".to_string(), info.term.to_string());
                attrs.insert("leader".to_string(), info.leader.to_string());
                if let Some(ledger) = &info.ledger {
                    let stand = ledger.stand();
                    let ledger_id = format!("swarm:ledger:{ep_hex}");
                    let stand_val = match stand {
                        LedgerStand::Open => 1.0,
                        LedgerStand::Sealed => 0.8,
                        LedgerStand::Paused => 0.4,
                        _ => 0.0,
                    };
                    nodes.push(NodeDelta {
                        node_id: ledger_id.clone(),
                        stratum: Stratum::Collective as i32,
                        node_kind: "LedgerHead".to_string(),
                        removed,
                        feature_vec: vec![stand_val, ledger.heads.len() as f32],
                        attrs: HashMap::from([
                            ("stand".to_string(), format!("{stand:?}")),
                            ("streams".to_string(), ledger.heads.len().to_string()),
                        ]),
                        timestamp_ms: ts_ms,
                    });
                    if !removed {
                        edges.push(EdgeDelta {
                            src_id: charter_id.clone(),
                            dst_id: ledger_id,
                            relation: "commits_ledger".to_string(),
                            removed: false,
                            weight: 1.0,
                            timestamp_ms: ts_ms,
                        });
                    }
                }
            }
            nodes.push(NodeDelta {
                node_id: charter_id,
                stratum: Stratum::Collective as i32,
                node_kind: "SwarmCharter".to_string(),
                removed,
                feature_vec: vec![phase_val],
                attrs,
                timestamp_ms: ts_ms,
            });
        }
        Change::Frame(frame) => {
            let ep_hex = fallback_epoch_hex.unwrap_or("active");
            let charter_id = charter_key(ep_hex);
            let frame_id = format!("swarm:frame:{ep_hex}:v{}", frame.version);
            nodes.push(NodeDelta {
                node_id: frame_id.clone(),
                stratum: Stratum::Collective as i32,
                node_kind: "SwarmFrame".to_string(),
                removed: false,
                feature_vec: vec![
                    frame.version as f32,
                    frame.terms.len() as f32,
                    frame.kinds.len() as f32,
                ],
                attrs: HashMap::from([
                    ("version".to_string(), frame.version.to_string()),
                    ("terms".to_string(), frame.terms.len().to_string()),
                    ("kinds".to_string(), frame.kinds.len().to_string()),
                ]),
                timestamp_ms: ts_ms,
            });
            edges.push(EdgeDelta {
                src_id: frame_id,
                dst_id: charter_id,
                relation: "governed_by_charter".to_string(),
                removed: false,
                weight: 1.0,
                timestamp_ms: ts_ms,
            });
        }
        Change::Member(row) => {
            let ep_hex = fallback_epoch_hex.unwrap_or("active");
            let charter_id = charter_key(ep_hex);
            let peer_id = format!("swarm:peer:{ep_hex}:{}", row.member);
            let link = row.link();
            let removed = matches!(link, MemberLink::Out);
            let link_score = match link {
                MemberLink::Own | MemberLink::Up => 1.0,
                MemberLink::Lost => 0.2,
                MemberLink::Out => 0.0,
            };
            nodes.push(NodeDelta {
                node_id: peer_id.clone(),
                stratum: Stratum::Collective as i32,
                node_kind: "SwarmPeer".to_string(),
                removed,
                feature_vec: vec![link_score],
                // The member by its number and its link, and not its name: a name is another
                // machine's own words, and the QNM service has no use for them.
                attrs: HashMap::from([
                    ("member".to_string(), row.member.to_string()),
                    ("link".to_string(), format!("{link:?}")),
                ]),
                timestamp_ms: ts_ms,
            });
            edges.push(EdgeDelta {
                src_id: peer_id.clone(),
                dst_id: charter_id,
                relation: "governed_by_charter".to_string(),
                removed,
                weight: 1.0,
                timestamp_ms: ts_ms,
            });
            edges.push(EdgeDelta {
                src_id: peer_id,
                dst_id: format!("swarm:peer:{ep_hex}:self"),
                relation: "attested_by_link".to_string(),
                removed: !matches!(link, MemberLink::Own | MemberLink::Up),
                weight: link_score,
                timestamp_ms: ts_ms,
            });
        }
        Change::Entry(entry) => {
            let at = entry.at.as_ref()?;
            if !entry.refused.is_empty() {
                return None;
            }
            let ep_hex = fallback_epoch_hex.unwrap_or("active");
            let entry_node = format!("swarm:entry:{ep_hex}:{}.{}", at.author, at.seq);
            let peer_id = format!("swarm:peer:{ep_hex}:{}", at.author);
            nodes.push(NodeDelta {
                node_id: entry_node.clone(),
                stratum: Stratum::Collective as i32,
                node_kind: "SwarmFrame".to_string(),
                removed: false,
                feature_vec: vec![if entry.work { 1.0 } else { 0.5 }],
                // Whether it is work, and not its kind: a kind's name is a frame's, which the
                // intelligences of other machines write.
                attrs: HashMap::from([("work".to_string(), entry.work.to_string())]),
                timestamp_ms: ts_ms,
            });
            edges.push(EdgeDelta {
                src_id: peer_id,
                dst_id: entry_node,
                relation: if entry.work {
                    "delegates_act".to_string()
                } else {
                    "governed_by_charter".to_string()
                },
                removed: false,
                weight: 1.0,
                timestamp_ms: ts_ms,
            });
        }
        _ => return None,
    }

    (!nodes.is_empty() || !edges.is_empty()).then(|| PushWorldDeltasRequest {
        emitter_service: SERVICE_NAME.to_string(),
        nodes,
        edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_common::proto::qnm::v1::qnm_service_server::{QnmService, QnmServiceServer};
    use embra_common::proto::qnm::v1::{
        CognitiveFrameRequest, CognitiveFrameResponse, ConsolidationRequest, ConsolidationResponse,
        EpochStateSummary, HealthRequest, HealthResponse, OutcomeRecord, PreFlightRequest,
        PreFlightResponse, RecordAck,
    };
    use embra_common::tls::test_support::{StandInTrust, TestCa, Usage};
    use embra_swarm::proto::{EntryRef, EpochChange, EpochInfo, Frame, LedgerInfo, MemberRow, WireEntry};
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tonic::{Request, Response, Status};

    #[test]
    fn watch_events_translate_to_collective_stratum_deltas() {
        let member_ev = WatchEvent {
            seq: 1,
            at_ms: 4200,
            change: Some(Change::Member(MemberRow {
                member: 1,
                name: "boreas".into(),
                link: MemberLink::Up as i32,
                ..Default::default()
            })),
        };
        let req = deltas_from_watch(Some("3f9a1c2e77b0"), &member_ev).expect("member delta");
        assert_eq!(req.emitter_service, "embra-swarmd");
        assert_eq!(req.nodes[0].node_kind, "SwarmPeer");
        assert_eq!(req.nodes[0].stratum, Stratum::Collective as i32);
        assert!(req.edges.iter().any(|e| e.relation == "attested_by_link" && !e.removed));

        let frame_ev = WatchEvent {
            seq: 2,
            at_ms: 4300,
            change: Some(Change::Frame(Frame {
                version: 3,
                ..Default::default()
            })),
        };
        let f_req = deltas_from_watch(Some("3f9a1c2e77b0"), &frame_ev).expect("frame delta");
        assert_eq!(f_req.nodes[0].node_kind, "SwarmFrame");
        assert_eq!(f_req.edges[0].relation, "governed_by_charter");

        let epoch_ev = WatchEvent {
            seq: 3,
            at_ms: 4400,
            change: Some(Change::Epoch(EpochChange {
                phase: Phase::Running as i32,
                epoch: Some(EpochInfo {
                    id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0],
                    term: 1,
                    leader: 0,
                    ledger: Some(LedgerInfo {
                        stand: LedgerStand::Open as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        let e_req = deltas_from_watch(None, &epoch_ev).expect("epoch delta");
        assert!(e_req.nodes.iter().any(|n| n.node_kind == "SwarmCharter"));
        assert!(e_req.nodes.iter().any(|n| n.node_kind == "LedgerHead"));
        assert!(e_req.edges.iter().any(|e| e.relation == "commits_ledger"));
    }

    /// Whatever this service makes of a change passes the rules the QNM service holds it to at
    /// its port (`embra_common::qnm_wire`): the swarm's kinds, ids and relations. A kind or a
    /// relation added here without a place in those rules would have its whole request refused,
    /// and nothing of the swarm would reach the QNM service. No delta carries a member's name
    /// or a message kind's, which are other machines' words.
    #[test]
    fn what_is_made_of_every_change_passes_the_qnm_services_rules_and_carries_no_words_of_another_machine() {
        use embra_common::qnm_wire::{Teller, admit};
        let event = |change: Change| WatchEvent { seq: 1, at_ms: 4200, change: Some(change) };
        let member = |link: MemberLink| Change::Member(MemberRow { member: 2, name: "boreas-the-north-wind".into(), link: link as i32, ..Default::default() });
        let epoch = |phase: Phase, stand: LedgerStand| {
            Change::Epoch(EpochChange {
                phase: phase as i32,
                epoch: Some(EpochInfo { id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0], term: 2, leader: 1, ledger: Some(LedgerInfo { stand: stand as i32, ..Default::default() }), ..Default::default() }),
                ..Default::default()
            })
        };
        let entry = |work: bool| Change::Entry(WireEntry { at: Some(EntryRef { author: 2, seq: 7 }), kind: "a-kind-the-frame-names".into(), work, ..Default::default() });
        let changes = vec![
            member(MemberLink::Own), member(MemberLink::Up), member(MemberLink::Lost), member(MemberLink::Out),
            epoch(Phase::Forming, LedgerStand::Open), epoch(Phase::Running, LedgerStand::Open), epoch(Phase::Paused, LedgerStand::Paused), epoch(Phase::Running, LedgerStand::Sealed), epoch(Phase::Idle, LedgerStand::Sealed),
            Change::Frame(Frame { version: 3, ..Default::default() }),
            entry(true), entry(false),
        ];
        let mut made = 0;
        for change in changes {
            let Some(request) = deltas_from_watch(Some("3f9a1c2e77b0"), &event(change.clone())) else {
                panic!("nothing was made of {change:?}");
            };
            made += 1;
            let told = format!("{request:?}");
            assert!(!told.contains("boreas") && !told.contains("a-kind-the-frame-names"), "another machine's words are sent on: {told}");
            if let Err(refused) = admit(Teller::SwarmService, request, &|_| false) {
                panic!("the QNM service would refuse what is made of {change:?}: {refused}");
            }
        }
        assert_eq!(made, 12);
        // A charter that was put away is told as a removal, and passes too.
        let (tx, mut rx) = mpsc::channel(4);
        QnmSender { tx, let_go: watch::channel(0).1 }.observe_epoch_closed("3f9a1c2e77b0");
        let closed = rx.try_recv().expect("the charter's removal");
        assert!(admit(Teller::SwarmService, closed, &|_| false).is_ok());
    }

    type ReceivedBatches = Vec<(Option<String>, PushWorldDeltasRequest)>;

    #[derive(Clone)]
    struct CollectQnm {
        received: Arc<Mutex<ReceivedBatches>>,
        /// How many batches it was sent.
        count: Arc<watch::Sender<usize>>,
    }

    #[tonic::async_trait]
    impl QnmService for CollectQnm {
        async fn push_world_deltas(
            &self,
            request: Request<PushWorldDeltasRequest>,
        ) -> Result<Response<EpochStateSummary>, Status> {
            let caller = tls::Caller::of(&request).and_then(|c| c.service.clone());
            let held = {
                let mut received = self.received.lock().unwrap();
                received.push((caller, request.into_inner()));
                received.len()
            };
            self.count.send_replace(held);
            Ok(Response::new(EpochStateSummary {
                epoch_id: 1,
                psi_residual: 0.0,
                latest_surprise: 0.0,
                suggest_epoch_close: false,
            }))
        }
        async fn evaluate_pre_flight(&self, _: Request<PreFlightRequest>) -> Result<Response<PreFlightResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn query_cognitive_frame(&self, _: Request<CognitiveFrameRequest>) -> Result<Response<CognitiveFrameResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn record_outcome(&self, _: Request<OutcomeRecord>) -> Result<Response<RecordAck>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn get_health_and_invariants(&self, _: Request<HealthRequest>) -> Result<Response<HealthResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn trigger_consolidation(&self, _: Request<ConsolidationRequest>) -> Result<Response<ConsolidationResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
        async fn health_check(&self, _: Request<embra_common::HealthCheckRequest>) -> Result<Response<embra_common::HealthCheckResponse>, Status> {
            Err(Status::unimplemented("unused"))
        }
    }

    /// The swarm service tells the QNM service of the swarm under its own name, with a
    /// certificate of its own, and only while embrad's record says that there is a QNM
    /// service. While embraOS-QNM is off, as on every machine that never switched it on, it
    /// asks the trust service for no certificate and dials nothing, and what it had to say is
    /// let go and not sent later.
    #[tokio::test]
    async fn the_swarm_is_told_to_the_qnm_service_under_the_swarm_services_name_and_only_while_there_is_one() {
        use embra_boot::qnm::{ServiceState, Status as QnmStatus};
        let dir = std::env::temp_dir().join(format!("swarmd-qnm-mtls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("qnm-status");

        let token = "abcdef0123456789abcdef0123456789";
        let trust = StandInTrust::start(TestCa::new(), &dir, &[(SERVICE_NAME, token)]).await;
        std::fs::write(dir.join("embra-swarmd.token"), format!("{token}\n")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qnm_addr = listener.local_addr().unwrap();
        let incoming = tls::serving(
            listener,
            &trust.ca.authority(),
            &trust.ca.service(tls::QNM_SERVICE, Usage::Server),
            tls::Callers::Only(vec![SERVICE_NAME.to_string()]),
        )
        .unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let count = Arc::new(watch::channel(0).0);
        let svc = CollectQnm { received: received.clone(), count: count.clone() };
        let server_task = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(QnmServiceServer::new(svc))
                .serve_with_incoming(incoming)
                .await;
        });

        let link = trust::Link {
            address: trust.address,
            ca: trust.ca_file.clone(),
            token: dir.join("embra-swarmd.token"),
        };
        let sender = spawn(link, qnm_addr, record.clone());
        let member = |seq: u64, name: &str| WatchEvent {
            seq,
            at_ms: 5000 + seq,
            change: Some(Change::Member(MemberRow {
                member: seq as u32,
                name: name.into(),
                link: MemberLink::Up as i32,
                ..Default::default()
            })),
        };
        let mut let_go = sender.let_go.clone();
        let members_sent = |batches: &ReceivedBatches| -> Vec<String> {
            batches.iter().flat_map(|(_, batch)| batch.nodes.iter()).map(|node| node.node_id.clone()).collect()
        };

        // No record, as on a machine without embrad, and each state in which no QNM service was started.
        let mut gone = 0;
        let not_there = [
            None,
            Some(QnmStatus::of(ServiceState::Off)),
            Some(QnmStatus::because(ServiceState::Disabled, "the kernel line")),
            Some(QnmStatus::because(ServiceState::Waiting, "no soul is sealed yet")),
            Some(QnmStatus::because(ServiceState::Halted, "it ended three times")),
            Some(QnmStatus::because(ServiceState::Unavailable, "no program")),
        ];
        for status in &not_there {
            if let Some(status) = status {
                embra_boot::qnm::write_status(&record, status).unwrap();
            }
            gone += 1;
            sender.observe_watch(Some("deadbeefcafe"), &member(gone, "boreas"));
            // Let go, or sent after all: the second is the fault, and is not waited out.
            let mut sent = count.subscribe();
            tokio::select! {
                let_go = let_go.wait_for(|count| *count >= gone) => drop(let_go.expect("the task runs")),
                _ = sent.wait_for(|held| *held >= 1) => panic!("what the swarm said was sent while embrad's record names no QNM service: {status:?}"),
            }
        }
        assert!(trust.asked().is_empty(), "no certificate is asked for while there is no QNM service: {:?}", trust.asked());
        assert!(received.lock().unwrap().is_empty(), "and nothing is sent");

        // embrad started the service: what the swarm says from here on is sent, and nothing from before.
        embra_boot::qnm::write_status(&record, &QnmStatus::of(ServiceState::Starting)).unwrap();
        sender.observe_watch(Some("deadbeefcafe"), &member(20, "zephyr"));
        count.subscribe().wait_for(|held| *held >= 1).await.expect("the stand-in is there");
        {
            let batches = received.lock().unwrap();
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].0.as_deref(), Some("embra-swarmd"), "the caller, by its certificate");
            assert_eq!(batches[0].1.emitter_service, "embra-swarmd");
            assert!(batches[0].1.nodes.iter().any(|n| n.node_kind == "SwarmPeer"));
            assert_eq!(members_sent(&batches), ["swarm:peer:deadbeefcafe:20"], "what was said while it was off is not sent later");
            let peer = &batches[0].1.nodes[0];
            assert!(!peer.attrs.contains_key("name") && !format!("{peer:?}").contains("zephyr"), "a member's name is its machine's own words and is not sent on: {peer:?}");
        }
        let asked = trust.asked();
        assert_eq!(asked.len(), 1, "one certificate: {asked:?}");
        assert_eq!((asked[0].service.as_str(), asked[0].role), (SERVICE_NAME, CertRole::Client));

        // Switched off again: let go as before.
        embra_boot::qnm::write_status(&record, &QnmStatus::of(ServiceState::Off)).unwrap();
        sender.observe_watch(Some("deadbeefcafe"), &member(21, "notos"));
        let mut sent = count.subscribe();
        tokio::select! {
            let_go = let_go.wait_for(|count| *count > gone) => drop(let_go.expect("the task runs")),
            _ = sent.wait_for(|held| *held >= 2) => panic!("what the swarm said was sent after the feature was switched off again"),
        }
        assert_eq!(received.lock().unwrap().len(), 1);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
