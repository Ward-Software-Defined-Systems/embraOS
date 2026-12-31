//! The brain's link to the swarm service, and the loop that keeps it.
//!
//! The swarm service (`embra-swarmd`) listens on loopback while the swarm
//! is switched on, and while mDNS is, when it refuses the swarm's calls
//! with one sentence. The brain is its client: it holds one stream to it for
//! as long as the service answers (`Attach`), on which it says what it is
//! and what it does, and is told where the swarm stands and what arrived
//! for it. Without that stream the instance is away to its peers.
//!
//! The loop reads embrad's record of the service first and dials only a
//! service that is coming or running; on a machine without embrad it dials
//! the address it was given. What the service says goes into the hub
//! (`Hub::told`); when the stream ends, everything it said is gone with it
//! (`Hub::down`) and the loop dials again. A brain whose soul is not sealed
//! has nothing to say to a swarm, and dials nobody.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use embra_common::proto::swarm as wire;
use embra_common::proto::swarm::swarm_service_client::SwarmServiceClient;
use tokio::sync::mpsc;
use tonic::transport::Channel;
use tracing::{info, warn};

use super::hub::{Hub, Link};
use super::known;
use super::view::Asked;

/// How long one dial of the service may take.
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one question to the service may take: an entry is written and
/// synced before it is answered.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);
/// What the brain queues for the service on its stream at most.
const UP_QUEUE: usize = 256;

/// The link over gRPC.
pub(crate) struct GrpcLink {
    client: SwarmServiceClient<Channel>,
    up: mpsc::Sender<wire::BrainUp>,
}

fn said(status: tonic::Status) -> String {
    format!("the swarm service does not answer ({})", status.message())
}

#[async_trait::async_trait]
impl Link for GrpcLink {
    async fn send(&self, request: wire::SendRequest) -> Result<wire::SendReply, String> {
        let mut request = tonic::Request::new(request);
        request.set_timeout(ASK_TIMEOUT);
        self.client.clone().send(request).await.map(tonic::Response::into_inner).map_err(said)
    }

    async fn control(&self, request: wire::ControlRequest) -> Result<wire::ControlReply, String> {
        let mut request = tonic::Request::new(request);
        request.set_timeout(ASK_TIMEOUT);
        self.client.clone().control(request).await.map(tonic::Response::into_inner).map_err(said)
    }

    async fn read(&self, request: wire::ReadRequest) -> Result<wire::ReadReply, String> {
        let mut request = tonic::Request::new(request);
        request.set_timeout(ASK_TIMEOUT);
        self.client.clone().read(request).await.map(tonic::Response::into_inner).map_err(said)
    }

    async fn ledger(&self, ask: wire::LedgerAsk) -> Result<wire::LedgerAnswer, String> {
        let mut request = tonic::Request::new(ask);
        request.set_timeout(ASK_TIMEOUT);
        self.client.clone().ledger(request).await.map(tonic::Response::into_inner).map_err(said)
    }

    fn tell(&self, up: wire::BrainUp) -> bool {
        self.up.try_send(up).is_ok()
    }
}

/// What this instance says of itself to the swarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Me {
    /// Its name as a charter can hold it (`swarm::instance_name`).
    pub instance: String,
    /// Its soul's seal: 32 bytes.
    pub soul_sha256: Vec<u8>,
}

/// Asks who this instance is now: `None` while its soul is not sealed.
pub(crate) type WhoAmI = Arc<dyn Fn() -> futures::future::BoxFuture<'static, Option<Me>> + Send + Sync>;

/// Where the loop reads and dials. The machine's is [`Env::in_force`]; a
/// test names its own.
#[derive(Clone)]
pub(crate) struct Env {
    /// The service's loopback address, which a client dials over TLS under
    /// the service's own name.
    pub addr: std::net::SocketAddr,
    /// Where the brain asks the trust service for its own client
    /// certificate, which the service's loopback asks of it.
    pub trust: embra_common::tls::Trust,
    /// embrad's record of the service.
    pub status: PathBuf,
    /// The machines this instance was paired with, on STATE.
    pub known: PathBuf,
    /// How long the loop rests between two looks.
    pub rest: Duration,
    pub me: WhoAmI,
}

