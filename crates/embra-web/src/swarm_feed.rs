//! The one subscription to the swarm service's watch stream
//! (embraOS-Epoch-Swarm, experimental), folded and fanned out to every
//! `/ws/swarm` socket.
//!
//! The service sends a snapshot, then each change. A page that opens
//! later, or one whose socket fell behind, needs the whole state, so the
//! feed keeps it folded (`embra_tools_core::swarm::Feed`, the reducer the
//! page runs too) and sends that first. It lives for the process: it
//! connects again with a backoff, and while the service does not answer
//! it says what the machine says of it (embrad's record: switched off,
//! starting, halted), once for each word. While the record says the swarm
//! is off nothing is dialled: no service is kept then.
//!
//! This feed carries content by design, as the tool feed does: a goal, a
//! charter, the lines of a soul a judgment touched, the first lines of a
//! message. It is cut and made plain where it enters (`swarm_bridge`).

use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use embra_common::proto::swarm as wire;
use embra_common::proto::swarm::swarm_service_client::SwarmServiceClient;
use embra_tools_core::swarm::{Feed, REASON_MAX, SwarmMsg, shown};
use tokio::sync::broadcast;
use tokio_stream::StreamExt;

use crate::activity_feed::{BACKOFF_BASE, FEED_CAPACITY, FIRST_SNAPSHOT_WINDOW, next_backoff};
use crate::swarm_bridge::{Here, frame_to_msg};

/// Where what the page is told of this machine is read: its addresses and
/// its cards (`Here::machine` in the OS).
pub type Reads = fn() -> Here;

#[derive(Clone)]
pub struct SwarmFeed {
    tx: broadcast::Sender<String>,
    /// The state as every page that kept up holds it.
    folded: Arc<RwLock<Feed>>,
    here: Reads,
}

/// The folded state as one message: the snapshot while the service
/// answers, and what the machine says of the service while it does not.
fn whole(feed: &Feed) -> String {
    whole_at(feed, 0)
}

