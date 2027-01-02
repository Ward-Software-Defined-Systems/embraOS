//! The brain's side of embraOS-QNM (experimental): its client of the QNM service
//! (`embra-qnmd`, `127.0.0.1:50004`), and what the operator switched on.
//!
//! The service is dialled only while the operator's setting says on and embrad's record says
//! the service is there ([`current`]): with the feature off, which is how every machine
//! starts, nothing here reaches a socket, nothing is queued, and a turn is what it is without
//! this module. Switched on, the service is told of turns, memories and tool calls and scores
//! tool calls, and still changes nothing of a turn. What it may change is four parts, each a
//! switch of the operator's ([`in_force`]): the readout in front of a message, the predicted
//! memories in retrieval, the gate's refusals, and the upkeep of memories. All but the readout
//! wait for a learned model the service admitted.
//!
//! - Authenticates over TLS 1.3 as `CN=embra-brain.localhost` (`CertRole::Client`) issued by
//!   `embra-trustd`.
//! - Streams `STRATUM_COGNITIVE` and brain-side `STRATUM_COLLECTIVE` graph mutations plus
//!   post-tool `RecordOutcome` tuples over a bounded background queue (`try_send`, never blocking
//!   any tool dispatch, database write, or conversation turn).
//! - Executes hot-path `QueryCognitiveFrame` and `EvaluatePreFlight` RPCs under tight per-call
//!   timeouts with a short disconnect cool-off so offline, warming-up, or restarting `embra-qnmd`
//!   instances fall back in microseconds to baseline retrieval and deterministic Guardian checks.

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use embra_boot::qnm::{Part, ServiceState, Settings, Status};
use embra_common::proto::qnm::v1::qnm_service_client::QnmServiceClient;
use embra_common::proto::qnm::v1::{
    CandidateAction, CognitiveFrameRequest, CognitiveFrameResponse, ConsolidationRequest,
    ConsolidationResponse, EdgeDelta, HealthRequest, HealthResponse, NodeDelta, OutcomeRecord,
    PreFlightRequest, PreFlightResponse, PushWorldDeltasRequest, Stratum,
};
use embra_common::proto::trust::CertRole;
use embra_common::tls;
use sha2::{Digest, Sha256};
#[cfg(test)]
use tokio::sync::oneshot;
use tokio::sync::{Mutex, mpsc};
use tonic::transport::Channel;
use tracing::info;

use crate::config::SystemConfig;
use crate::db::WardsonDbClient;

const BG_QUEUE_CAPACITY: usize = 512;
const HOT_DIAL_TIMEOUT: Duration =
    Duration::from_millis(if cfg!(debug_assertions) { 8000 } else { 250 });
/// How long a score and a turn's block are waited for, the whole request. With the model's view
/// full the request for a score took about 40 ms on the x86_64 processor it was measured on
/// (`embra-qnmd`'s hand-run `the_whole_of_a_scored_request_is_timed_at_two_sizes_of_the_view`),
/// its median at the 40 ms this wait was before, and a score that comes late leaves the call
/// unscored, with no transition made of it. This is about six times that request, an estimate for slower
/// processors that nothing was measured on.
const HOT_RPC_TIMEOUT: Duration =
    Duration::from_millis(if cfg!(debug_assertions) { 8000 } else { 250 });
const STATUS_PROBE_TIMEOUT: Duration =
    Duration::from_millis(if cfg!(debug_assertions) { 4000 } else { 750 });
const CONSOLIDATION_TIMEOUT: Duration = Duration::from_millis(4500);
const BG_RPC_TIMEOUT: Duration =
    Duration::from_millis(if cfg!(debug_assertions) { 10000 } else { 1500 });
/// Cool-off after a failed hot-path connection attempt so multi-tool turns pay zero latency while
/// `embra-qnmd` is offline or restarting.
const OFFLINE_COOLOFF_MS: u64 = 500;

static GLOBAL_QNM: OnceLock<Arc<QnmClient>> = OnceLock::new();

tokio::task_local! {
    static SCOPED_QNM: Arc<QnmClient>;
    static SCOPED_STANDING: Standing;
}

/// How embraOS-QNM stands on this machine, as the brain goes by it: what the operator switched
/// on, and what embrad made of the service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Standing {
    /// The operator's settings; everything off where they could not be read.
    pub settings: Settings,
    /// Why the settings could not be read, where they could not.
    pub unread: Option<String>,
    /// embrad's record of the service; `None` on a machine without embrad, or where the record
    /// could not be read.
    pub status: Option<Status>,
}

impl Standing {
    /// From the two records at `settings` and `status`. Settings that do not read switch
    /// nothing on: a record of a later release is never half taken.
    pub(crate) fn read(settings: &Path, status: &Path) -> Standing {
        let (settings, unread) = match embra_boot::qnm::read_settings(settings) {
            Ok(settings) => (settings, None),
            Err(why) => (Settings::default(), Some(why)),
        };
        Standing { settings, unread, status: embra_boot::qnm::read_status(status).ok().flatten() }
    }

    /// Whether there is a service to dial: switched on, and started by embrad.
    pub(crate) fn reachable(&self) -> bool {
        self.settings.on && self.status.as_ref().is_some_and(|status| status.state.is_coming())
    }

    /// Whether a learned model is in use, by the service's own word to embrad.
    pub(crate) fn admitted(&self) -> bool {
        self.status.as_ref().is_some_and(Status::admitted)
    }

    /// Whether the service runs and stands by: it answers, and has nothing to work from (a flat
    /// soul, a graph no algebra is built from).
    pub(crate) fn stands_by(&self) -> bool {
        self.said().is_some_and(|said| said.standing == embra_boot::qnm::Standing::Standby)
    }

    /// Whether the service runs and computes: it answered embrad's look, and does not stand by.
    pub(crate) fn works(&self) -> bool {
        self.said().is_some_and(|said| said.standing != embra_boot::qnm::Standing::Standby)
    }

    /// What the service said of itself at embrad's last look, while it is switched on and runs.
    fn said(&self) -> Option<&embra_boot::qnm::Said> {
        let status = self.status.as_ref().filter(|status| self.settings.on && status.state == ServiceState::Running)?;
        status.said.as_ref()
    }

    /// Whether `part` may change a turn: the operator switched the service and the part on, the
    /// service runs and computes, and a learned model is in use. The readout alone needs no
    /// admitted model: it names the generation it was made under.
    pub(crate) fn in_force(&self, part: Part) -> bool {
        self.settings.in_force(part) && if part == Part::Readout { self.works() } else { self.works() && self.admitted() }
    }
}

/// How long a reading of the two records is gone by: the paths that ask are hot (every memory
/// write, every tool call), and embrad follows a change within its tick anyway.
const STANDING_GOOD_FOR: Duration = Duration::from_secs(1);