impl Env {
    pub(crate) fn in_force(addr: Option<&str>, me: WhoAmI) -> Self {
        Env {
            addr: addr.map_or(embra_boot::swarm::LOOPBACK, |addr| addr.parse().expect("--swarmd-addr is an address and a port")),
            trust: embra_common::tls::Trust::os(),
            status: PathBuf::from(embra_boot::swarm::STATUS_PATH),
            known: PathBuf::from(embra_boot::swarm::KNOWN_PATH),
            rest: Duration::from_secs(2),
            me,
        }
    }
}

/// What the brain says of itself, with the epoch its open session goes on
/// in (`Hub::open`): the first six bytes of its id.
fn hello(env: &Env, me: &Me, open: Option<&str>) -> wire::BrainUp {
    let known = match known::read(&env.known) {
        Ok(list) => list,
        Err(why) => {
            warn!("swarm: the machines this instance was paired with are not read ({why}): a pairing code is asked again");
            Vec::new()
        }
    };
    wire::BrainUp {
        up: Some(wire::brain_up::Up::Hello(wire::BrainHello {
            instance: me.instance.clone(),
            soul_sha256: me.soul_sha256.clone(),
            release: env!("CARGO_PKG_VERSION").to_string(),
            known: known::for_the_service(&known),
            epoch_open: open.and_then(|id| hex::decode(id).ok()).filter(|bytes| bytes.len() == 6).unwrap_or_default(),
        })),
    }
}

/// What the loop says of the brain on its stream, when it changed.
fn report(hub: &Hub) -> wire::BrainReport {
    let (used, _) = hub.turns(std::time::Instant::now());
    // A brain whose swarm turns' model calls failed, two in a row, says it
    // is away though it is attached, until a call completes: the members
    // find it unable (`Hub::call_ended`). A turn that runs is no answer.
    let state = if hub.not_answering() {
        wire::BrainState::Away
    } else if hub.in_turn() {
        wire::BrainState::Turn
    } else {
        wire::BrainState::Idle
    };
    wire::BrainReport { state: state as i32, paused: hub.paused_here(), turns_this_hour: used, forming_since_ms: hub.forming().unwrap_or(0) }
}

/// The brain's own client configuration for the swarm service's loopback:
/// the certificate the trust service mints for the brain's token.
async fn own_tls(trust: &embra_common::tls::Trust) -> Result<Arc<embra_common::tls::ClientTls>, embra_common::tls::TlsError> {
    let identity = embra_common::tls::own_identity(trust, "embra-brain", embra_common::proto::trust::CertRole::Client).await?;
    embra_common::tls::client_config(&trust.authority()?, Some(&identity), embra_common::tls::ALPN_H2)
}