/// [`whole`] with the machine's clock `now_ms`, as a page that connects is
/// sent it: the folded state's own clock is the time of its last change,
/// and a page counts its spans (how long a draft runs, how long a member
/// was not heard) from the clock it is sent, so one sent a quiet feed's
/// last change counted short by the quiet. Never earlier than the state's.
fn whole_at(feed: &Feed, now_ms: u64) -> String {
    let msg = if feed.live {
        let mut state = feed.state.clone();
        state.now_ms = state.now_ms.max(now_ms);
        SwarmMsg::Snapshot(Box::new(state))
    } else {
        SwarmMsg::Offline { service: feed.service.clone(), reason: feed.reason.clone() }
    };
    serde_json::to_string(&msg).unwrap_or_else(|_| r#"{"t":"offline","service":"","reason":""}"#.to_string())
}

/// This machine's clock, in milliseconds since the Unix epoch.
fn wall_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// What the machine says of the swarm service: embrad's record of it. A
/// machine without the record says nothing.
pub fn machine_says(status: &Path) -> SwarmMsg {
    match embra_boot::swarm::read_status(status) {
        Ok(Some(status)) => SwarmMsg::Offline { service: status.state.as_str().to_string(), reason: shown(status.reason.as_deref().unwrap_or_default(), REASON_MAX).text },
        Ok(None) | Err(_) => SwarmMsg::Offline { service: String::new(), reason: String::new() },
    }
}

/// Whether the record says that no service is kept: its operator has the
/// swarm switched off, or the kernel line does.
fn switched_off(says: &SwarmMsg) -> bool {
    matches!(says, SwarmMsg::Offline { service, .. } if matches!(service.as_str(), "off" | "disabled"))
}

/// Where the swarm service answers, and what the web console shows it: its
/// loopback address, dialled over TLS under the service's own name, and
/// the web console's own client certificate, which it asks of a caller.
#[derive(Clone)]
pub struct SwarmdAt {
    pub addr: std::net::SocketAddr,
    pub tls: Arc<embra_common::tls::ClientTls>,
}

impl SwarmFeed {
    /// Start the subscription task against the swarm service and hand
    /// out the fan-out.
    pub fn spawn(swarmd: SwarmdAt, status: Arc<Path>) -> Self {
        let feed = Self::new(Here::machine);
        let runner = feed.clone();
        tokio::spawn(async move { runner.run_forever(swarmd, status).await });
        feed
    }

    pub fn new(here: Reads) -> Self {
        let (tx, _idle) = broadcast::channel(FEED_CAPACITY);
        Self { tx, folded: Arc::new(RwLock::new(Feed::default())), here }
    }

    /// The first message for a new socket and the receiver for the rest.
    /// The receiver is taken before the state is read, so nothing
    /// published between the two is missed; what is in both is dropped by
    /// the page, which takes no change that is no newer than its state.
    pub fn subscribe(&self) -> (String, broadcast::Receiver<String>) {
        let rx = self.tx.subscribe();
        (self.whole(), rx)
    }

    /// Where the swarm stands on this instance, for the status answer: a
    /// page of the console's has no swarm feed of its own. None while the
    /// swarm service does not answer.
    pub fn standing(&self) -> Option<embra_tools_core::swarm_page::Standing> {
        let folded = self.folded.read().unwrap_or_else(PoisonError::into_inner);
        folded.live.then(|| embra_tools_core::swarm_page::Standing::of(&folded.state))
    }

    /// Why the swarm service cannot store what it is handed, for its pill.
    /// None while it stores, and while it does not answer.
    pub fn store_fault(&self) -> Option<String> {
        let folded = self.folded.read().unwrap_or_else(PoisonError::into_inner);
        (folded.live && !folded.state.this.store_fault.text.is_empty()).then(|| folded.state.this.store_fault.text.clone())
    }

    /// The whole state as one message: what a new socket is sent first,
    /// and a socket that fell behind again.
    pub fn whole(&self) -> String {
        whole_at(&self.folded.read().unwrap_or_else(PoisonError::into_inner), wall_ms())
    }

    /// Fold one message and send it on, when it changed anything. The
    /// fold and the send are one step: a socket that subscribes sees a
    /// change in its first message or after it, never neither. A snapshot
    /// goes out as the folded state, which is held to the feed's bounds.
    pub fn publish(&self, msg: SwarmMsg) {
        let snapshot = matches!(msg, SwarmMsg::Snapshot(_));
        let own = if snapshot { None } else { serde_json::to_string(&msg).ok() };
        let mut folded = self.folded.write().unwrap_or_else(PoisonError::into_inner);
        if !folded.apply(msg) {
            return;
        }
        if let Some(json) = if snapshot { Some(whole(&folded)) } else { own } {
            let _ = self.tx.send(json);
        }
    }

    async fn run_forever(self, swarmd: SwarmdAt, status: Arc<Path>) {
        let mut wait = BACKOFF_BASE;
        loop {
            wait = self.step(&swarmd, &status, wait).await;
            tokio::time::sleep(wait).await;
        }
    }

    /// One look at the service, and how long to wait before the next;
    /// `waited` is how long was waited before this one. While the
    /// machine's record says the swarm is off there is no service to
    /// dial: the record is read again after the shortest wait, so that a
    /// page follows the switch within a second. Otherwise one connection
    /// is run to its end, and what the machine says then is said: after
    /// one that delivered a snapshot the next comes soon, after one that
    /// did not the wait doubles.
    async fn step(&self, swarmd: &SwarmdAt, status: &Path, waited: Duration) -> Duration {
        let says = machine_says(status);
        if switched_off(&says) {
            self.publish(says);
            return BACKOFF_BASE;
        }
        let delivered = self.run_once(swarmd).await;
        self.publish(machine_says(status));
        if delivered { BACKOFF_BASE } else { next_backoff(waited) }
    }

    /// One connection, until its stream ends. `true` when it delivered a
    /// snapshot.
    async fn run_once(&self, swarmd: &SwarmdAt) -> bool {
        let channel = embra_common::tls::channel(swarmd.tls.clone(), swarmd.addr, embra_boot::swarm::SERVICE_NAME, None);
        // The limit the brain's client of the same service takes: a
        // snapshot holds the charter with its members' certificates and
        // the first bytes of the newest entries.
        let mut client = SwarmServiceClient::new(channel).max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES);
        let frames = match client.watch(wire::WatchRequest {}).await {
            Ok(response) => response.into_inner(),
            Err(e) => {
                tracing::debug!(error = %e, "swarm feed: watch not open");
                return false;
            }
        };
        // The error is only logged, so it travels as text.
        self.consume(frames.map(|item| item.map_err(|e| e.to_string())), FIRST_SNAPSHOT_WINDOW).await
    }

    /// The frame loop of one connection. `true` when it delivered a
    /// snapshot. A connection that has delivered none by the end of
    /// `window` returns `false`, as the activity feed's does: the caller
    /// backs off and connects again instead of waiting on a stream that
    /// says nothing a page can be shown. The deadline is checked while
    /// waiting for a frame and again after each one.
    async fn consume<S>(&self, mut frames: S, window: Duration) -> bool
    where
        S: tokio_stream::Stream<Item = Result<wire::WatchFrame, String>> + Unpin,
    {
        let deadline = tokio::time::Instant::now() + window;
        let mut delivered = false;
        loop {
            let next = if delivered {
                frames.next().await
            } else {
                match tokio::time::timeout_at(deadline, frames.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        tracing::warn!("swarm feed: no snapshot within {window:?}; reconnecting");
                        return false;
                    }
                }
            };
            let Some(item) = next else { break };
            let frame = match item {
                Ok(frame) => frame,
                Err(e) => {
                    tracing::warn!(error = %e, "swarm feed ended");
                    break;
                }
            };
            if let Some(msg) = frame_to_msg(frame, &self.here) {
                if !delivered && matches!(msg, SwarmMsg::Snapshot(_)) {
                    delivered = true;
                    tracing::info!("swarm feed connected");
                }
                self.publish(msg);
            }
            if !delivered && tokio::time::Instant::now() >= deadline {
                tracing::warn!("swarm feed: no snapshot within {window:?}; reconnecting");
                return false;
            }
        }
        delivered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm_bridge::tests::running;
    use embra_boot::swarm::{ServiceState, Status, write_status};
    use serde_json::Value;
    use tokio_stream::wrappers::ReceiverStream;

    fn no_leases() -> Here {
        Here::default()
    }

    fn one_lease() -> Here {
        Here { leases: vec![embra_boot::net_lease::parse("interface=eth0\nip=192.0.2.5\nmask=24\nmetric=102\nsource=static\n").unwrap()], ..Here::default() }
    }

    /// A page that connects is sent the machine's clock now, not the time
    /// of the feed's last change: it counts a span from that clock, and a
    /// draft that began before a quiet minute read as begun a moment ago.
    /// A clock behind the state's own is not taken.
    #[test]
    fn a_page_that_connects_is_sent_the_machines_clock_now() {
        let mut feed = Feed::default();
        feed.apply(embra_tools_core::swarm::SwarmMsg::Snapshot(Box::new(embra_tools_core::swarm::Snapshot { seq: 1, now_ms: 1_800_000_000_000, ..Default::default() })));
        assert!(feed.live);
        let now = |at: u64| json(&whole_at(&feed, at))["now_ms"].as_u64();
        assert_eq!(now(1_800_000_060_000), Some(1_800_000_060_000), "the machine's clock now");
        assert_eq!(now(1_799_999_000_000), Some(1_800_000_000_000), "never earlier than the state's");
        assert_eq!(json(&whole(&feed))["now_ms"].as_u64(), Some(1_800_000_000_000), "what is published keeps the service's own");
        assert!(wall_ms() > 1_700_000_000_000);
    }

    /// A message without its clock: a page that connects is sent the
    /// machine's time now (`a_page_that_connects_is_sent_the_machines_clock_now`).
    fn without_clock(mut value: Value) -> Value {
        value.as_object_mut().expect("an object").remove("now_ms");
        value
    }

    fn json(text: &str) -> Value {
        serde_json::from_str(text).expect("the feed's JSON")
    }

    fn snapshot_frame(seq: u64) -> wire::WatchFrame {
        wire::WatchFrame { frame: Some(wire::watch_frame::Frame::Snapshot(wire::Snapshot { seq, ..running() })) }
    }

    fn can_frame(seq: u64, word: &str) -> wire::WatchFrame {
        let change = wire::watch_event::Change::Can(wire::CanList { can: vec![word.to_string()] });
        wire::WatchFrame { frame: Some(wire::watch_frame::Frame::Event(wire::WatchEvent { seq, at_ms: 1, change: Some(change) })) }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-web-swarm-feed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("swarm-status")
    }

    /// A new socket is sent the whole state first: what the machine says
    /// of the service while nothing answered, then the folded snapshot,
    /// with every change that came after it in it. The same message is
    /// what a socket that fell behind is sent again.
    #[tokio::test]
    async fn a_new_socket_is_sent_the_folded_state_first() {
        let feed = SwarmFeed::new(one_lease);
        let (first, mut early) = feed.subscribe();
        assert_eq!(json(&first), serde_json::json!({"t": "offline", "service": "", "reason": ""}), "nothing yet");

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        for frame in [snapshot_frame(41), can_frame(42, "resume"), can_frame(42, "again"), can_frame(43, "void")] {
            tx.send(Ok(frame)).await.unwrap();
        }
        drop(tx);
        assert!(feed.consume(ReceiverStream::new(rx), Duration::from_secs(60)).await, "it delivered a snapshot");

        // The socket that was there: the snapshot, then each change once; the one no newer than the state is dropped.
        let sent: Vec<Value> = std::iter::from_fn(|| early.try_recv().ok()).map(|text| json(&text)).collect();
        assert_eq!(sent.iter().map(|msg| msg["t"].as_str().unwrap()).collect::<Vec<_>>(), ["snapshot", "can", "can"]);
        assert_eq!((sent[0]["seq"].as_u64(), sent[1]["can"][0].as_str(), sent[2]["can"][0].as_str()), (Some(41), Some("resume"), Some("void")));
        assert_eq!(sent[0]["this"]["address"], "192.0.2.5", "this machine's address is its lease's");

        // A socket that opens now, and one that fell behind: the state with both changes in it.
        let before = wall_ms();
        let (first, _late) = feed.subscribe();
        let first = json(&first);
        assert!(first["now_ms"].as_u64().unwrap() >= before, "a socket that opens is sent the machine's clock now");
        assert_eq!((first["t"].as_str(), first["seq"].as_u64(), first["can"].clone()), (Some("snapshot"), Some(43), serde_json::json!(["void"])));
        assert_eq!(without_clock(json(&feed.whole())), without_clock(first.clone()), "the same state, with the machine's clock now");
        assert_eq!(first["members"].as_array().unwrap().len(), 3);
        // And the status answer is told where the swarm stands here: the console's page has no feed of its own.
        use embra_tools_core::swarm::{Phase, Role};
        assert_eq!(feed.standing(), Some(embra_tools_core::swarm_page::Standing { phase: Phase::Running, role: Role::Leader, epoch: "3f9a1c2e77b0".into(), paused_here: false }));
        feed.publish(SwarmMsg::Offline { service: "starting".into(), reason: String::new() });
        assert_eq!(feed.standing(), None, "nothing is said of a service that does not answer");
        assert_eq!(SwarmFeed::new(one_lease).standing(), None);
    }

    /// A snapshot goes out as the folded state, which is held to the
    /// feed's bounds whatever the service sent: a page is never sent more
    /// than a page keeps.
    #[tokio::test]
    async fn a_snapshot_goes_out_held_to_the_feeds_bounds() {
        use embra_tools_core::swarm::{PEERS_MAX, WIRE_ROWS_MAX};
        let feed = SwarmFeed::new(no_leases);
        let (_first, mut rx) = feed.subscribe();
        let mut large = running();
        large.peers = (0..300u32).map(|n| wire::FoundPeer { id: n.to_be_bytes().to_vec(), name: format!("peer{n}"), seen_ms: u64::from(n), ..Default::default() }).collect();
        large.wire = (1..=500u64)
            .map(|seq| wire::WireEntry { at: Some(wire::EntryRef { author: 1, seq }), kind: "finding".into(), bytes: 3, preview: b"one".to_vec(), work: true, ..Default::default() })
            .collect();
        let (tx, frames) = tokio::sync::mpsc::channel(1);
        tx.send(Ok(wire::WatchFrame { frame: Some(wire::watch_frame::Frame::Snapshot(large)) })).await.unwrap();
        drop(tx);
        assert!(feed.consume(ReceiverStream::new(frames), Duration::from_secs(60)).await);
        let sent = json(&rx.try_recv().expect("the snapshot"));
        assert_eq!((sent["peers"].as_array().unwrap().len(), sent["wire"].as_array().unwrap().len(), sent["wire_dropped"].as_u64()), (PEERS_MAX, WIRE_ROWS_MAX, Some(7 + 300)));
        assert_eq!(sent["wire"][WIRE_ROWS_MAX - 1]["id"], "1.500", "the newest entries stay");
        assert_eq!(without_clock(json(&feed.whole())), without_clock(sent), "and a socket that opens later is sent the same, with the machine's clock now");
    }

    /// While the service does not answer the page is told what the
    /// machine says of it, once for each word: switched off, starting,
    /// halted with the reason. When it answers again the snapshot
    /// replaces all of it.
    #[tokio::test]
    async fn an_absent_service_is_said_once_with_what_the_machine_says_of_it() {
        let status = scratch("says");
        let feed = SwarmFeed::new(no_leases);
        let (_first, mut rx) = feed.subscribe();
        let mut said = |feed: &SwarmFeed| {
            feed.publish(machine_says(&status));
            std::iter::from_fn(|| rx.try_recv().ok()).map(|text| json(&text)).collect::<Vec<_>>()
        };

        // No record (a host run): nothing is known, and nothing new is said.
        assert!(said(&feed).is_empty());
        write_status(&status, &Status::of(ServiceState::Off)).unwrap();
        assert_eq!(said(&feed), [serde_json::json!({"t": "offline", "service": "off", "reason": ""})]);
        assert!(said(&feed).is_empty(), "said once");
        assert!(switched_off(&machine_says(&status)));
        write_status(&status, &Status::of(ServiceState::Disabled)).unwrap();
        assert!(switched_off(&machine_says(&status)));
        write_status(&status, &Status::of(ServiceState::Starting)).unwrap();
        assert_eq!(said(&feed)[0]["service"], "starting");
        assert!(!switched_off(&machine_says(&status)), "a service that is coming up is dialled");
        write_status(&status, &Status::because(ServiceState::Halted, "it ended three times before it answered")).unwrap();
        assert_eq!(said(&feed), [serde_json::json!({"t": "offline", "service": "halted", "reason": "it ended three times before it answered"})]);
        assert_eq!(json(&feed.whole())["service"], "halted", "a new socket is told at once");

        // It answers: the state. It ends: what the machine says then.
        write_status(&status, &Status::of(ServiceState::Running)).unwrap();
        let (tx, frames) = tokio::sync::mpsc::channel(8);
        tx.send(Ok(snapshot_frame(7))).await.unwrap();
        tx.send(Err("the service ended the stream".to_string())).await.unwrap();
        assert!(feed.consume(ReceiverStream::new(frames), Duration::from_secs(60)).await);
        let after = said(&feed);
        assert_eq!(after.iter().map(|msg| msg["t"].as_str().unwrap()).collect::<Vec<_>>(), ["snapshot", "offline"]);
        assert_eq!(after[1]["service"], "running");
        // And a record that does not read says nothing rather than something wrong.
        std::fs::write(&status, "state=sideways\n").unwrap();
        assert_eq!(machine_says(&status), SwarmMsg::Offline { service: String::new(), reason: String::new() });
        let _ = std::fs::remove_dir_all(status.parent().unwrap());
    }

    /// The swarm service as a watcher meets it: `watch` sends what the
    /// test queued and ends, and counts how often it was asked.
    #[derive(Clone, Default)]
    struct Watched {
        asked: Arc<std::sync::atomic::AtomicUsize>,
        frames: Arc<std::sync::Mutex<Vec<wire::WatchFrame>>>,
    }

    #[tonic::async_trait]
    impl wire::swarm_service_server::SwarmService for Watched {
        type AttachStream = ReceiverStream<Result<wire::BrainDown, tonic::Status>>;
        type WatchStream = ReceiverStream<Result<wire::WatchFrame, tonic::Status>>;

        async fn watch(&self, _request: tonic::Request<wire::WatchRequest>) -> Result<tonic::Response<Self::WatchStream>, tonic::Status> {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let frames: Vec<wire::WatchFrame> = self.frames.lock().unwrap().clone();
            let (tx, rx) = tokio::sync::mpsc::channel(frames.len().max(1));
            for frame in frames {
                tx.send(Ok(frame)).await.expect("room for every frame");
            }
            Ok(tonic::Response::new(ReceiverStream::new(rx)))
        }

        async fn attach(&self, _request: tonic::Request<tonic::Streaming<wire::BrainUp>>) -> Result<tonic::Response<Self::AttachStream>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn send(&self, _request: tonic::Request<wire::SendRequest>) -> Result<tonic::Response<wire::SendReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn control(&self, _request: tonic::Request<wire::ControlRequest>) -> Result<tonic::Response<wire::ControlReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn ledger(&self, _request: tonic::Request<wire::LedgerAsk>) -> Result<tonic::Response<wire::LedgerAnswer>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn read(&self, _request: tonic::Request<wire::ReadRequest>) -> Result<tonic::Response<wire::ReadReply>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn status(&self, _request: tonic::Request<wire::StatusRequest>) -> Result<tonic::Response<wire::Snapshot>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn health_check(&self, _request: tonic::Request<embra_common::HealthCheckRequest>) -> Result<tonic::Response<embra_common::HealthCheckResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }
    }

    /// The feed against the service's own port: while the machine's
    /// record says the swarm is off nothing is dialled, and the page is
    /// told so; a service that is said to be coming and does not answer
    /// yet is waited for longer each time; one that answers is folded,
    /// and when its stream ends the page is told what the machine says
    /// then.
    #[tokio::test]
    async fn the_feed_dials_nothing_while_the_swarm_is_off_and_follows_the_service_when_it_is_on() {
        let status = scratch("step");
        let served = Watched::default();
        *served.frames.lock().unwrap() = vec![snapshot_frame(41), can_frame(42, "resume")];
        // Over TLS under a CA of the test's own, the web console showing its
        // own certificate, as the swarm service's loopback asks of it.
        let ca = embra_common::tls::test_support::TestCa::new();
        let tls = embra_common::tls::client_config(&ca.authority(), Some(&ca.service("embra-web", embra_common::tls::test_support::Usage::Client)), embra_common::tls::ALPN_H2).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = SwarmdAt { addr: listener.local_addr().unwrap(), tls: tls.clone() };
        let connections = embra_common::tls::serving(listener, &ca.authority(), &ca.service("embra-swarmd", embra_common::tls::test_support::Usage::Server), embra_common::tls::Callers::OneOfOrNone(vec!["embra-brain".into(), "embra-web".into()])).unwrap();
        let service = wire::swarm_service_server::SwarmServiceServer::new(served.clone());
        let server = tokio::spawn(tonic::transport::Server::builder().add_service(service).serve_with_incoming(connections));
        // A port nothing listens on: taken once, and given back.
        let nobody = {
            let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            SwarmdAt { addr: taken.local_addr().unwrap(), tls }
        };
        let asked = || served.asked.load(std::sync::atomic::Ordering::SeqCst);
        let feed = SwarmFeed::new(one_lease);
        let (_first, mut rx) = feed.subscribe();
        let mut sent = || std::iter::from_fn(|| rx.try_recv().ok()).map(|text| json(&text)).collect::<Vec<_>>();
        let step = |addr: SwarmdAt, waited: Duration| {
            let (feed, status) = (feed.clone(), status.clone());
            async move { tokio::time::timeout(Duration::from_secs(120), feed.step(&addr, &status, waited)).await.expect("one look ends") }
        };

        // Off, and off by the kernel line: the service's port is there, and it is not asked.
        for (state, word) in [(ServiceState::Off, "off"), (ServiceState::Disabled, "disabled")] {
            write_status(&status, &Status::of(state)).unwrap();
            for _ in 0..3 {
                assert_eq!(step(addr.clone(), Duration::from_secs(8)).await, BACKOFF_BASE, "the record is read again soon");
            }
            assert_eq!(asked(), 0, "{word}: nothing is dialled");
            assert_eq!(sent(), [serde_json::json!({"t": "offline", "service": word, "reason": ""})], "said once");
        }

        // Switched on, and the service is not up yet: each look that fails is followed by a longer wait.
        write_status(&status, &Status::of(ServiceState::Starting)).unwrap();
        assert_eq!(step(nobody.clone(), Duration::from_secs(1)).await, Duration::from_secs(2));
        assert_eq!(step(nobody.clone(), Duration::from_secs(8)).await, crate::activity_feed::BACKOFF_MAX);
        assert_eq!(sent(), [serde_json::json!({"t": "offline", "service": "starting", "reason": ""})]);

        // It answers: its snapshot and its change, then its stream ends.
        write_status(&status, &Status::of(ServiceState::Running)).unwrap();
        assert_eq!(step(addr.clone(), Duration::from_secs(8)).await, BACKOFF_BASE, "after a run that delivered, the next look comes soon");
        assert_eq!(asked(), 1);
        let got = sent();
        assert_eq!(got.iter().map(|msg| msg["t"].as_str().unwrap()).collect::<Vec<_>>(), ["snapshot", "can", "offline"]);
        assert_eq!((got[0]["seq"].as_u64(), got[0]["this"]["address"].as_str(), got[1]["can"][0].as_str(), got[2]["service"].as_str()), (Some(41), Some("192.0.2.5"), Some("resume"), Some("running")));
        // And a machine without the record (a run on a host) dials: nothing says the swarm is off.
        std::fs::remove_file(&status).unwrap();
        step(addr.clone(), Duration::from_secs(1)).await;
        assert_eq!(asked(), 2);
        server.abort();
        let _ = std::fs::remove_dir_all(status.parent().unwrap());
    }

    /// A connection that delivers no snapshot within the window is a
    /// failed run: the caller backs off and connects again. Changes
    /// without a snapshot before them are no state, and are folded into
    /// none.
    #[tokio::test]
    async fn a_connection_with_no_decodable_snapshot_in_the_window_is_a_failed_run() {
        let feed = SwarmFeed::new(no_leases);
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<wire::WatchFrame, String>>(8);
        let chatter = tokio::spawn(async move {
            let mut seq = 0;
            loop {
                seq += 1;
                let frame = if seq % 2 == 0 { can_frame(seq, "void") } else { wire::WatchFrame { frame: None } };
                if tx.send(Ok(frame)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let started = std::time::Instant::now();
        let delivered = feed.consume(ReceiverStream::new(rx), Duration::from_millis(80)).await;
        chatter.abort();
        assert!(!delivered, "a run with no snapshot is a failed run");
        assert!(started.elapsed() < Duration::from_secs(5), "it ended at the window, not with the stream");
        assert_eq!(json(&feed.whole())["t"], "offline", "changes without a snapshot are no state");

        // A stream that says nothing at all ends at the window too.
        let (silent, rx) = tokio::sync::mpsc::channel::<Result<wire::WatchFrame, String>>(1);
        assert!(!feed.consume(ReceiverStream::new(rx), Duration::from_millis(40)).await);
        drop(silent);
        // And one that never pauses between frames, none of them a
        // snapshot: the window is looked at after each frame as well, so
        // a stream that is always ready does not outrun it. This one has
        // more frames than any machine reads in the window, and counts
        // the ones that were taken: the run ends long before the stream.
        const FRAMES: u64 = 50_000_000;
        let taken = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let count = taken.clone();
        let ready = futures_util::stream::iter((0..FRAMES).map(move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(wire::WatchFrame { frame: None })
        }));
        assert!(!feed.consume(ready, Duration::from_millis(40)).await);
        let taken = taken.load(std::sync::atomic::Ordering::Relaxed);
        assert!(taken > 0 && taken < FRAMES, "it ended at the window, after {taken} of {FRAMES} frames");

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.send(Ok(snapshot_frame(3))).await.unwrap();
        drop(tx);
        assert!(feed.consume(ReceiverStream::new(rx), Duration::from_millis(80)).await);
    }
}