static STANDING: std::sync::Mutex<Option<(Instant, Standing)>> = std::sync::Mutex::new(None);

/// How embraOS-QNM stands now (a test's own first, then the two records, read at most once a
/// second).
pub(crate) fn standing() -> Standing {
    if let Ok(scoped) = SCOPED_STANDING.try_with(Clone::clone) {
        return scoped;
    }
    // A test's machine is the test's own: it reads no record of the host that runs it.
    if cfg!(test) {
        return Standing { settings: Settings::default(), unread: None, status: None };
    }
    let mut kept = STANDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((read_at, standing)) = kept.as_ref()
        && read_at.elapsed() < STANDING_GOOD_FOR
    {
        return standing.clone();
    }
    let standing = Standing::read(Path::new(embra_boot::qnm::SETTINGS_PATH), Path::new(embra_boot::qnm::STATUS_PATH));
    *kept = Some((Instant::now(), standing.clone()));
    standing
}

/// What the gate decided and what the upkeep wrote since the brain started, whether or not the
/// service is there now: `None` for a brain without a client (`--qnm-addr off`).
pub(crate) fn counters() -> Option<QnmClientCountersSnapshot> {
    SCOPED_QNM.try_with(|client| client.counters_snapshot()).ok().or_else(|| GLOBAL_QNM.get().map(|client| client.counters_snapshot()))
}

/// Forgets the reading that is kept: what `/qnm` just wrote is gone by at once.
pub(crate) fn standing_changed() {
    *STANDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Whether `part` may change a turn now ([`Standing::in_force`]).
pub(crate) fn in_force(part: Part) -> bool {
    standing().in_force(part)
}

/// Whether the service said, since this was last asked, that a stretch of the conversation
/// ended, and the upkeep is in force. What it said is taken either way, and so said once: a
/// stretch that ended while the upkeep was off is not acted on when it is switched on later.
pub(crate) fn epoch_closed() -> bool {
    let Some(client) = current() else {
        return false;
    };
    let closed = client.take_suggest_epoch_close();
    closed && in_force(Part::Upkeep)
}

/// The client of the service, while there is a service to dial (a test's own first): `None`
/// while the operator's setting is off, under `embra.qnm=0`, before a soul is sealed and
/// wherever embrad did not start the service.
pub(crate) fn current() -> Option<Arc<QnmClient>> {
    if let Ok(scoped) = SCOPED_QNM.try_with(Clone::clone) {
        return Some(scoped);
    }
    let client = GLOBAL_QNM.get()?;
    standing().reachable().then(|| client.clone())
}

/// Runs `fut` with a client of the test's own and the standing the test names: what is switched
/// on, and whether a model is admitted.
#[cfg(test)]
pub(crate) async fn with_client_standing<F, T>(client: Arc<QnmClient>, standing: Standing, fut: F) -> T
where
    F: Future<Output = T>,
{
    SCOPED_STANDING.scope(standing, SCOPED_QNM.scope(client, fut)).await
}

/// A standing for a test: the service running, `parts` switched on, and a model admitted or not.
#[cfg(test)]
pub(crate) fn standing_with(parts: &[Part], admitted: bool) -> Standing {
    let mut settings = Settings { on: true, ..Settings::default() };
    for part in parts {
        settings.set(*part, true);
    }
    let said = embra_boot::qnm::Said {
        standing: if admitted { embra_boot::qnm::Standing::Admitted } else { embra_boot::qnm::Standing::Unadmitted },
        reason: None,
        generation: u64::from(admitted),
        ring: 0,
        nodes: 0,
    };
    Standing { settings, unread: None, status: Some(Status::running(said)) }
}

/// Runs `fut` with a client of the test's own, every part switched on and a model admitted: the
/// service as it is at its most.
#[cfg(test)]
pub(crate) async fn with_client<F, T>(client: Arc<QnmClient>, fut: F) -> T
where
    F: Future<Output = T>,
{
    with_client_standing(client, standing_with(&Part::ALL, true), fut).await
}

enum BgItem {
    Deltas(PushWorldDeltasRequest),
    Outcome(OutcomeRecord),
    #[cfg(test)]
    Flush(oneshot::Sender<()>),
}

#[derive(Clone)]
enum TlsSource {
    Trustd(tls::Trust),
    #[cfg(test)]
    Fixed(Arc<tls::ClientTls>),
}

/// Atomic lifetime pre-flight and epoch-hygiene counters exposed in `system_status` and turn logs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct QnmClientCountersSnapshot {
    pub preflight_proceed: u64,
    pub preflight_unadmitted_observe: u64,
    pub preflight_escalate: u64,
    pub preflight_hard_hold: u64,
    pub preflight_prefer_alternative: u64,
    pub preflight_unavailable: u64,
    pub hygiene_promotions: u64,
    pub hygiene_supersedes: u64,
    /// What the service answered that it did not take: its queue was full, or it held the
    /// request to be against its rules.
    pub tellings_refused: u64,
}

#[derive(Default)]
struct QnmClientCounters {
    preflight_proceed: AtomicU64,
    preflight_unadmitted_observe: AtomicU64,
    preflight_escalate: AtomicU64,
    preflight_hard_hold: AtomicU64,
    preflight_prefer_alternative: AtomicU64,
    preflight_unavailable: AtomicU64,
    hygiene_promotions: AtomicU64,
    hygiene_supersedes: AtomicU64,
    tellings_refused: AtomicU64,
}

/// Whether the service took a request and answered that it keeps none of it: the connection
/// is as good as it was, and the request is not sent again. Against its rules, its queue full,
/// or past the size its port decodes.
fn not_taken(status: &tonic::Status) -> bool {
    matches!(status.code(), tonic::Code::InvalidArgument | tonic::Code::ResourceExhausted | tonic::Code::OutOfRange)
}

/// Thread-safe non-blocking client to `embra-qnmd`.
pub(crate) struct QnmClient {
    addr: SocketAddr,
    tls_source: TlsSource,
    cached_tls: Mutex<Option<Arc<tls::ClientTls>>>,
    hot_client: Mutex<Option<QnmServiceClient<Channel>>>,
    started_at: Instant,
    cooloff_until_ms: AtomicU64,
    suggest_epoch_close: AtomicBool,
    counters: QnmClientCounters,
    bg_tx: mpsc::Sender<BgItem>,
}

impl QnmClient {
    /// Creates a `QnmClient` authenticated via `trust` and spawns its background delta/outcome
    /// drainer.
    pub(crate) fn spawn_with_trust(addr: SocketAddr, trust: tls::Trust) -> Arc<Self> {
        Self::build(addr, TlsSource::Trustd(trust))
    }

    /// Creates a `QnmClient` with a pre-built `ClientTls` (used by unit/turn tests).
    #[cfg(test)]
    pub(crate) fn spawn_with_tls(addr: SocketAddr, client_tls: Arc<tls::ClientTls>) -> Arc<Self> {
        Self::build(addr, TlsSource::Fixed(client_tls))
    }