/// One stream to the service, from its dial to its end. `Ok`: it was up
/// and ended; `Err`: it never came up, and why.
async fn stream(hub: &Arc<Hub>, env: &Env, me: &Me, tls: Arc<embra_common::tls::ClientTls>) -> Result<(), String> {
    let dialled = embra_common::tls::channel_now(tls, env.addr, embra_boot::swarm::SERVICE_NAME);
    let channel = tokio::time::timeout(DIAL_TIMEOUT, dialled).await.map_err(|_| "it does not answer".to_string())?.map_err(|e| format!("{e}"))?;
    let client = SwarmServiceClient::new(channel).max_decoding_message_size(embra_common::GRPC_MAX_MESSAGE_BYTES);
    let (up, up_rx) = mpsc::channel(UP_QUEUE);
    // The greeting is the stream's first message.
    let mut listed = hub.known_changed();
    let mut named = hub.open();
    up.try_send(hello(env, me, named.as_deref())).map_err(|_| "the stream took no greeting".to_string())?;
    let mut down = client.clone().attach(tokio_stream::wrappers::ReceiverStream::new(up_rx)).await.map_err(said)?.into_inner();
    let link = Arc::new(GrpcLink { client, up: up.clone() });
    hub.up(link.clone());
    let mut reported: Option<wire::BrainReport> = None;
    let mut me = me.clone();
    loop {
        // Registered before the looks below, so that a stir between a look
        // and the wait wakes this: a turn that began or ended in that
        // moment was otherwise told to the service at the loop's next
        // wake, the rest's seconds later.
        let stirred = hub.stirred();
        tokio::pin!(stirred);
        stirred.as_mut().enable();
        // What the brain does, said when it changed.
        let now = report(hub);
        if reported.as_ref() != Some(&now) {
            if !link.tell(wire::BrainUp { up: Some(wire::brain_up::Up::Report(now)) }) {
                return Ok(());
            }
            reported = Some(now);
        }
        // The epoch the brain's open session goes on in, said again when it changed.
        let open = hub.open();
        if open != named {
            if !link.tell(hello(env, &me, open.as_deref())) {
                return Ok(());
            }
            named = open;
        }
        // The machines this instance was paired with, handed over again
        // when its operator changed the list.
        let list = hub.known_changed();
        if list != listed {
            if !link.tell(hello(env, &me, named.as_deref())) {
                return Ok(());
            }
            listed = list;
        }
        tokio::select! {
            message = down.message() => match message {
                Ok(Some(message)) => match hub.told(message) {
                    Some(Asked::Keep(machine)) => match known::keep(&env.known, &machine) {
                        // The service is handed the list again: the machine is known from now on.
                        Ok(true) => {
                            info!("swarm: {} is kept as a machine this instance was paired with", machine.name);
                            link.tell(hello(env, &me, named.as_deref()));
                        }
                        Ok(false) => {}
                        Err(why) => warn!("swarm: the machine that was paired is not kept ({why}): a pairing code is asked of it again"),
                    },
                    // The soul is asked by whoever runs the brain's own turns.
                    Some(Asked::Judge(before)) => hub.judge(before),
                    None => {}
                },
                Ok(None) => return Ok(()),
                Err(status) => {
                    warn!("swarm: the stream to the swarm service ended ({})", status.message());
                    return Ok(());
                }
            },
            // The brain's state moved: looked at again above.
            () = &mut stirred => {}
            // Who this instance is may have changed: a soul that was sealed again, a new name.
            () = tokio::time::sleep(env.rest) => {
                match (env.me)().await {
                    Some(now) if now != me => {
                        me = now;
                        link.tell(hello(env, &me, named.as_deref()));
                    }
                    Some(_) => {}
                    // No sealed soul any more: this instance says nothing to a swarm.
                    None => return Ok(()),
                }
                // embrad switched the service off: the stream ends with it, and is not waited for.
                if embra_boot::swarm::read_status(&env.status).ok().flatten().is_some_and(|status| !status.state.is_coming()) {
                    return Ok(());
                }
            }
        }
    }
}