    fn build(addr: SocketAddr, tls_source: TlsSource) -> Arc<Self> {
        let (bg_tx, bg_rx) = mpsc::channel(BG_QUEUE_CAPACITY);
        let client = Arc::new(Self {
            addr,
            tls_source,
            cached_tls: Mutex::new(None),
            hot_client: Mutex::new(None),
            started_at: Instant::now(),
            cooloff_until_ms: AtomicU64::new(0),
            suggest_epoch_close: AtomicBool::new(false),
            counters: QnmClientCounters::default(),
            bg_tx,
        });
        let worker_client = client.clone();
        tokio::spawn(async move {
            worker_client.run_bg_worker(bg_rx).await;
        });
        client
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn in_cooloff(&self) -> bool {
        self.elapsed_ms() < self.cooloff_until_ms.load(Ordering::Relaxed)
    }

    /// After a score or a frame that failed, neither is asked for half a second. The wait ends
    /// by its time, or when a connection for the two is made anew; what goes through in the
    /// background meanwhile does not end it, or a call scored right after a tool's telling
    /// would pay for a connection again at once.
    fn trip_cooloff(&self) {
        self.cooloff_until_ms
            .store(self.elapsed_ms().saturating_add(OFFLINE_COOLOFF_MS), Ordering::Relaxed);
    }

    fn clear_cooloff(&self) {
        self.cooloff_until_ms.store(0, Ordering::Relaxed);
    }

    /// A test's failed score: the wait after it begins, and here it is an hour, so that a test
    /// sees whether something ended it and never whether its time ran out.
    #[cfg(test)]
    pub(crate) fn fail_a_score_for_test(&self) {
        self.cooloff_until_ms.store(self.elapsed_ms().saturating_add(3_600_000), Ordering::Relaxed);
    }

    /// Whether a score would not be asked now, for a test.
    #[cfg(test)]
    pub(crate) fn waits_after_a_failure_for_test(&self) -> bool {
        self.in_cooloff()
    }

    /// Takes and clears any `suggest_epoch_close` signal returned by recent `PushWorldDeltas` calls.
    pub(crate) fn take_suggest_epoch_close(&self) -> bool {
        self.suggest_epoch_close.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn counters_snapshot(&self) -> QnmClientCountersSnapshot {
        QnmClientCountersSnapshot {
            preflight_proceed: self.counters.preflight_proceed.load(Ordering::Relaxed),
            preflight_unadmitted_observe: self
                .counters
                .preflight_unadmitted_observe
                .load(Ordering::Relaxed),
            preflight_escalate: self.counters.preflight_escalate.load(Ordering::Relaxed),
            preflight_hard_hold: self.counters.preflight_hard_hold.load(Ordering::Relaxed),
            preflight_prefer_alternative: self
                .counters
                .preflight_prefer_alternative
                .load(Ordering::Relaxed),
            preflight_unavailable: self.counters.preflight_unavailable.load(Ordering::Relaxed),
            hygiene_promotions: self.counters.hygiene_promotions.load(Ordering::Relaxed),
            hygiene_supersedes: self.counters.hygiene_supersedes.load(Ordering::Relaxed),
            tellings_refused: self.counters.tellings_refused.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn note_preflight_proceed(&self) {
        self.counters
            .preflight_proceed
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_preflight_unadmitted_observe(&self) {
        self.counters
            .preflight_unadmitted_observe
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_preflight_escalate(&self) {
        self.counters
            .preflight_escalate
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_preflight_hard_hold(&self) {
        self.counters
            .preflight_hard_hold
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_preflight_prefer_alternative(&self) {
        self.counters
            .preflight_prefer_alternative
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_preflight_unavailable(&self) {
        self.counters
            .preflight_unavailable
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Enqueues a graph delta burst without awaiting or blocking.
    pub(crate) fn enqueue_deltas(&self, mut nodes: Vec<NodeDelta>, mut edges: Vec<EdgeDelta>) {
        // The service refuses a request whole for one node or link past its bounds
        // (`embra_common::qnm_wire`), and requests are merged on their way: what would not pass
        // is left out here, so that it takes nothing else with it.
        nodes.retain(|node| embra_common::qnm_wire::node_fault(node).is_none());
        edges.retain(|edge| embra_common::qnm_wire::edge_fault(edge).is_none());
        if nodes.is_empty() && edges.is_empty() {
            return;
        }
        let _ = self.bg_tx.try_send(BgItem::Deltas(PushWorldDeltasRequest {
            emitter_service: "embra-brain".to_string(),
            nodes,
            edges,
        }));
    }

    /// Enqueues a closed action outcome for `replay.ring` without awaiting or blocking.
    pub(crate) fn enqueue_outcome(&self, outcome: OutcomeRecord) {
        let _ = self.bg_tx.try_send(BgItem::Outcome(outcome));
    }

    /// Waits for all previously enqueued background deltas and outcomes to be processed.
    #[cfg(test)]
    pub(crate) async fn flush_for_test(&self) {
        let (tx, rx) = oneshot::channel();
        if self.bg_tx.send(BgItem::Flush(tx)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
        }
    }

    async fn resolve_tls(&self, timeout: Duration) -> Option<Arc<tls::ClientTls>> {
        if let Some(existing) = self.cached_tls.lock().await.clone() {
            return Some(existing);
        }
        let built = match &self.tls_source {
            TlsSource::Trustd(trust) => {
                let id = tokio::time::timeout(
                    timeout,
                    tls::own_identity(trust, "embra-brain", CertRole::Client),
                )
                .await
                .ok()?
                .ok()?;
                tls::client_config(&trust.authority().ok()?, Some(&id), tls::ALPN_H2).ok()?
            }
            #[cfg(test)]
            TlsSource::Fixed(cfg) => cfg.clone(),
        };
        *self.cached_tls.lock().await = Some(built.clone());
        Some(built)
    }

    async fn hot_rpc_client(&self) -> Option<QnmServiceClient<Channel>> {
        if self.in_cooloff() {
            return None;
        }
        if let Some(c) = self.hot_client.lock().await.clone() {
            return Some(c);
        }
        let tls_cfg = match self.resolve_tls(HOT_DIAL_TIMEOUT).await {
            Some(c) => c,
            None => {
                self.trip_cooloff();
                return None;
            }
        };
        match tokio::time::timeout(
            HOT_DIAL_TIMEOUT,
            tls::channel_now(tls_cfg, self.addr, tls::QNM_SERVICE),
        )
        .await
        {
            Ok(Ok(ch)) => {
                self.clear_cooloff();
                let client = QnmServiceClient::new(ch)
                    .max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES);
                *self.hot_client.lock().await = Some(client.clone());
                Some(client)
            }
            _ => {
                self.trip_cooloff();
                None
            }
        }
    }

    async fn handle_hot_error(&self, status: &tonic::Status) {
        if status.code() != tonic::Code::FailedPrecondition {
            *self.hot_client.lock().await = None;
            self.trip_cooloff();
        }
    }

    /// Queries foresight KG nodes and structured cognitive telemetry (`QueryCognitiveFrame`),
    /// returning `None` immediately on offline/standby fallback.
    pub(crate) async fn query_cognitive_frame(
        &self,
        req: CognitiveFrameRequest,
    ) -> Option<CognitiveFrameResponse> {
        let mut client = self.hot_rpc_client().await?;
        let mut rpc_req = tonic::Request::new(req);
        rpc_req.set_timeout(HOT_RPC_TIMEOUT);
        match tokio::time::timeout(HOT_RPC_TIMEOUT, client.query_cognitive_frame(rpc_req)).await {
            Ok(Ok(resp)) => Some(resp.into_inner()),
            Ok(Err(status)) => {
                self.handle_hot_error(&status).await;
                None
            }
            Err(_) => {
                *self.hot_client.lock().await = None;
                self.trip_cooloff();
                None
            }
        }
    }

    /// Evaluates counterfactual rollout before mutating/outbound/dynamic tools (`EvaluatePreFlight`),
    /// returning `None` on offline/standby Simplex fallback.
    pub(crate) async fn evaluate_pre_flight(
        &self,
        req: PreFlightRequest,
    ) -> Option<PreFlightResponse> {
        let mut client = self.hot_rpc_client().await?;
        let mut rpc_req = tonic::Request::new(req);
        rpc_req.set_timeout(HOT_RPC_TIMEOUT);
        match tokio::time::timeout(HOT_RPC_TIMEOUT, client.evaluate_pre_flight(rpc_req)).await {
            Ok(Ok(resp)) => Some(resp.into_inner()),
            Ok(Err(status)) => {
                self.handle_hot_error(&status).await;
                None
            }
            Err(_) => {
                *self.hot_client.lock().await = None;
                self.trip_cooloff();
                None
            }
        }
    }

    /// Queries `GetHealthAndInvariants` for `system_status` and epoch-hygiene diagnostics.
    pub(crate) async fn get_health_and_invariants(&self) -> Option<HealthResponse> {
        let tls_cfg = self.resolve_tls(STATUS_PROBE_TIMEOUT).await?;
        let ch = tokio::time::timeout(
            STATUS_PROBE_TIMEOUT,
            tls::channel_now(tls_cfg, self.addr, tls::QNM_SERVICE),
        )
        .await
        .ok()?
        .ok()?;
        let mut client = QnmServiceClient::new(ch).max_decoding_message_size(64 * 1024);
        let mut req = tonic::Request::new(HealthRequest {});
        req.set_timeout(STATUS_PROBE_TIMEOUT);
        tokio::time::timeout(STATUS_PROBE_TIMEOUT, client.get_health_and_invariants(req))
            .await
            .ok()?
            .ok()
            .map(tonic::Response::into_inner)
    }

    /// Triggers bounded shadow-learner gradient consolidation during idle/away windows.
    pub(crate) async fn trigger_consolidation(
        &self,
        max_gradient_steps: u32,
        time_budget_ms: u32,
    ) -> Option<ConsolidationResponse> {
        let tls_cfg = self.resolve_tls(BG_RPC_TIMEOUT).await?;
        let ch = tokio::time::timeout(
            BG_RPC_TIMEOUT,
            tls::channel_now(tls_cfg, self.addr, tls::QNM_SERVICE),
        )
        .await
        .ok()?
        .ok()?;
        let mut client = QnmServiceClient::new(ch).max_decoding_message_size(64 * 1024);
        let mut req = tonic::Request::new(ConsolidationRequest {
            max_gradient_steps,
            time_budget_ms,
        });
        req.set_timeout(CONSOLIDATION_TIMEOUT);
        tokio::time::timeout(CONSOLIDATION_TIMEOUT, client.trigger_consolidation(req))
            .await
            .ok()?
            .ok()
            .map(tonic::Response::into_inner)
    }

    async fn run_bg_worker(self: Arc<Self>, mut rx: mpsc::Receiver<BgItem>) {
        let mut bg_client: Option<QnmServiceClient<Channel>> = None;
        let mut stashed: Option<BgItem> = None;

        loop {
            let item = match stashed.take() {
                Some(pending) => pending,
                None => match rx.recv().await {
                    Some(next) => next,
                    None => break,
                },
            };
            match item {
                #[cfg(test)]
                BgItem::Flush(done) => {
                    let _ = done.send(());
                }
                BgItem::Deltas(mut batch) => {
                    while batch.nodes.len() + batch.edges.len() < 128 {
                        match rx.try_recv() {
                            Ok(BgItem::Deltas(more)) => {
                                batch.nodes.extend(more.nodes);
                                batch.edges.extend(more.edges);
                            }
                            Ok(other) => {
                                stashed = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if let Some(c) = self.ensure_bg_client(&mut bg_client).await {
                        let mut req = tonic::Request::new(batch);
                        req.set_timeout(BG_RPC_TIMEOUT);
                        match tokio::time::timeout(BG_RPC_TIMEOUT, c.push_world_deltas(req)).await {
                            Ok(Ok(resp)) => {
                                if resp.into_inner().suggest_epoch_close {
                                    self.suggest_epoch_close.store(true, Ordering::Release);
                                }
                            }
                            Ok(Err(status)) if status.code() == tonic::Code::FailedPrecondition => {}
                            Ok(Err(status)) if not_taken(&status) => {
                                self.counters.tellings_refused.fetch_add(1, Ordering::Relaxed);
                                tracing::debug!(target: "qnm::client", code = ?status.code(), "the QNM service did not take what it was told");
                            }
                            _ => {
                                bg_client = None;
                            }
                        }
                    }
                }
                BgItem::Outcome(record) => {
                    if let Some(c) = self.ensure_bg_client(&mut bg_client).await {
                        let mut req = tonic::Request::new(record);
                        req.set_timeout(BG_RPC_TIMEOUT);
                        match tokio::time::timeout(BG_RPC_TIMEOUT, c.record_outcome(req)).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(status)) if status.code() == tonic::Code::FailedPrecondition => {}
                            Ok(Err(status)) if not_taken(&status) => {
                                self.counters.tellings_refused.fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {
                                bg_client = None;
                            }
                        }
                    }
                }
            }
        }
    }

    async fn ensure_bg_client<'a>(
        &self,
        slot: &'a mut Option<QnmServiceClient<Channel>>,
    ) -> Option<&'a mut QnmServiceClient<Channel>> {
        if slot.is_none() {
            let tls_cfg = self.resolve_tls(BG_RPC_TIMEOUT).await?;
            if let Ok(Ok(ch)) = tokio::time::timeout(
                BG_RPC_TIMEOUT,
                tls::channel_now(tls_cfg, self.addr, tls::QNM_SERVICE),
            )
            .await
            {
                *slot = Some(QnmServiceClient::new(ch).max_decoding_message_size(64 * 1024));
            }
        }
        slot.as_mut()
    }
}

/// Makes the process's client of the service (called from `main::serve`). It is dialled only
/// while the operator's setting and embrad's record say there is a service ([`current`]).
/// `--qnm-addr off` leaves the brain without a client at all, for a development run.
pub(crate) fn start(addr_flag: Option<&str>) {
    if matches!(addr_flag, Some("off")) {
        info!("qnm: disabled via --qnm-addr off");
        return;
    }
    let addr: SocketAddr = addr_flag.map_or(tls::QNM_ADDRESS, |raw| {
        raw.parse()
            .expect("--qnm-addr must be a loopback address:port or 'off'")
    });
    assert!(
        addr.ip().is_loopback(),
        "--qnm-addr must target loopback, got {addr}"
    );
    let client = QnmClient::spawn_with_trust(addr, tls::Trust::os());
    let _ = GLOBAL_QNM.set(client);
    info!("qnm: loopback mTLS client configured for {addr}");
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Deterministic unit-norm 16-dimensional hashed feature vector for fast sub-microsecond node and
/// candidate-action encoding when a full BGE embedding is unnecessary.
pub(crate) fn compact_text_features(primary: &str, tags: &[String]) -> Vec<f32> {
    let mut vec = [0.0f32; 16];
    for (idx, tok) in primary
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(64)
        .enumerate()
    {
        let digest = Sha256::digest(tok.to_ascii_lowercase().as_bytes());
        let slot = (digest[0] as usize + idx) % 16;
        let sign = if digest[1] & 1 == 0 { 1.0 } else { -1.0 };
        vec[slot] += sign;
    }
    for tag in tags {
        let digest = Sha256::digest(tag.to_ascii_lowercase().as_bytes());
        let slot = (digest[2] as usize) % 16;
        let sign = if digest[3] & 1 == 0 { 1.5 } else { -1.5 };
        vec[slot] += sign;
    }
    let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-6 {
        for v in &mut vec {
            *v /= norm;
        }
    }
    vec.to_vec()
}

fn kg_node_kind(collection: &str) -> Option<&'static str> {
    match collection {
        "memory.entries" => Some("KgEntry"),
        "memory.semantic" => Some("KgSemantic"),
        "memory.procedural" => Some("KgProcedural"),
        "identity.graph" => Some("IdentityAnchor"),
        _ => None,
    }
}

/// Emits a `STRATUM_COGNITIVE` knowledge-graph node mutation (and optional `projected_from` edge).
pub(crate) fn emit_kg_node(
    collection: &str,
    id: &str,
    text_or_label: &str,
    tags: &[String],
    removed: bool,
    source_entry_id: Option<&str>,
) {
    let Some(client) = current() else {
        return;
    };
    let Some(kind) = kg_node_kind(collection) else {
        return;
    };
    let ts_ms = now_ms();
    let node_id = format!("{collection}:{id}");
    let feature_vec = if removed {
        Vec::new()
    } else {
        compact_text_features(text_or_label, tags)
    };
    // The collection, and no word of the memory: its text and its tags go into the figures.
    let attrs = HashMap::from([("collection".to_string(), collection.to_string())]);
    let mut edges = Vec::new();
    if !removed && let Some(entry_id) = source_entry_id.filter(|s| !s.is_empty()) {
        edges.push(EdgeDelta {
            src_id: node_id.clone(),
            dst_id: format!("memory.entries:{entry_id}"),
            relation: "projected_from".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        });
    }
    client.enqueue_deltas(
        vec![NodeDelta {
            node_id,
            stratum: Stratum::Cognitive as i32,
            node_kind: kind.to_string(),
            removed,
            feature_vec,
            attrs,
            timestamp_ms: ts_ms,
        }],
        edges,
    );
}

/// Emits a `STRATUM_COGNITIVE` knowledge-graph edge mutation (e.g., `supersedes`).
pub(crate) fn emit_kg_edge(
    src: (&str, &str),
    relation: &str,
    dst: (&str, &str),
    weight: f32,
    removed: bool,
) {
    let Some(client) = current() else {
        return;
    };
    let ts_ms = now_ms();
    client.enqueue_deltas(
        Vec::new(),
        vec![EdgeDelta {
            src_id: format!("{}:{}", src.0, src.1),
            dst_id: format!("{}:{}", dst.0, dst.1),
            relation: relation.to_string(),
            removed,
            weight,
            timestamp_ms: ts_ms,
        }],
    );
}

/// Emits a `SessionTurn` node and `cites_memory` edges for retrieved knowledge nodes injected into
/// the turn context.
pub(crate) fn emit_session_turn(
    session: &str,
    turn_index: usize,
    query_preview: &str,
    cited_nodes: &[(String, String)],
) {
    let Some(client) = current() else {
        return;
    };
    let ts_ms = now_ms();
    let turn_id = format!("turn:{session}:{turn_index}");
    let node = NodeDelta {
        node_id: turn_id.clone(),
        stratum: Stratum::Cognitive as i32,
        node_kind: "SessionTurn".to_string(),
        removed: false,
        feature_vec: compact_text_features(query_preview, &[]),
        attrs: HashMap::from([
            ("session".to_string(), session.to_string()),
            ("turn_index".to_string(), turn_index.to_string()),
        ]),
        timestamp_ms: ts_ms,
    };
    let edges = cited_nodes
        .iter()
        .map(|(coll, id)| EdgeDelta {
            src_id: turn_id.clone(),
            dst_id: format!("{coll}:{id}"),
            relation: "cites_memory".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        })
        .collect();
    client.enqueue_deltas(vec![node], edges);
}

/// Emits `ToolCall` (+ optional `GuardianCap`) `STRATUM_COGNITIVE` deltas and closes the transition
/// tuple via `RecordOutcome` into `replay.ring`.
#[expect(
    clippy::too_many_arguments,
    reason = "captures complete tool-dispatch telemetry and replay.ring outcome fields at one site"
)]
pub(crate) fn record_tool_outcome(
    session: &str,
    turn_index: usize,
    action_id: &str,
    tool_name: &str,
    guardian_caps: &[String],
    succeeded: bool,
    guardian_blocked: bool,
    elapsed_ms: u64,
    swarm_turn: bool,
    preflight_word: Option<&str>,
) {
    let Some(client) = current() else {
        return;
    };
    let ts_ms = now_ms();
    let turn_id = format!("turn:{session}:{turn_index}");
    let tool_node_id = format!("tool:{session}:{action_id}");

    let mut tool_attrs = HashMap::from([
        ("tool".to_string(), tool_name.to_string()),
        ("succeeded".to_string(), succeeded.to_string()),
        ("blocked".to_string(), guardian_blocked.to_string()),
    ]);
    if let Some(pf) = preflight_word {
        tool_attrs.insert("preflight".to_string(), pf.to_string());
    }

    let mut nodes = vec![NodeDelta {
        node_id: tool_node_id.clone(),
        stratum: Stratum::Cognitive as i32,
        node_kind: "ToolCall".to_string(),
        removed: false,
        feature_vec: compact_text_features(tool_name, guardian_caps),
        attrs: tool_attrs,
        timestamp_ms: ts_ms,
    }];
    let mut edges = vec![EdgeDelta {
        src_id: turn_id,
        dst_id: tool_node_id.clone(),
        relation: "invokes_tool".to_string(),
        removed: false,
        weight: 1.0,
        timestamp_ms: ts_ms,
    }];

    for cap in guardian_caps {
        let cap_id = format!("cap:{cap}");
        nodes.push(NodeDelta {
            node_id: cap_id.clone(),
            stratum: Stratum::Cognitive as i32,
            node_kind: "GuardianCap".to_string(),
            removed: false,
            feature_vec: compact_text_features(cap, &[]),
            attrs: HashMap::from([("cap".to_string(), cap.clone())]),
            timestamp_ms: ts_ms,
        });
        edges.push(EdgeDelta {
            src_id: tool_node_id.clone(),
            dst_id: cap_id,
            relation: "requires_cap".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        });
    }

    client.enqueue_deltas(nodes, edges);
    // The service makes a transition of a call it scored, from the graph and the arena as they
    // were then. Of any other call it is told that it ran (the node above) and no outcome,
    // which it would have nothing to set beside. Nor of a call the gate did not let run: it
    // never ran, and a model that learned from its own refusals would learn to repeat them.
    if guardian_blocked || !preflight_word.is_some_and(|word| word != "unavailable") {
        return;
    }
    client.enqueue_outcome(OutcomeRecord {
        session_id: session.to_string(),
        action_id: action_id.to_string(),
        succeeded,
        guardian_blocked,
        observed_latency_ms: elapsed_ms as f32,
        resource_delta: (elapsed_ms as f32 / 10_000.0).clamp(0.0, 1.0),
        swarm_budget_delta: if swarm_turn { 1.0 } else { 0.0 },
        timestamp_ms: ts_ms,
    });
}

/// Emits a brain-side `STRATUM_COLLECTIVE` `ClearanceGrant` delta when the soul judges a charter.
pub(crate) fn emit_collective_clearance(charter_sha256: &str, verdict: &str, judge: &str) {
    let Some(client) = current() else {
        return;
    };
    let ts_ms = now_ms();
    let short = &charter_sha256[..charter_sha256.len().min(12)];
    let grant_id = format!("swarm:clearance:{short}");
    let charter_id = format!("swarm:charter:{short}");
    let score = match verdict {
        "allow" => 1.0,
        "escalate" => 0.5,
        _ => 0.0,
    };
    client.enqueue_deltas(
        vec![NodeDelta {
            node_id: grant_id.clone(),
            stratum: Stratum::Collective as i32,
            node_kind: "ClearanceGrant".to_string(),
            removed: false,
            feature_vec: vec![score],
            attrs: HashMap::from([
                ("verdict".to_string(), verdict.to_string()),
                ("judge".to_string(), judge.to_string()),
            ]),
            timestamp_ms: ts_ms,
        }],
        vec![EdgeDelta {
            src_id: grant_id,
            dst_id: charter_id,
            relation: "governed_by_charter".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        }],
    );
}

/// Emits a brain-side `STRATUM_COLLECTIVE` `SwarmBudget` delta when a swarm turn consumes hourly
/// budget.
pub(crate) fn emit_collective_budget(epoch_id: &str, used: u32, max: u32) {
    let Some(client) = current() else {
        return;
    };
    let ts_ms = now_ms();
    let ep = if epoch_id.is_empty() { "active" } else { epoch_id };
    let budget_id = format!("swarm:budget:{ep}");
    let charter_id = format!("swarm:charter:{ep}");
    let ratio = if max > 0 {
        (used as f32 / max as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    client.enqueue_deltas(
        vec![NodeDelta {
            node_id: budget_id.clone(),
            stratum: Stratum::Collective as i32,
            node_kind: "SwarmBudget".to_string(),
            removed: false,
            feature_vec: vec![ratio, used as f32],
            attrs: HashMap::from([
                ("used".to_string(), used.to_string()),
                ("bound".to_string(), max.to_string()),
            ]),
            timestamp_ms: ts_ms,
        }],
        vec![EdgeDelta {
            src_id: charter_id,
            dst_id: budget_id,
            relation: "consumes_budget".to_string(),
            removed: false,
            weight: ratio.max(0.1),
            timestamp_ms: ts_ms,
        }],
    );
}

/// Emits a brain-side `STRATUM_COLLECTIVE` `LedgerHead` delta on ledger append/query events.
pub(crate) fn emit_collective_ledger(epoch_id: &str, stand: &str) {
    let Some(client) = current() else {
        return;
    };
    let ts_ms = now_ms();
    let ep = if epoch_id.is_empty() { "active" } else { epoch_id };
    let ledger_id = format!("swarm:ledger:{ep}");
    let charter_id = format!("swarm:charter:{ep}");
    client.enqueue_deltas(
        vec![NodeDelta {
            node_id: ledger_id.clone(),
            stratum: Stratum::Collective as i32,
            node_kind: "LedgerHead".to_string(),
            removed: false,
            feature_vec: compact_text_features(stand, &[]),
            attrs: HashMap::from([("stand".to_string(), stand.to_string())]),
            timestamp_ms: ts_ms,
        }],
        vec![EdgeDelta {
            src_id: charter_id,
            dst_id: ledger_id,
            relation: "commits_ledger".to_string(),
            removed: false,
            weight: 1.0,
            timestamp_ms: ts_ms,
        }],
    );
}

/// Builds a `CandidateAction` descriptor for `EvaluatePreFlight`.
pub(crate) fn build_candidate_action(
    action_id: &str,
    tool_name: &str,
    redacted_input_json: &str,
    mutates_state: bool,
) -> CandidateAction {
    let action_kind = if matches!(tool_name, "swarm_send" | "ledger_append") {
        "swarm_delegate"
    } else {
        "tool_call"
    };
    CandidateAction {
        action_id: action_id.to_string(),
        action_kind: action_kind.to_string(),
        target_name: tool_name.to_string(),
        arg_embedding: compact_text_features(redacted_input_json, &[tool_name.to_string()]),
        touched_node_ids: Vec::new(),
        mutates_state,
    }
}

/// The upkeep of a session's memories (embraOS-QNM, experimental), behind a turn of the
/// operator's own at whose end the QNM service said that a stretch of the conversation ended.
pub(crate) fn spawn_quiescent_epoch_hygiene(
    db: Arc<WardsonDbClient>,
    session_name: String,
    config: SystemConfig,
) {
    let inherited = current();
    tokio::spawn(async move {
        match inherited {
            Some(client) => {
                SCOPED_QNM
                    .scope(client, run_quiescent_epoch_hygiene(&db, &session_name, &config))
                    .await
            }
            None => run_quiescent_epoch_hygiene(&db, &session_name, &config).await,
        };
    });
}

/// What the upkeep wrote to the knowledge graph in one run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Written {
    /// The nodes it made of memories, by their id in `memory.semantic`.
    pub promoted: Vec<String>,
    /// The nodes it marked superseded: the newer node's id, then the older one's.
    pub superseded: Vec<(String, String)>,
}

impl Written {
    /// What the operator is told of a run, or nothing where it wrote nothing. Every node and
    /// link is named, with the two commands that undo them and the switch: the upkeep writes
    /// to the knowledge graph without having been asked in the turn.
    pub(crate) fn notice(&self, session: &str) -> Option<String> {
        if self.promoted.is_empty() && self.superseded.is_empty() {
            return None;
        }
        let nodes: Vec<String> = self.promoted.iter().map(|id| format!("memory.semantic:{id}")).collect();
        let mut said = format!(
            "embraOS-QNM's upkeep (experimental) wrote to the knowledge graph behind the last turn of session '{session}': it made {} of memories that had none ({})",
            if nodes.len() == 1 { "a node".to_string() } else { format!("{} nodes", nodes.len()) },
            nodes.join(", ")
        );
        if !self.superseded.is_empty() {
            let links: Vec<String> = self.superseded.iter().map(|(newer, older)| format!("memory.semantic:{older} by memory.semantic:{newer}")).collect();
            said.push_str(&format!(", and marked {} superseded ({})", if links.len() == 1 { "an older node".to_string() } else { format!("{} older nodes", links.len()) }, links.join(", ")));
        }
        said.push_str(". knowledge_unlink_node removes a node and knowledge_unlink_edge a link; /qnm upkeep off switches the upkeep off.");
        Some(said)
    }
}

/// One run of the upkeep: what it wrote is told to the operator, whatever came of the rest of
/// the run, and handed back.
pub(crate) async fn run_quiescent_epoch_hygiene(
    db: &WardsonDbClient,
    session_name: &str,
    config: &SystemConfig,
) -> Written {
    let mut written = Written::default();
    upkeep(db, session_name, config, &mut written).await;
    if let Some(notice) = written.notice(session_name) {
        crate::proactive::tell_operator(crate::proactive::Notification::new(crate::proactive::Priority::Low, notice));
    }
    written
}

async fn upkeep(db: &WardsonDbClient, session_name: &str, config: &SystemConfig, written: &mut Written) {
    use crate::knowledge::promotion::promote_to_semantic;
    use crate::knowledge::supersession::superseders;
    use crate::knowledge::text::{content_tokens, string_array};
    use crate::knowledge::tools::write_link;
    use crate::knowledge::types::{EdgeType, SemanticCategory};

    let qnm_client = current();
    let (model_gen, epoch_id) = match &qnm_client {
        Some(c) => c
            .get_health_and_invariants()
            .await
            .map_or((0, 0), |h| (h.active_model_generation, h.epoch_id)),
        None => (0, 0),
    };

    let unpromoted_body = serde_json::json!({
        "filter": {
            "session": session_name,
            "promoted_to": serde_json::Value::Null,
        },
        "sort": [{"created_at": "desc"}],
        "limit": 8,
    });
    let Ok(entries) = db.query("memory.entries", &unpromoted_body).await else {
        return;
    };

    let mut newly_promoted: Vec<(String, HashSet<String>, Vec<String>)> = Vec::new();
    for doc in &entries {
        let Some(entry_id) = doc.get("_id").and_then(|v| v.as_str()) else {
            continue;
        };
        // A memory whose node was removed on purpose has none by a decision, which the upkeep
        // does not undo (`knowledge_unlink_node` leaves the mark).
        if doc.get("node_removed_at").is_some_and(|at| !at.is_null()) {
            continue;
        }
        let content = doc
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        // Promote only substantive notes (>= 24 chars), skipping short transient chatter
        if content.len() < 24 {
            continue;
        }
        let tags = string_array(doc, "tags");
        if let Ok(new_id) =
            promote_to_semantic(db, entry_id, SemanticCategory::Observation, config).await
        {
            if let Some(c) = &qnm_client {
                c.counters
                    .hygiene_promotions
                    .fetch_add(1, Ordering::Relaxed);
            }
            info!(
                target: "qnm::epoch",
                session = %session_name,
                generation = model_gen,
                epoch_id,
                entry_id,
                semantic_id = %new_id,
                "quiescent epoch boundary promoted episodic entry"
            );
            written.promoted.push(new_id.clone());
            newly_promoted.push((new_id, content_tokens(content), tags));
        }
    }

    if newly_promoted.is_empty() {
        return;
    }

    // Check whether any newly promoted node clearly supersedes an older live semantic observation
    // from the same session (shared tag + >= 80% token containment of the older note).
    let existing_superseders = superseders(db).await;
    let session_sem_body = serde_json::json!({
        "filter": { "source_session": session_name },
        "sort": [{"created_at": "desc"}],
        "limit": 32,
    });
    let Ok(candidates) = db.query("memory.semantic", &session_sem_body).await else {
        return;
    };

    let new_ids: HashSet<&str> = newly_promoted.iter().map(|(id, _, _)| id.as_str()).collect();
    for (new_id, new_tokens, new_tags) in &newly_promoted {
        if new_tokens.len() < 3 || new_tags.is_empty() {
            continue;
        }
        for old_doc in &candidates {
            let Some(old_id) = old_doc.get("_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if new_ids.contains(old_id)
                || existing_superseders
                    .contains_key(&("memory.semantic".to_string(), old_id.to_string()))
            {
                continue;
            }
            let old_tags = string_array(old_doc, "tags");
            if !old_tags
                .iter()
                .any(|ot| new_tags.iter().any(|nt| nt.eq_ignore_ascii_case(ot)))
            {
                continue;
            }
            let old_content = old_doc
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let old_tokens = content_tokens(old_content);
            if old_tokens.len() < 3 || old_tokens == *new_tokens {
                continue;
            }
            let shared = old_tokens.intersection(new_tokens).count();
            let containment = shared as f64 / old_tokens.len() as f64;
            if containment >= 0.80 && new_tokens.len() >= old_tokens.len() {
                if write_link(
                    db,
                    ("memory.semantic", new_id.as_str()),
                    &EdgeType::Supersedes,
                    ("memory.semantic", old_id),
                    0.90,
                )
                .await
                .is_ok()
                {
                    written.superseded.push((new_id.clone(), old_id.to_string()));
                    if let Some(c) = &qnm_client {
                        c.counters
                            .hygiene_supersedes
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    info!(
                        target: "qnm::epoch",
                        session = %session_name,
                        generation = model_gen,
                        epoch_id,
                        newer = %new_id,
                        older = %old_id,
                        "quiescent epoch boundary linked supersedes edge"
                    );
                }
                break;
            }
        }
    }
}

#[cfg(test)]
mod standing_tests {
    use super::*;

    /// A request the service answered that it does not keep costs the brain no connection
    /// and is counted: one against its rules, one that found its queue full, and one past the
    /// size its port decodes, which the port's own decoder answers. A service that is not
    /// there, or took too long, is something else: its connection is made anew.
    #[test]
    fn a_request_the_service_did_not_keep_is_told_from_a_service_that_is_not_there() {
        for kept_none in [tonic::Status::invalid_argument("a rule"), tonic::Status::resource_exhausted("full"), tonic::Status::out_of_range("too large")] {
            assert!(not_taken(&kept_none), "{kept_none:?}");
        }
        for elsewhere in [tonic::Status::unavailable("gone"), tonic::Status::deadline_exceeded("late"), tonic::Status::internal("a step failed"), tonic::Status::failed_precondition("stands by"), tonic::Status::permission_denied("no")] {
            assert!(!not_taken(&elsewhere), "{elsewhere:?}");
        }
    }
    use embra_boot::qnm::{Said, ServiceState, Standing as SaidStanding};

    fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("embra-brain-qnm-standing-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        (dir.join("settings"), dir.join("qnm-status"))
    }

    fn said(standing: SaidStanding, generation: u64) -> Said {
        Said { standing, reason: None, generation, ring: 0, nodes: 0 }
    }

    /// A part changes a turn only where all of it holds: the operator switched the service on
    /// and the part on, embrad started the service, and (for all but the readout) the service
    /// said that a learned model is in use. Every other state of the service, and the kernel
    /// line's switch, leaves nothing in force and nothing to dial.
    #[test]
    fn a_part_is_in_force_only_switched_on_with_the_service_there_and_a_model_admitted() {
        let every = Settings { on: true, readout: true, foresight: true, gate: true, upkeep: true };
        let with = |settings: Settings, status: Option<Status>| Standing { settings, unread: None, status };
        let in_force = |standing: &Standing| Part::ALL.into_iter().filter(|part| standing.in_force(*part)).collect::<Vec<_>>();

        // Nothing is on anywhere, which is how a machine starts.
        let start = with(Settings::default(), Some(Status::of(ServiceState::Off)));
        assert!(!start.reachable() && in_force(&start).is_empty());

        // Every part switched on, and the service off: nothing.
        let parts_alone = with(Settings { on: false, ..every }, Some(Status::running(said(SaidStanding::Admitted, 4))));
        assert!(!parts_alone.reachable() && in_force(&parts_alone).is_empty(), "the operator's switch wins over a record that lags");

        // The service in each state that is not there.
        for state in [ServiceState::Off, ServiceState::Disabled, ServiceState::Waiting, ServiceState::Halted, ServiceState::Unavailable] {
            let standing = with(every, Some(Status::of(state)));
            assert!(!standing.reachable() && in_force(&standing).is_empty(), "{state:?}");
        }
        let no_record = with(every, None);
        assert!(!no_record.reachable() && in_force(&no_record).is_empty(), "a machine without embrad's record");

        // Started, and it has not answered yet: there is something to dial, and nothing is in force.
        let starting = with(every, Some(Status::of(ServiceState::Starting)));
        assert!(starting.reachable() && !starting.admitted() && !starting.works());
        assert!(in_force(&starting).is_empty());

        // Running and standing by (a flat soul): it computes nothing, and no part is in force.
        let standby = with(every, Some(Status::running(said(SaidStanding::Standby, 0))));
        assert!(standby.reachable() && standby.stands_by() && !standby.works());
        assert!(in_force(&standby).is_empty());

        // Running without an admitted model, or on a new model after its stored ones did not read: the readout alone.
        for standing in [SaidStanding::Unadmitted, SaidStanding::Degraded] {
            let running = with(every, Some(Status::running(said(standing, 0))));
            assert!(running.reachable() && running.works() && !running.admitted() && !running.stands_by(), "{standing:?}");
            assert_eq!(in_force(&running), [Part::Readout], "{standing:?}");
        }

        // An admitted model: each part that is switched on, and no other.
        let admitted = Some(Status::running(said(SaidStanding::Admitted, 2)));
        assert_eq!(in_force(&with(every, admitted.clone())), Part::ALL);
        for part in Part::ALL {
            let mut one = Settings { on: true, ..Settings::default() };
            one.set(part, true);
            assert_eq!(in_force(&with(one, admitted.clone())), [part]);
        }
        assert!(in_force(&with(Settings { on: true, ..Settings::default() }, admitted)).is_empty(), "the service alone changes nothing");
    }

    /// The two records are read as they stand: no settings file is everything off, settings
    /// that do not read switch nothing on and say why, and a record of embrad's that does not
    /// read is no record.
    #[test]
    fn the_standing_is_read_from_the_two_records_and_what_does_not_read_switches_nothing_on() {
        let (settings, status) = scratch("read");
        assert_eq!(Standing::read(&settings, &status), Standing { settings: Settings::default(), unread: None, status: None });

        embra_boot::qnm::write_settings(&settings, &Settings { on: true, gate: true, ..Settings::default() }).unwrap();
        embra_boot::qnm::write_status(&status, &Status::running(said(SaidStanding::Admitted, 5))).unwrap();
        let read = Standing::read(&settings, &status);
        assert!(read.unread.is_none() && read.reachable() && read.admitted() && read.in_force(Part::Gate) && !read.in_force(Part::Readout));

        std::fs::write(&settings, "qnm=on\ngate=on\nsteer=on\n").unwrap();
        let read = Standing::read(&settings, &status);
        assert_eq!(read.settings, Settings::default(), "nothing of a record that does not read is taken");
        assert!(read.unread.as_deref().is_some_and(|why| why.contains("steer=on")), "{:?}", read.unread);
        assert!(!read.reachable() && !read.in_force(Part::Gate));

        embra_boot::qnm::write_settings(&settings, &Settings { on: true, gate: true, ..Settings::default() }).unwrap();
        std::fs::write(&status, "state=dancing\n").unwrap();
        let read = Standing::read(&settings, &status);
        assert!(read.status.is_none() && !read.reachable(), "a record that does not read is no record: {read:?}");
    }
}