/// Keeps the brain's stream to the service for as long as the brain runs.
pub(crate) async fn keep(hub: Arc<Hub>, env: Env) {
    // The first failed dial of a run of them is said, and the recovery once.
    let mut failing = false;
    // The brain's own client certificate, asked once and kept.
    let mut tls: Option<Arc<embra_common::tls::ClientTls>> = None;
    loop {
        let status = match embra_boot::swarm::read_status(&env.status) {
            Ok(status) => status,
            Err(why) => Some(embra_boot::swarm::Status::because(embra_boot::swarm::ServiceState::Unavailable, why)),
        };
        let coming = status.as_ref().is_none_or(|status| status.state.is_coming());
        hub.set_status(status);
        if coming && let Some(me) = (env.me)().await {
            if tls.is_none() {
                tls = own_tls(&env.trust).await.inspect_err(|why| warn!("swarm: the brain has no certificate for the swarm service ({why}); it is asked again")).ok();
            }
            let streamed = match &tls {
                Some(tls) => stream(&hub, &env, &me, tls.clone()).await,
                None => Err("the brain has no certificate for it".to_string()),
            };
            match streamed {
                Ok(()) => {
                    if failing {
                        info!("swarm: the swarm service answers again");
                    }
                    failing = false;
                    hub.down();
                    info!("swarm: the stream to the swarm service is down; it is dialled again");
                }
                Err(why) => {
                    if !failing {
                        warn!("swarm: the swarm service at {} is not reached ({why}); it is dialled again every {} s", env.addr, env.rest.as_secs());
                    }
                    failing = true;
                    hub.down();
                }
            }
        } else {
            failing = false;
        }
        tokio::time::sleep(env.rest).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::view::test_support::running;
    use crate::swarm::{Off, Place, Role, Standing};
    use embra_boot::swarm::{ServiceState, Status};
    use std::sync::Mutex;
    use wire::swarm_service_server::{SwarmService, SwarmServiceServer};

    /// A stand-in for the swarm service on a loopback port: it keeps what
    /// the brain says on its stream, sends what the test hands it, and
    /// answers the three questions.
    #[derive(Default)]
    struct Service {
        said: Mutex<Vec<wire::BrainUp>>,
        /// The sender of the stream that is up, for the test to speak on.
        down: Mutex<Option<mpsc::Sender<Result<wire::BrainDown, tonic::Status>>>>,
        attached: tokio::sync::Notify,
    }

    /// The stand-in as tonic serves it: the test keeps the other handle.
    struct Served(Arc<Service>);

    #[tonic::async_trait]
    impl SwarmService for Served {
        type AttachStream = tokio_stream::wrappers::ReceiverStream<Result<wire::BrainDown, tonic::Status>>;
        type WatchStream = tokio_stream::wrappers::ReceiverStream<Result<wire::WatchFrame, tonic::Status>>;

        async fn attach(&self, request: tonic::Request<tonic::Streaming<wire::BrainUp>>) -> Result<tonic::Response<Self::AttachStream>, tonic::Status> {
            let mut up = request.into_inner();
            let (down, rx) = mpsc::channel(64);
            *self.0.down.lock().unwrap() = Some(down);
            let service = self.0.clone();
            tokio::spawn(async move {
                while let Ok(Some(message)) = up.message().await {
                    service.said.lock().unwrap().push(message);
                    service.attached.notify_waiters();
                }
            });
            Ok(tonic::Response::new(tokio_stream::wrappers::ReceiverStream::new(rx)))
        }

        async fn send(&self, request: tonic::Request<wire::SendRequest>) -> Result<tonic::Response<wire::SendReply>, tonic::Status> {
            let request = request.into_inner();
            Ok(tonic::Response::new(wire::SendReply { at: Some(wire::EntryRef { author: 1, seq: request.payload.len() as u64 }), refused: String::new(), waits: String::new() }))
        }

        async fn control(&self, _request: tonic::Request<wire::ControlRequest>) -> Result<tonic::Response<wire::ControlReply>, tonic::Status> {
            Ok(tonic::Response::new(wire::ControlReply { ok: true, message: "This instance takes an invitation for the next five minutes.".into(), at: None, waits: String::new() }))
        }

        async fn ledger(&self, _request: tonic::Request<wire::LedgerAsk>) -> Result<tonic::Response<wire::LedgerAnswer>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn read(&self, request: tonic::Request<wire::ReadRequest>) -> Result<tonic::Response<wire::ReadReply>, tonic::Status> {
            Ok(tonic::Response::new(wire::ReadReply { entries: Vec::new(), head: request.into_inner().to_seq }))
        }

        async fn status(&self, _request: tonic::Request<wire::StatusRequest>) -> Result<tonic::Response<wire::Snapshot>, tonic::Status> {
            Ok(tonic::Response::new(wire::Snapshot::default()))
        }

        async fn watch(&self, _request: tonic::Request<wire::WatchRequest>) -> Result<tonic::Response<Self::WatchStream>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }

        async fn health_check(&self, _request: tonic::Request<embra_common::HealthCheckRequest>) -> Result<tonic::Response<embra_common::HealthCheckResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in this stand-in"))
        }
    }

    impl Service {
        async fn tell(&self, down: wire::brain_down::Down) {
            let sender = self.down.lock().unwrap().clone().expect("the brain's stream is up");
            sender.send(Ok(wire::BrainDown { down: Some(down) })).await.expect("the brain listens");
        }

        fn hellos(&self) -> Vec<wire::BrainHello> {
            self.said.lock().unwrap().iter().filter_map(|up| match &up.up {
                Some(wire::brain_up::Up::Hello(hello)) => Some(hello.clone()),
                _ => None,
            }).collect()
        }

        fn reports(&self) -> Vec<wire::BrainReport> {
            self.said.lock().unwrap().iter().filter_map(|up| match &up.up {
                Some(wire::brain_up::Up::Report(report)) => Some(*report),
                _ => None,
            }).collect()
        }
    }

    /// Waits until `seen` holds, looking again whenever the standing moves
    /// or the stand-in heard something; the bound is the test's own end.
    async fn until(hub: &Hub, service: &Service, what: &str, seen: impl Fn() -> bool) {
        let mut standing = hub.subscribe();
        let wait = async {
            loop {
                let heard = service.attached.notified();
                tokio::pin!(heard);
                heard.as_mut().enable();
                if seen() {
                    return;
                }
                tokio::select! {
                    _ = standing.changed() => {}
                    () = &mut heard => {}
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait).await.unwrap_or_else(|_| panic!("{what}"));
    }

    /// The loop end to end against a stand-in on a loopback port: it dials
    /// nobody while embrad says the service is off or while the soul is
    /// not sealed; it greets a service that runs with this instance's
    /// name, its soul's seal and the machines it knows; the hub's standing
    /// follows what the service then says; a machine that was paired is
    /// kept on STATE and the service is greeted again with it; the brain's
    /// own state is reported when it changes; the epoch the brain's open
    /// session goes on in is named, and named again when it changes; and
    /// when the stream breaks the standing is off until it is up again,
    /// greeted anew.
    #[tokio::test]
    async fn the_loop_keeps_the_brains_stream_to_the_service_and_says_hello_again_after_it_broke() {
        let dir = std::env::temp_dir().join(format!("embra-brain-swarm-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let status_path = dir.join("swarm-status");
        // The brain's certificate from a trust service of the test's, for the
        // token written here; the stand-in serves over TLS under its CA and
        // takes the brain.
        let token = "0123456789abcdef0123456789abcdef";
        let trust = embra_common::tls::test_support::StandInTrust::start(embra_common::tls::test_support::TestCa::new(), &dir, &[("embra-brain", token)]).await;
        std::fs::write(dir.join("embra-brain.token"), format!("{token}\n")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = embra_common::tls::serving(listener, &trust.ca.authority(), &trust.ca.service("embra-swarmd", embra_common::tls::test_support::Usage::Server), embra_common::tls::Callers::OneOfOrNone(vec!["embra-brain".into(), "embra-web".into()])).unwrap();
        let service = Arc::new(Service::default());
        let server = tokio::spawn(tonic::transport::Server::builder().add_service(SwarmServiceServer::new(Served(service.clone()))).serve_with_incoming(connections));

        let sealed = Arc::new(Mutex::new(None::<Me>));
        let who = sealed.clone();
        let env = Env {
            addr,
            trust: trust.trust(&dir),
            status: status_path.clone(),
            known: dir.join("state/swarm/known"),
            rest: Duration::from_millis(20),
            me: Arc::new(move || {
                let me = who.lock().unwrap().clone();
                Box::pin(async move { me })
            }),
        };
        let hub = Hub::new();
        let kept = tokio::spawn(keep(hub.clone(), env.clone()));

        // embrad says off: nobody is dialled, whoever this instance is.
        embra_boot::swarm::write_status(&status_path, &Status::of(ServiceState::Off)).unwrap();
        *sealed.lock().unwrap() = Some(Me { instance: "boreas".into(), soul_sha256: vec![7; 32] });
        until(&hub, &service, "the standing says switched off", || hub.standing() == Standing::Off(Off::Switched)).await;
        assert!(service.hellos().is_empty());

        // The service runs, and this instance has no sealed soul: still nobody.
        *sealed.lock().unwrap() = None;
        embra_boot::swarm::write_status(&status_path, &Status::of(ServiceState::Running)).unwrap();
        until(&hub, &service, "the standing says the service is not attached", || matches!(hub.standing(), Standing::Off(Off::Away(_)))).await;
        assert!(service.hellos().is_empty(), "no greeting before a soul is sealed");

        // Sealed: the service is greeted, and the standing follows what it says.
        *sealed.lock().unwrap() = Some(Me { instance: "boreas".into(), soul_sha256: vec![7; 32] });
        until(&hub, &service, "the service is greeted", || !service.hellos().is_empty() && service.down.lock().unwrap().is_some()).await;
        let hello = service.hellos()[0].clone();
        assert_eq!((hello.instance.as_str(), hello.soul_sha256.as_slice(), hello.release.as_str(), hello.known.len()), ("boreas", &[7u8; 32][..], env!("CARGO_PKG_VERSION"), 0));
        service.tell(wire::brain_down::Down::Snapshot(wire::Snapshot { seq: 1, phase: wire::Phase::Idle as i32, ..Default::default() })).await;
        until(&hub, &service, "the standing is idle", || hub.standing() == Standing::Idle).await;
        service.tell(wire::brain_down::Down::Snapshot(running(1))).await;
        until(&hub, &service, "the standing is running", || hub.standing() == Standing::Running(Place { epoch: "3f9a1c2e77b0".into(), role: Role::Member })).await;

        // The three questions reach the service through the hub's link.
        let link = hub.link().expect("the link is up");
        assert_eq!(link.send(wire::SendRequest { kind: "finding".into(), payload: b"12345".to_vec(), ..Default::default() }).await.unwrap().at, Some(wire::EntryRef { author: 1, seq: 5 }));
        assert!(link.control(wire::ControlRequest { control: Some(wire::control_request::Control::Open(true)) }).await.unwrap().ok);
        assert_eq!(link.read(wire::ReadRequest { author: 0, from_seq: 1, to_seq: 9, max_bytes: 0 }).await.unwrap().head, 9);

        // The brain's own state is said when it changes.
        until(&hub, &service, "the first report", || !service.reports().is_empty()).await;
        assert_eq!(service.reports()[0], wire::BrainReport { state: wire::BrainState::Idle as i32, paused: false, turns_this_hour: 0, forming_since_ms: 0 });
        // An epoch formed here is said from its kickoff until it is handed over.
        assert!(hub.kick_off(crate::swarm::hub::Kickoff { name: "survey".into(), goal: "Map the three archives.".into(), bound: 12 }, 1_784_505_600_000));
        until(&hub, &service, "the forming is reported", || service.reports().last().is_some_and(|report| report.forming_since_ms == 1_784_505_600_000)).await;
        hub.formed();
        until(&hub, &service, "its end is reported", || service.reports().last().is_some_and(|report| report.forming_since_ms == 0)).await;
        hub.set_paused_here(true);
        until(&hub, &service, "the pause is reported", || service.reports().last().is_some_and(|report| report.paused)).await;
        hub.set_in_turn(true);
        until(&hub, &service, "the turn is reported", || service.reports().last().is_some_and(|report| report.state == wire::BrainState::Turn as i32)).await;
        hub.set_in_turn(false);
        hub.set_paused_here(false);

        // A machine is paired: kept on STATE, and the service is greeted again with it.
        service.tell(wire::brain_down::Down::Event(wire::WatchEvent { seq: 99, at_ms: 0, change: Some(wire::watch_event::Change::Paired(wire::PairedMachine { id: vec![9; 32], name: "atlas".into(), ca_certificate: vec![1, 2, 3] })) })).await;
        until(&hub, &service, "the service is greeted with the machine it now knows", || service.hellos().last().is_some_and(|hello| hello.known.len() == 1)).await;
        assert_eq!(service.hellos().last().unwrap().known, [wire::KnownMachine { name: "atlas".into(), ca_certificate: vec![1, 2, 3] }]);
        assert_eq!(known::read(&env.known).unwrap().len(), 1);
        // Its operator takes one off the list: the service is greeted without it.
        known::keep(&env.known, &wire::PairedMachine { id: vec![5; 32], name: "cirrus".into(), ca_certificate: vec![5] }).unwrap();
        known::forget(&env.known, "cirrus").unwrap();
        let greeted = service.hellos().len();
        hub.known_moved();
        until(&hub, &service, "the service is greeted with the list as it is now", || service.hellos().len() > greeted).await;
        assert_eq!(service.hellos().last().unwrap().known, [wire::KnownMachine { name: "atlas".into(), ca_certificate: vec![1, 2, 3] }]);

        // The soul is sealed again: the service is told who this instance is now.
        *sealed.lock().unwrap() = Some(Me { instance: "boreas".into(), soul_sha256: vec![8; 32] });
        until(&hub, &service, "the new seal is said", || service.hellos().last().is_some_and(|hello| hello.soul_sha256 == vec![8; 32])).await;

        // The epoch the brain's open session goes on in: named in the greeting, said again when it changes.
        assert!(service.hellos().iter().all(|hello| hello.epoch_open.is_empty()), "no open session of an epoch yet");
        hub.set_open(Some("3f9a1c2e77b0".into()));
        until(&hub, &service, "the open epoch is named", || service.hellos().last().is_some_and(|hello| hello.epoch_open == [0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0])).await;
        assert_eq!(service.hellos().last().unwrap().soul_sha256, vec![8; 32], "with who this instance is");
        hub.set_open(None);
        until(&hub, &service, "no epoch is named once none is open", || service.hellos().last().is_some_and(|hello| hello.epoch_open.is_empty())).await;

        // The stream breaks: off until it is up again, and greeted anew with what is known.
        let before = service.hellos().len();
        *service.down.lock().unwrap() = None;
        until(&hub, &service, "the standing is off without the stream", || matches!(hub.standing(), Standing::Off(Off::Away(_)))).await;
        until(&hub, &service, "the service is greeted anew", || service.hellos().len() > before && service.down.lock().unwrap().is_some()).await;
        assert_eq!(service.hellos().last().unwrap().known.len(), 1, "what was paired is known after the break too");
        service.tell(wire::brain_down::Down::Snapshot(running(1))).await;
        until(&hub, &service, "the standing is running again", || hub.standing().running().is_some()).await;

        // embrad switches the service off: the stream is let go without waiting for it to end.
        embra_boot::swarm::write_status(&status_path, &Status::of(ServiceState::Off)).unwrap();
        until(&hub, &service, "the standing says switched off", || hub.standing() == Standing::Off(Off::Switched)).await;

        // The brain asked for its client certificate once, with its token, and
        // kept it across the break.
        let asked = trust.asked();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!((asked[0].service.as_str(), asked[0].role, asked[0].token.as_deref()), ("embra-brain", embra_common::proto::trust::CertRole::Client, Some(token)));
        kept.abort();
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A record of embrad's that does not read is no service to dial: the
    /// standing says why.
    /// A brain whose swarm turns' model calls failed, two in a row, says it
    /// is away though it is attached, a turn that runs included, until a
    /// call completes (the swarm tracker's #60).
    #[test]
    fn a_brain_whose_calls_failed_twice_in_a_row_says_it_is_away() {
        let hub = Hub::new();
        assert_eq!(report(&hub).state, wire::BrainState::Idle as i32);
        hub.call_ended(true);
        hub.call_ended(true);
        assert_eq!(report(&hub).state, wire::BrainState::Away as i32, "attached, and it does not answer");
        hub.set_in_turn(true);
        assert_eq!(report(&hub).state, wire::BrainState::Away as i32, "a turn that runs is no answer");
        hub.call_ended(false);
        assert_eq!(report(&hub).state, wire::BrainState::Turn as i32, "a call completed");
    }

    /// The stream's loop registers at the hub before it looks at what the
    /// brain does and at which session is open, as the hub's other waiters
    /// do (`Hub::wait`, the runner's loop): a stir between a look and the
    /// wait wakes it. It looked first and registered after, and what moved
    /// in between was told to the service when the loop next woke.
    #[test]
    fn the_streams_loop_registers_at_the_hub_before_it_looks() {
        let source = include_str!("link.rs");
        let body = &source[source.find("async fn stream(").expect("the stream")..];
        let body = &body[body.find("    loop {").expect("its loop")..];
        let registered = body.find("stirred.as_mut().enable();").expect("it registers");
        let looks = [body.find("let now = report(hub);").expect("what the brain does"), body.find("let open = hub.open();").expect("the open session")];
        assert!(looks.iter().all(|look| registered < *look), "registered at {registered}, looked at {looks:?}");
        assert!(body[..body.find("\n}\n").expect("the function's end")].contains("() = &mut stirred => {}"), "and waits on what it registered");
    }

    #[tokio::test]
    async fn a_record_that_does_not_read_is_no_service_to_dial() {
        let dir = std::env::temp_dir().join(format!("embra-brain-swarm-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("swarm-status"), "state=flying\n").unwrap();
        let dialled = Arc::new(Mutex::new(0u32));
        let count = dialled.clone();
        let env = Env {
            addr: "127.0.0.1:9".parse().unwrap(),
            trust: embra_common::tls::Trust::os(),
            status: dir.join("swarm-status"),
            known: dir.join("known"),
            rest: Duration::from_millis(10),
            me: Arc::new(move || {
                *count.lock().unwrap() += 1;
                Box::pin(async { Some(Me { instance: "boreas".into(), soul_sha256: vec![7; 32] }) })
            }),
        };
        let hub = Hub::new();
        let kept = tokio::spawn(keep(hub.clone(), env));
        let mut standing = hub.subscribe();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !matches!(&*standing.borrow_and_update(), Standing::Off(Off::Away(why)) if why == "state=flying: not a state this release knows") {
                standing.changed().await.unwrap();
            }
        })
        .await
        .expect("the standing says why");
        assert_eq!(*dialled.lock().unwrap(), 0, "nobody is asked who this instance is, and nobody is dialled");
        // The machine's: the contract's loopback address unless the brain is
        // told another, and the trust service where embrad writes it.
        let me: WhoAmI = Arc::new(|| Box::pin(async { None }));
        let os = Env::in_force(None, me.clone());
        assert_eq!((os.addr, os.trust.ca), (embra_boot::swarm::LOOPBACK, std::path::PathBuf::from(embra_common::tls::CA_PATH)));
        assert_eq!(Env::in_force(Some("127.0.0.5:7"), me).addr.to_string(), "127.0.0.5:7");
        kept.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
