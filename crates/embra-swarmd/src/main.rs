//! embra-swarmd — the swarm service (experimental).
//!
//! The one program of the OS that talks to other embraOS instances: on the
//! bus, a multicast group on every card, and on links, TLS between two
//! machines. embrad keeps it while the operator switched the swarm on, and
//! while mDNS is on (`mdns`), for which it then answers alone, under an id
//! of its own. The protocol is `embra-swarm`, which does no
//! I/O; this program is the shell around it.

mod bus;
mod config;
mod driver;
mod epoch_log;
mod ledger;
mod link;
mod mdns;
mod qnm;
mod service;
mod store;
mod tls;
mod trust;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use embra_swarm::proto::swarm_service_server::SwarmServiceServer;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tonic::transport::Server;
use tracing::info;

use crate::config::Config;
use crate::driver::{LeafFrom, Sources};

/// The default log filter: this crate and every other at INFO. `RUST_LOG`
/// overrides it when it parses. embrad sets it for no child, and a bare
/// subscriber would then write errors alone.
fn log_filter() -> tracing_subscriber::EnvFilter {
    std::env::var("RUST_LOG").ok().and_then(|spec| tracing_subscriber::EnvFilter::try_new(spec).ok()).unwrap_or_else(|| tracing_subscriber::EnvFilter::new("info"))
}

/// The socket links are taken on. Bound to `::`, one socket takes both
/// families on one port, an IPv4 caller as `::ffff:a.b.c.d`, whatever the
/// kernel's default for such a socket is; where the kernel has no IPv6,
/// the same port on `0.0.0.0`.
fn links_listener(bind: IpAddr, port: u16) -> std::io::Result<TcpListener> {
    bound_or_on_ipv4(bind, port, |address| {
        let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
        if address.is_ipv6() {
            socket.set_only_v6(false)?;
        }
        socket.set_reuse_address(true)?;
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        TcpListener::from_std(socket.into())
    })
}

/// `listen` on `bind`, or, when `bind` is `::` and the kernel has no IPv6,
/// on `0.0.0.0`.
fn bound_or_on_ipv4<T>(bind: IpAddr, port: u16, listen: impl Fn(SocketAddr) -> std::io::Result<T>) -> std::io::Result<T> {
    match listen(SocketAddr::new(bind, port)) {
        Err(e) if bind.is_ipv6() && bind.is_unspecified() && e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
            tracing::warn!("this kernel has no IPv6: links are taken on IPv4 alone");
            listen(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
        }
        taken => taken,
    }
}

/// The loopback gRPC's connections, each over TLS and naming its caller
/// (`embra_common::tls::serving`).
type Loopback = tokio_stream::wrappers::ReceiverStream<std::io::Result<embra_common::tls::Accepted>>;

/// Runs the service on these two: links on the socket, the loopback gRPC on
/// its connections.
async fn serve(config: Config, links: TcpListener, grpc: Loopback, leaf: LeafFrom, mdns: watch::Receiver<Option<mdns::sockets::Says>>, written: oneshot::Sender<()>) -> anyhow::Result<()> {
    let inputs = mpsc::channel(1024);
    // The ledger's keeper, where embrad runs a ledger database beside this
    // service: it asks the database on loopback, under the machine's CA.
    let ledger = config.ledger.clone().map(|at| {
        let port = at.replication_port;
        ledger::spawn(ledger::HttpDb::new(std::path::PathBuf::from(embra_common::tls::CA_PATH), at), port, inputs.0.clone(), driver::Input::Ledger)
    });
    serve_with(config, links, grpc, leaf, mdns, written, inputs, ledger).await
}

/// [`serve`], with the service's inputs and its ledger's keeper as given.
#[expect(clippy::too_many_arguments, reason = "the service's parts, each made by its caller: the tests give a ledger's keeper of their own")]
async fn serve_with(
    config: Config,
    links: TcpListener,
    grpc: Loopback,
    leaf: LeafFrom,
    mdns: watch::Receiver<Option<mdns::sockets::Says>>,
    written: oneshot::Sender<()>,
    inputs: (mpsc::Sender<driver::Input>, mpsc::Receiver<driver::Input>),
    ledger: Option<mpsc::UnboundedSender<ledger::Cmd>>,
) -> anyhow::Result<()> {
    let service = service::Service::new(inputs.0.clone(), mdns);
    tokio::spawn(async move {
        if let Err(e) = Server::builder().add_service(SwarmServiceServer::new(service)).serve_with_incoming(grpc).await {
            tracing::error!(error = %e, "the loopback service ended");
        }
    });
    driver::run(Sources { config, links, leaf, inputs, written, ledger }).await
}

/// The service with the swarm off: its loopback gRPC alone, for mDNS's
/// word in its health. No link is taken, no bus is joined, nothing is
/// stored and no certificate for the links is asked for.
async fn serve_mdns_alone(grpc: Loopback, mdns: watch::Receiver<Option<mdns::sockets::Says>>) -> anyhow::Result<()> {
    Server::builder().add_service(SwarmServiceServer::new(service::Service::mdns_alone(mdns))).serve_with_incoming(grpc).await?;
    Ok(())
}

/// How long the service's end waits for its store to write what it was
/// handed. embrad ends the service with SIGTERM and SIGKILL five seconds
/// after (`STOP_GRACE`); the responder's goodbye is waited for beside it.
const STORE_WRITTEN_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// The end of the service, once its work ended or was dropped: the
/// responder's records taken back, and what the store was handed written
/// (`driver::spawn_store`). A settled mark the store had not written yet
/// would be lost, and an epoch that was over would run again at the next
/// start. Each wait has its bound.
async fn wind_down<R>(stop: watch::Sender<bool>, responder: Option<tokio::task::JoinHandle<R>>, store_written: oneshot::Receiver<()>, within: std::time::Duration) {
    let _ = stop.send(true);
    let responder = async {
        if let Some(responder) = responder {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), responder).await;
        }
    };
    let store = async {
        if tokio::time::timeout(within, store_written).await.is_err() {
            tracing::warn!("the swarm's store was still writing when the service ended");
        }
    };
    tokio::join!(responder, store);
}

/// The service as its flags say: the swarm's (links, bus, store) when it is
/// on, the loopback gRPC alone when it is off, and mDNS's responder beside
/// either while it has a name. A stop takes the responder's records back,
/// and what the store was handed is written before the end.
async fn run(config: Config, grpc: Loopback, leaf: LeafFrom, stopping: impl std::future::Future<Output = ()>) -> anyhow::Result<()> {
    let (says, mdns_says) = watch::channel(None);
    let (written, store_written) = oneshot::channel();
    let (stop, stopped) = watch::channel(false);
    let responder = config.mdns.clone().map(|mdns| {
        let mut seed = [0u8; 8];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut seed);
        tokio::spawn(mdns::sockets::run(mdns, config.bus.clone(), says, stopped, u64::from_le_bytes(seed)))
    });
    let served = async {
        if config.swarm {
            info!(links = %format!("{}:{}", config.link_bind, config.link_port), "the swarm's links");
            let links = links_listener(config.link_bind, config.link_port)?;
            serve(config, links, grpc, leaf, mdns_says, written).await
        } else {
            info!("the swarm is off: the service answers for mDNS alone");
            serve_mdns_alone(grpc, mdns_says).await
        }
    };
    let ended = tokio::select! {
        ended = served => ended,
        () = stopping => Ok(()),
    };
    wind_down(stop, responder, store_written, STORE_WRITTEN_WITHIN).await;
    ended
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The subscriber never prints its own complaint: that is an eprintln!,
    // a panic when the log stream refuses a write.
    tracing_subscriber::fmt().with_env_filter(log_filter()).with_ansi(false).log_internal_errors(false).init();
    let config = Config::from_args();
    info!(swarm = config.swarm, mdns = %config.mdns.as_ref().map_or("off", |mdns| mdns.name.as_str()), grpc = %config.grpc, "embra-swarmd starting");
    let grpc = TcpListener::bind(config.grpc).await?;
    // The loopback over TLS, with the certificate the trust service mints
    // for this service's name under `localhost` for its token: to the brain
    // and the web console by their certificates, and to a caller without
    // one for the service's health alone (`service::may_ask`). Asked first,
    // the swarm on or off: no connection is taken before it is held.
    let trust = embra_common::tls::Trust { address: config.trust_addr, ..embra_common::tls::Trust::os() };
    let identity = embra_common::tls::own_identity(&trust, embra_boot::swarm::SERVICE_NAME, embra_common::proto::trust::CertRole::Server)
        .await
        .map_err(|e| anyhow::anyhow!("the swarm service has no certificate for its loopback: {e}"))?;
    let grpc = embra_common::tls::serving(grpc, &trust.authority()?, &identity, service::loopback_callers())?;
    let leaf = LeafFrom::Trustd(trust::Link::at(config.trust_addr));
    // embrad's stop is SIGTERM: the responder's records are taken back first.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    run(config, grpc, leaf, async move {
        terminate.recv().await;
    })
    .await
}

#[cfg(test)]
mod tests {
    //! Whole services in one process: each with its own CA, its own
    //! directory, a socket for links and one for its loopback gRPC, and no
    //! bus. What stands in for the brain and the operator is a gRPC client.

    use super::*;
    use crate::config::BusCards;
    use crate::tls::test_support::Ca;
    use embra_swarm::proto::swarm_service_client::SwarmServiceClient;
    use embra_swarm::proto::{
        AnswerCharter, BrainDown, BrainHello, BrainReport, BrainState, BrainUp, Clearance, ConfirmCode, ControlRequest, Declare, Endpoint, EntryRef, FormEpoch, InviteStanding, InviteWhom, LedgerAnswer, LedgerAsk,
        LedgerQuery, LedgerRecord, LedgerShare, LedgerStand, MemberLink, Outcome, Phase, SendRequest, Snapshot, StatusRequest, Verdict, WatchRequest, brain_down, brain_up, control_request::Control, invite_whom,
        ledger_ask, watch_event, watch_frame,
    };
    use std::net::Ipv6Addr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    /// The build the tests' services run (`--build`): made up.
    const BUILD: &str = "0.36.0-phase2 0a1b2c3d4e";
    use tonic::transport::Channel;

    /// The longest any step of a test waits: a step that takes this long
    /// has failed. Nothing here is timed.
    const WITHIN: Duration = Duration::from_secs(60);

    /// The service's end waits until its store says it has written what it
    /// was handed, and no longer than the bound it is given; the responder
    /// is told at once. A settled mark still in the store's queue at a stop
    /// is on the disk at the next start.
    #[tokio::test]
    async fn the_services_end_waits_until_its_store_has_written_what_it_was_handed() {
        let (stop, stopped) = watch::channel(false);
        let (written, store_written) = oneshot::channel::<()>();
        let mut end = std::pin::pin!(wind_down::<()>(stop, None, store_written, WITHIN));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(end.as_mut().poll(&mut cx).is_pending(), "the end waits while the store writes");
        assert!(*stopped.borrow(), "the responder is told at once");
        written.send(()).unwrap();
        tokio::time::timeout(WITHIN, end).await.expect("the end follows the store's word");

        let (stop, _stopped) = watch::channel(false);
        let (_written, store_written) = oneshot::channel::<()>();
        tokio::time::timeout(WITHIN, wind_down::<()>(stop, None, store_written, Duration::from_millis(10)))
            .await
            .expect("a store that never says so holds the end no longer than its bound");
    }

    /// `run` ends through `wind_down` once its work ended or was dropped,
    /// so that the service's stop waits for its store as a test's does.
    #[test]
    fn the_service_ends_through_its_wind_down() {
        let code = include_str!("main.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        let selected = code.find("let ended = tokio::select! {").expect("run selects its work against the stop");
        let wound = code.find("wind_down(stop, responder, store_written, STORE_WRITTEN_WITHIN).await;").expect("run winds down");
        assert!(selected < wound, "the end waits after the work ended or was dropped");
    }

    /// One service, on a runtime of its own: stopping the runtime closes
    /// every socket of the service, as its process ending does.
    struct Machine {
        client: SwarmServiceClient<Channel>,
        link_port: u16,
        up: mpsc::Sender<BrainUp>,
        down: tonic::Streaming<BrainDown>,
        dir: PathBuf,
        /// Sent once the service's store has written what it was handed.
        written: Option<oneshot::Receiver<()>>,
        runtime: Option<tokio::runtime::Runtime>,
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_background();
            }
            if !self.dir.as_os_str().is_empty() {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }

    impl Machine {
        async fn start(tag: &str, name: &str, ca: &Ca) -> Self {
            let dir = std::env::temp_dir().join(format!("embra-swarmd-{tag}-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self::start_in(dir, name, ca).await
        }

        async fn start_in(dir: PathBuf, name: &str, ca: &Ca) -> Self {
            Self::start_with(dir, name, ca, 0, Vec::new()).await
        }

        /// A service whose links are taken on `link_port` (any free port for
        /// 0), and whose brain says its open session goes on in the epoch
        /// `epoch_open` names (none when empty).
        async fn start_with(dir: PathBuf, name: &str, ca: &Ca, link_port: u16, epoch_open: Vec<u8>) -> Self {
            Self::start_leaf(dir, name, ca.peer(), link_port, epoch_open, Ipv4Addr::LOCALHOST.into()).await
        }

        /// The same, with the certificate this start shows, its links taken
        /// on `bind`.
        async fn start_leaf(dir: PathBuf, name: &str, leaf: crate::tls::Leaf, link_port: u16, epoch_open: Vec<u8>, bind: IpAddr) -> Self {
            Self::start_whole(dir, name, leaf, link_port, epoch_open, bind, None).await
        }

        /// A service that keeps the epoch's ledger in the database `net`
        /// has for the machine of this CA, with its links on `link_port`
        /// (any free one when 0).
        async fn start_with_ledger(dir: PathBuf, name: &str, ca: &Ca, link_port: u16, net: &crate::ledger::fake::Net) -> Self {
            Self::start_whole(dir, name, ca.peer(), link_port, Vec::new(), Ipv4Addr::LOCALHOST.into(), Some(net.db(&ca.der()))).await
        }

        async fn start_whole(dir: PathBuf, name: &str, leaf: crate::tls::Leaf, link_port: u16, epoch_open: Vec<u8>, bind: IpAddr, ledger: Option<crate::ledger::fake::FakeDb>) -> Self {
            Self::start_built(dir, name, leaf, link_port, epoch_open, bind, ledger, BUILD).await
        }

        /// A service of the build `build` (`--build`).
        async fn start_of_build(dir: PathBuf, name: &str, ca: &Ca, build: &str) -> Self {
            Self::start_built(dir, name, ca.peer(), 0, Vec::new(), Ipv4Addr::LOCALHOST.into(), None, build).await
        }

        #[expect(clippy::too_many_arguments, reason = "a test's service is started with each of its parts named")]
        async fn start_built(dir: PathBuf, name: &str, leaf: crate::tls::Leaf, link_port: u16, epoch_open: Vec<u8>, bind: IpAddr, ledger: Option<crate::ledger::fake::FakeDb>, build: &str) -> Self {
            let build = build.to_string();
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
            let leaf = Arc::new(leaf);
            let data_dir = dir.clone();
            // The loopback over TLS under a CA of the test's own; the test is
            // the brain.
            let loopback = embra_common::tls::test_support::TestCa::new();
            let (authority, served_as) = (loopback.authority(), loopback.service("embra-swarmd", embra_common::tls::test_support::Usage::Server));
            let (written, store_written) = oneshot::channel();
            // The sockets are the service's runtime's: bound on it.
            let bound = runtime.spawn(async move {
                // A port that was the service's a moment ago is free again soon.
                let mut links = links_listener(bind, link_port);
                for _ in 0..100 {
                    if links.is_ok() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    links = links_listener(bind, link_port);
                }
                let links = links.unwrap();
                let grpc = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
                let (link_port, grpc_at) = (links.local_addr().unwrap().port(), grpc.local_addr().unwrap());
                let grpc = embra_common::tls::serving(grpc, &authority, &served_as, crate::service::loopback_callers()).unwrap();
                let config = Config {
                    swarm: true,
                    mdns: None,
                    data_dir,
                    trust_addr: embra_common::tls::TRUST_ADDRESS,
                    link_bind: bind,
                    link_port,
                    grpc: grpc_at,
                    bus: BusCards::Off,
                    bus_group: embra_boot::swarm::BUS_GROUP_V4,
                    bus_group_v6: embra_boot::swarm::BUS_GROUP_V6,
                    bus_port: embra_boot::swarm::BUS_PORT,
                    // A member whose call is refused is handed its charter back after two seconds here.
                    handed_back_after_ms: 2_000,
                    ledger: None,
                    build,
                    qnm_addr: None,
                };
                let inputs = mpsc::channel(1024);
                let keeper = ledger.map(|db| crate::ledger::spawn(db, LEDGER_PORT, inputs.0.clone(), driver::Input::Ledger));
                tokio::spawn(serve_with(config, links, grpc, LeafFrom::Given(leaf), watch::channel(None).1, written, inputs, keeper));
                (link_port, grpc_at)
            });
            let (link_port, grpc_at): (u16, SocketAddr) = bound.await.unwrap();
            let brain = embra_common::tls::client_config(&loopback.authority(), Some(&loopback.service("embra-brain", embra_common::tls::test_support::Usage::Client)), embra_common::tls::ALPN_H2).unwrap();
            let mut client = SwarmServiceClient::new(embra_common::tls::channel_now(brain, grpc_at, "embra-swarmd").await.expect("the loopback service answers"));
            // The brain attaches: its instance's name and its soul's seal.
            let (up, ups) = mpsc::channel(64);
            let hello = BrainHello { instance: name.to_string(), soul_sha256: vec![name.len() as u8; 32], release: "0.33.0".to_string(), known: Vec::new(), epoch_open };
            up.send(BrainUp { up: Some(brain_up::Up::Hello(hello)) }).await.unwrap();
            let down = client.attach(tokio_stream::wrappers::ReceiverStream::new(ups)).await.expect("the brain attaches").into_inner();
            Self { client, link_port, up, down, dir, written: Some(store_written), runtime: Some(runtime) }
        }

        /// Stops the service as its process's end does: its work is
        /// dropped with its runtime, and this returns once its store has
        /// written what it was handed (`wind_down` waits for the same). Its
        /// directory stays.
        async fn stop(mut self) -> PathBuf {
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_background();
            }
            if let Some(written) = self.written.take() {
                let _ = tokio::time::timeout(WITHIN, written).await.expect("the store's thread ends with its service");
            }
            std::mem::take(&mut self.dir)
        }

        fn reach(&self) -> InviteWhom {
            InviteWhom { whom: Some(invite_whom::Whom::Address(Endpoint { ip: vec![127, 0, 0, 1], scope: 0, port: u32::from(self.link_port) })) }
        }

        async fn snapshot(&mut self) -> Snapshot {
            self.client.status(StatusRequest {}).await.unwrap().into_inner()
        }

        async fn control(&mut self, control: Control) -> Result<String, String> {
            let reply = self.client.control(ControlRequest { control: Some(control) }).await.unwrap().into_inner();
            if reply.ok { Ok(reply.message) } else { Err(reply.message) }
        }

        /// What the brain asks of the epoch's ledger.
        async fn ledger(&mut self, ask: ledger_ask::Ask) -> LedgerAnswer {
            self.client.ledger(LedgerAsk { ask: Some(ask) }).await.unwrap().into_inner()
        }

        async fn append(&mut self, kind: &str, title: &str, body: &str) -> Result<LedgerRecord, String> {
            let record = LedgerRecord { kind: kind.to_string(), title: title.to_string(), body: body.to_string(), ..LedgerRecord::default() };
            let answer = self.ledger(ledger_ask::Ask::Append(record)).await;
            if answer.ok { Ok(answer.record.expect("the record that was written")) } else { Err(answer.said) }
        }

        /// The intelligence's records of the epoch's ledger, as this
        /// machine's service answers them.
        async fn records(&mut self) -> Vec<LedgerRecord> {
            let answer = self.ledger(ledger_ask::Ask::Query(LedgerQuery { limit: 100, ..LedgerQuery::default() })).await;
            assert!(answer.ok, "{}", answer.said);
            answer.records
        }

        /// Waits until the machine's state is as asked, within the
        /// deadline.
        async fn until(&mut self, what: &str, mut is: impl FnMut(&Snapshot) -> bool) -> Snapshot {
            let waited = tokio::time::timeout(WITHIN, async {
                loop {
                    let snapshot = self.snapshot().await;
                    if is(&snapshot) {
                        return snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
            match waited.await {
                Ok(snapshot) => snapshot,
                Err(_) => panic!("{what}: not within the deadline; the machine says {:#?}", self.snapshot().await),
            }
        }

        /// The next thing the brain is handed that `pick` takes.
        async fn handed<T>(&mut self, what: &str, mut pick: impl FnMut(brain_down::Down) -> Option<T>) -> T {
            let waited = tokio::time::timeout(WITHIN, async {
                loop {
                    let down = self.down.message().await.expect("the brain's stream").expect("the brain's stream ended").down.expect("something is handed over");
                    if let Some(picked) = pick(down) {
                        return picked;
                    }
                }
            });
            waited.await.unwrap_or_else(|_| panic!("{what}: not within the deadline"))
        }
    }

    /// The port the tests' ledger databases are read at: no socket is bound
    /// to it, the stand-ins know each other by their machines' CAs.
    const LEDGER_PORT: u16 = 3348;

    /// Waits until `is`, within the deadline.
    async fn eventually(what: &str, mut is: impl FnMut() -> bool) {
        let waited = tokio::time::timeout(WITHIN, async {
            while !is() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        waited.await.unwrap_or_else(|_| panic!("{what}: not within the deadline"));
    }

    fn allow() -> Clearance {
        Clearance { verdict: Verdict::Allow as i32, rationale: "Within what this soul allows.".to_string(), ..Clearance::default() }
    }

    /// Forms an epoch of these machines, the first leading: the others are
    /// opened and invited by their addresses, each pair's operators
    /// confirm the code, every soul allows, the first starts.
    async fn form(machines: &mut [Machine]) {
        let invite: Vec<InviteWhom> = machines[1..].iter().map(Machine::reach).collect();
        for machine in &mut machines[1..] {
            machine.control(Control::Open(true)).await.unwrap();
        }
        let form = FormEpoch { name: "atlas".to_string(), goal: "Map the archives and say where they disagree.".to_string(), bound: 12, frame: None, invite };
        machines[0].control(Control::Form(form)).await.unwrap();
        let invited = machines.len() - 1;
        let asked = machines[0].until("a code for every machine", |s| s.invitations.len() == invited && s.invitations.iter().all(|row| row.asks_code)).await;
        for (place, row) in asked.invitations.iter().enumerate() {
            let other = &mut machines[place + 1];
            let theirs = other.until("the invited machine's code", |s| s.invitations.first().is_some_and(|row| row.asks_code)).await;
            assert_eq!(theirs.invitations[0].code, row.code, "one code on both pages");
            assert_eq!(row.code.len(), 6);
            let inviter = theirs.invitations[0].peer.clone();
            other.control(Control::Confirm(ConfirmCode { peer: inviter, same: true })).await.unwrap();
            machines[0].control(Control::Confirm(ConfirmCode { peer: row.peer.clone(), same: true })).await.unwrap();
        }
        begin(machines).await;
    }

    /// The machines of an epoch being formed answer its charter, each with
    /// its soul's allowance, and the first starts it.
    async fn begin(machines: &mut [Machine]) {
        for machine in machines.iter_mut() {
            let before = machine.until("the charter is before its soul", |s| s.can.iter().any(|can| can == "accept")).await;
            let charter_sha256 = embra_swarm::charter::charter_hash(&before.charter).to_vec();
            machine.control(Control::Answer(AnswerCharter { accept: true, clearance: Some(allow()), charter_sha256 })).await.unwrap();
        }
        machines[0].until("every machine accepted", |s| s.can.iter().any(|can| can == "start")).await;
        let holds_nothing = store::seals_nothing_in_a_test(&machines[0].dir);
        let held_back = holds_nothing.exists();
        assert_eq!(machines[0].control(Control::Start(true)).await.unwrap(), "The epoch began.");
        // Where a test has the first one's disk take nothing, no other machine is in an epoch yet.
        if held_back {
            machines[0].until("the first machine says that it stores nothing", |s| s.this.as_ref().is_some_and(|this| this.store_fault.contains("takes no write in this test"))).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            for machine in machines[1..].iter_mut() {
                let stands = machine.snapshot().await;
                assert!(stands.epoch.is_none() && stands.phase != Phase::Running as i32, "{stands:?}");
            }
            std::fs::remove_file(&holds_nothing).unwrap();
        }
        let others = machines.len() - 1;
        for machine in machines.iter_mut() {
            machine
                .until("the epoch runs and every member is linked", |s| {
                    s.phase == Phase::Running as i32 && s.members.iter().filter(|row| row.link == MemberLink::Up as i32).count() == others
                })
                .await;
        }
    }

    /// Three machines that keep the ledger, in one epoch, with the
    /// databases of the test's own.
    async fn formed_with_ledgers(tag: &str, net: &crate::ledger::fake::Net) -> (Vec<Ca>, Vec<Machine>) {
        let (cas, mut machines) = started_with_ledgers(tag, net).await;
        form(&mut machines).await;
        (cas, machines)
    }

    /// The ledger of the epoch a machine is in is sealed by the epoch's end,
    /// whatever its database's list of fetched ledgers names. A ledger that
    /// was fetched is sealed as its holder's database says, unasked; an
    /// epoch's id is its former's to choose, and one with the id of a ledger
    /// a member had fetched was sealed there on any one member's word.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_epochs_own_ledger_is_not_sealed_as_one_that_was_fetched() {
        use crate::ledger::{Db as _, FETCHED, collection_of};
        use serde_json::json;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-own", &net).await;
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let own = collection_of(&epoch.id);
        eventually("the epoch's ledger is there", || ders.iter().all(|der| net.of(der, |db| db.collections.contains_key(&own)))).await;

        // The second machine's list names the epoch's ledger, and one of
        // another epoch, which it fetches from the first now.
        let (first, second) = (net.db(&ders[0]), net.db(&ders[1]));
        second.make(FETCHED).await.unwrap();
        second.insert(FETCHED, json!({"collection": own})).await.unwrap();
        let another = vec![0xff; 16];
        let fetched = collection_of(&another);
        first.make(&fetched).await.unwrap();
        first.insert(&fetched, json!({"kind": "finding", "title": "What was found"})).await.unwrap();
        // The first machine's database says both are sealed.
        for collection in [&own, &fetched] {
            let heads = first.replica(collection).await.unwrap().streams;
            first.seal(collection, &heads, &json!({"said": "by its holder"})).await.unwrap();
        }
        let share = |machine: &str| LedgerShare { epoch_id: another.clone(), machine: machine.to_string(), at: None };
        let granted = machines[0].ledger(ledger_ask::Ask::Grant(share("Aspen"))).await;
        assert!(granted.ok, "{}", granted.said);
        let asked = machines[1].ledger(ledger_ask::Ask::Fetch(share("Embra"))).await;
        assert!(asked.ok, "{}", asked.said);

        // The one it fetched is sealed as its holder sealed it, in the same
        // look that reads the seal of the epoch's own.
        eventually("the ledger that was fetched is sealed", || net.of(&ders[1], |db| db.collections.get(&fetched).is_some_and(|held| held.sealed.is_some()))).await;
        // Asked for again it is made no second time, and one that this
        // machine does not hold is granted to nobody: the database is asked
        // for no collection that is not there, and for none that is to be made.
        let made = || net.of(&ders[1], |db| db.asked.iter().filter(|what| **what == "make").count());
        let before = made();
        let asked = machines[1].ledger(ledger_ask::Ask::Fetch(share("Embra"))).await;
        assert!(asked.ok && made() == before, "{}", asked.said);
        let nowhere = machines[1].ledger(ledger_ask::Ask::Grant(LedgerShare { epoch_id: vec![0xee; 16], machine: "Embra".to_string(), at: None })).await;
        assert!(!nowhere.ok && nowhere.said.contains("this machine holds no ledger of that epoch"), "{}", nowhere.said);
        net.of(&ders[1], |db| assert!(!db.refused.iter().any(|(_, code)| code == "COLLECTION_NOT_FOUND"), "refused: {:?}", db.refused));
        net.of(&ders[1], |db| {
            let held = &db.collections[&own];
            assert!(held.sealed.is_none() && held.sealing.is_none(), "the epoch goes on, and so does its ledger here");
        });
    }

    /// A stream that is no member's is no part of the epoch's end. Any
    /// machine that writes to a member's database makes as many as it likes,
    /// and the entry that ends the epoch names the head of each stream: with
    /// enough of them it was larger than an entry may be, and the epoch
    /// could not be closed. The seal sets their records aside everywhere.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stream_that_is_no_members_is_left_out_of_the_close() {
        use crate::ledger::{collection_of, statement_of};
        use serde_json::json;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-nobodys", &net).await;
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        let collection = collection_of(&machines[0].snapshot().await.epoch.unwrap().id);
        eventually("every stream's binding is everywhere", || {
            ders.iter().all(|der| net.of(der, |db| db.collections.get(&collection).is_some_and(|held| held.documents().iter().filter(|document| document["kind"] == crate::ledger::KIND_BINDING).count() == 3)))
        })
        .await;
        // The third machine's database takes changes of two dozen
        // streams more: with no binding, and one whose binding is another
        // machine's. For a while no database says whose they are.
        for der in &ders {
            net.of(der, |db| db.keeps_documents_back = true);
        }
        let bindings: Vec<serde_json::Value> = net.of(&ders[2], |db| db.collections[&collection].documents().into_iter().filter(|document| document["kind"] == crate::ledger::KIND_BINDING).collect());
        let strangers: Vec<[u8; 32]> = (0..24u8).map(|n| std::array::from_fn(|at| if at == 0 { n } else { 0xa1 })).collect();
        net.of(&ders[2], |db| {
            let held = db.collections.get_mut(&collection).unwrap();
            for (n, stranger) in strangers.iter().enumerate() {
                let mut first = if n == 7 { bindings[0].clone() } else { json!({"kind": "finding", "title": "What nobody found"}) };
                let id = if first["kind"] == crate::ledger::KIND_BINDING { "binding" } else { "r1" };
                first["_id"] = json!(format!("{}.{id}", hex_of(stranger)));
                first["_origin"] = json!(hex_of(stranger));
                first["_oseq"] = json!(1);
                held.streams.insert(*stranger, vec![first]);
            }
        });
        eventually("every machine reads them", || ders.iter().all(|der| net.of(der, |db| strangers.iter().all(|stranger| db.collections[&collection].streams.contains_key(stranger))))).await;

        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        // The end is not written before that is known: it would name each as a
        // member's. It is refused in its time, as one whose ledgers are not
        // gathered is, and asked for again.
        machines[0].until("the end is refused", |s| ledger_of(s).refused.contains("was not gathered in time")).await;
        assert!(ders.iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_none() && db.collections[&collection].sealing.is_none())));
        for der in &ders {
            net.of(der, |db| db.keeps_documents_back = false);
        }
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        for machine in machines.iter_mut() {
            machine.until("the epoch ended and its ledger is sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        }
        eventually("every database took the seal", || ders.iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_some()))).await;
        let seal = net.of(&ders[1], |db| db.collections[&collection].sealed.clone().unwrap());
        assert_eq!(seal.heads.len(), 3, "a head a member: {:?}", seal.heads);
        assert!(seal.heads.iter().all(|head| !strangers.contains(&head.origin)) && statement_of(&seal.statement).is_some());
        for der in &ders {
            net.of(der, |db| {
                let held = &db.collections[&collection];
                assert!(strangers.iter().all(|stranger| !held.streams.contains_key(stranger)) && held.sealed.as_ref().unwrap().digest == seal.digest);
            });
        }
    }

    /// The three machines whose services keep the ledger, started and in no
    /// epoch yet: a test that sets a database up before the epoch begins
    /// forms it itself.
    async fn started_with_ledgers(tag: &str, net: &crate::ledger::fake::Net) -> (Vec<Ca>, Vec<Machine>) {
        let names = ["Embra", "Aspen", "Cerulean"];
        let cas: Vec<Ca> = names.iter().map(|name| Ca::new(name)).collect();
        let mut machines = Vec::new();
        for (name, ca) in names.iter().zip(&cas) {
            let dir = std::env::temp_dir().join(format!("embra-swarmd-{tag}-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            machines.push(Machine::start_with_ledger(dir, name, ca, 0, net).await);
        }
        (cas, machines)
    }

    /// The calls a database did not answer, held to what a service asks
    /// of a database it cannot reach. The first may be any call: where a
    /// look was under way when the database stopped, it is the call that
    /// look was at, and the look could not know. Every later one asks how
    /// the database stands (which collections it holds, where the epoch's
    /// is), as each look does and as a status that is asked for does: no
    /// look hands the database a record or asks it to be anything, a
    /// pause or an end under way or not, since what it is is not known.
    /// The tests that use this ask for no record and no query meanwhile:
    /// either would reach the database too. How many calls there are is
    /// the caller's to hold.
    fn asked_only_how_it_stands(asked: &[&'static str]) -> bool {
        asked.iter().skip(1).all(|call| ["replica", "collections"].contains(call))
    }

    /// Whether a machine's database holds a record of that machine's own
    /// stream. The first is the stream's binding, signed with the key of
    /// the machine's start: a machine whose stream is bound has written
    /// that key, and before its key a machine writes nothing
    /// (`cannot_write`), a leader's pause or end included.
    fn own_stream_is_bound(net: &crate::ledger::fake::Net, der: &[u8], collection: &str) -> bool {
        net.of(der, |db| db.collections.get(collection).is_some_and(|held| held.streams.get(&held.origin).is_some_and(|records| !records.is_empty())))
    }

    fn ledger_of(snapshot: &Snapshot) -> embra_swarm::proto::LedgerInfo {
        snapshot.epoch.clone().expect("an epoch").ledger.expect("the service keeps a ledger")
    }

    fn end(note: &str) -> Control {
        Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: note.to_string(), ..Default::default() })
    }

    /// Machines whose services keep the ledger form an epoch: each makes
    /// the epoch's collection in its database, names the others' databases
    /// as its peers by their CA certificates, and binds its stream to its
    /// member. A record one intelligence writes is read at every member,
    /// with the member that wrote it and how many hold it. A paused epoch's
    /// ledger takes none. The leader's word closes it: every database is
    /// sealed with one digest and holds the same records, and takes none
    /// after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_epochs_ledger_is_kept_by_every_member_and_sealed_where_the_leader_declares() {
        use crate::ledger::{collection_of, peer_name, statement_of};
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();

        // The collection, the peers, and every stream's binding, at each.
        for (machine, der) in ders.iter().enumerate() {
            eventually("every stream's binding is in the machine's database", || {
                net.of(der, |db| db.collections.get(&collection).is_some_and(|held| held.documents().iter().filter(|document| document["kind"] == crate::ledger::KIND_BINDING).count() == 3))
            })
            .await;
            net.of(der, |db| {
                assert_eq!(db.collections.keys().collect::<Vec<_>>(), [&collection]);
                assert_eq!(db.peers.len(), 2, "the two other members");
                for other in (0..3).filter(|other| *other != machine) {
                    let (wanted, _) = &db.peers[&peer_name(&ders[other])];
                    let anchor = <rustls::pki_types::CertificateDer as rustls::pki_types::pem::PemObject>::from_pem_slice(wanted.anchor.as_bytes()).unwrap();
                    assert_eq!(anchor.as_ref(), ders[other].as_slice(), "known by its machine's CA certificate");
                    assert_eq!(wanted.addresses, [format!("127.0.0.1:{LEDGER_PORT}")], "read where the member was reached, on the ledger's port");
                    assert_eq!(wanted.shares[&collection], (true, true), "served, and read");
                }
                assert!(db.made.is_empty(), "an open ledger is asked to be nothing else");
            });
            assert_eq!(ledger_of(&machines[machine].snapshot().await).stand(), LedgerStand::Open);
        }
        // The machine that formed the epoch wrote the charter's record.
        let charters: Vec<serde_json::Value> = net.of(&ders[2], |db| db.collections[&collection].documents().into_iter().filter(|document| document["kind"] == crate::ledger::KIND_CHARTER).collect());
        assert_eq!(charters.len(), 1);
        assert_eq!((charters[0]["title"].as_str(), charters[0]["body"].as_str()), (Some("atlas"), Some("Map the archives and say where they disagree.")));
        // A stream's first record is its binding: the charter's comes after.
        assert_eq!(charters[0]["_oseq"].as_u64(), Some(2));
        let bindings: Vec<serde_json::Value> = net.of(&ders[2], |db| db.collections[&collection].documents().into_iter().filter(|document| document["kind"] == crate::ledger::KIND_BINDING).collect());
        assert!(bindings.iter().all(|binding| binding["_oseq"].as_u64() == Some(1)), "{bindings:?}");

        // A record of the second machine's intelligence.
        assert!(machines[1].append("Decision", "x", "y").await.unwrap_err().starts_with("a record's kind is a lowercase letter"));
        let written = machines[1].append("decision", "Where the archives disagree", "The third archive names another year.").await.unwrap();
        assert_eq!((written.kind.as_str(), written.title.as_str(), written.body.as_str()), ("decision", "Where the archives disagree", "The third archive names another year."));
        assert!(written.bound && written.member == 1 && written.oseq == 2 && written.id.starts_with(&format!("{}.", hex_of(&written.origin))), "{written:?}");
        assert_eq!((written.held_by, written.settled), (1, false), "its writer holds it at once, and no other member yet");
        for (machine, asked) in machines.iter_mut().enumerate() {
            let mut read = Vec::new();
            for _ in 0..600 {
                read = asked.records().await;
                if read.len() == 1 && read[0].settled && read[0].held_by == 3 && read[0].bound {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(read.len(), 1, "machine {machine} reads the record, and none of the service's own");
            let found = &read[0];
            assert_eq!((found.id.as_str(), found.title.as_str(), found.member, found.oseq), (written.id.as_str(), "Where the archives disagree", 1, 2));
            assert!(found.settled && found.held_by == 3 && found.bound, "every member holds it: {found:?}");
        }
        // With the service's own records, and one kind alone.
        let all = machines[0].ledger(ledger_ask::Ask::Query(LedgerQuery { with_the_services_own: true, limit: 100, ..LedgerQuery::default() })).await;
        assert_eq!(all.records.len(), 5, "three bindings, the charter's record, the decision");
        let charter = machines[0].ledger(ledger_ask::Ask::Query(LedgerQuery { kind: crate::ledger::KIND_CHARTER.to_string(), limit: 100, ..LedgerQuery::default() })).await;
        assert_eq!(charter.records.iter().map(|record| (record.title.as_str(), record.member, record.bound)).collect::<Vec<_>>(), [("atlas", 0, true)]);
        // A page at a time.
        let first = machines[0].ledger(ledger_ask::Ask::Query(LedgerQuery { with_the_services_own: true, limit: 2, ..LedgerQuery::default() })).await;
        assert!(first.records.len() == 2 && !first.next.is_empty());
        let rest = machines[0].ledger(ledger_ask::Ask::Query(LedgerQuery { with_the_services_own: true, limit: 100, after: first.next, ..LedgerQuery::default() })).await;
        assert!(rest.records.len() == 3 && rest.next.is_empty());

        // The epoch's line says how much each machine's database holds of
        // the ledger and how much of that is settled: the page's line.
        for machine in machines.iter_mut() {
            let counted = machine.until("the epoch's line counts the ledger's records", |s| ledger_of(s).records == 5 && ledger_of(s).settled == 5).await;
            assert!(ledger_of(&counted).digest.is_empty(), "no seal yet");
        }

        // Where the ledger stands, as a member's service sees it.
        let status = machines[2].ledger(ledger_ask::Ask::Status(true)).await.status.unwrap();
        assert!(status.kept && status.database.is_empty() && status.collection == collection && status.epoch_id == epoch.id);
        assert_eq!(status.held, std::slice::from_ref(&epoch.id));
        let mut members: Vec<(u32, u64, u64)> = status.streams.iter().map(|stream| (stream.member, stream.held, stream.settled)).collect();
        members.sort();
        assert_eq!(members, [(0, 2, 2), (1, 2, 2), (2, 1, 1)], "each member's stream, as far as it is held and settled");
        assert!(status.streams.iter().all(|stream| stream.bound));
        assert_eq!(status.peers.iter().map(|peer| (peer.member, peer.answers, peer.behind)).collect::<Vec<_>>(), [(0, true, 0), (1, true, 0)]);
        assert!(status.frozen.is_empty() && status.seal_digest.is_empty() && !status.sealed);

        // With its own disk nearly full its database takes nothing of the
        // others'. That is said of this machine, and they answer as before.
        for full in [true, false] {
            net.of(&ders[2], |db| db.no_room = full);
            let mut said = status.clone();
            for _ in 0..600 {
                said = machines[2].ledger(ledger_ask::Ask::Status(true)).await.status.unwrap();
                if said.no_room.starts_with("DATA is nearly full on this machine") == full {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!((!said.no_room.is_empty(), said.database.as_str()), (full, ""), "{said:?}");
            assert!(said.peers.iter().all(|peer| peer.answers && peer.error.is_empty()), "{said:?}");
        }

        // The leader's next version of the frame is a record of the ledger
        // too, in the leader's stream.
        let mut next = machines[0].snapshot().await.frame.expect("the epoch's frame");
        next.kinds.push(embra_swarm::proto::KindDecl { name: "challenge".to_string(), may_send: embra_swarm::proto::Sender::Any as i32, expects_answer: false, max_bytes: 2048, meaning: "A kind the members agreed on.".to_string(), ordinal: 0, by: 0 });
        machines[0].control(Control::Ratify(embra_swarm::proto::RatifyFrame { proposal: None, frame: Some(next) })).await.unwrap();
        let mut logged = Vec::new();
        for _ in 0..600 {
            let asked = machines[2].ledger(ledger_ask::Ask::Query(LedgerQuery { kind: crate::ledger::KIND_LOG.to_string(), limit: 100, ..LedgerQuery::default() })).await;
            logged = asked.records;
            if logged.len() == 1 && logged[0].settled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(logged.iter().map(|record| (record.title.as_str(), record.member, record.bound, record.settled)).collect::<Vec<_>>(), [("ratify", 0, true, true)], "{logged:?}");
        assert!(logged[0].body.contains("challenge"), "what the version changed: {}", logged[0].body);
        assert_eq!(machines[1].records().await.len(), 1, "no record of the intelligence's");

        // A paused epoch's ledger takes no record.
        machines[0].control(Control::Pause(true)).await.unwrap();
        machines[1].until("the ledger is paused", |s| ledger_of(s).stand() == LedgerStand::Paused).await;
        eventually("the database is frozen", || net.of(&ders[1], |db| db.collections[&collection].frozen.is_some())).await;
        assert_eq!(machines[1].append("decision", "Too late", "").await.unwrap_err(), "the epoch is paused: its ledger takes no record until it is resumed");
        machines[0].control(Control::Pause(false)).await.unwrap();
        machines[1].until("the ledger is open again", |s| ledger_of(s).stand() == LedgerStand::Open).await;
        eventually("the database is thawed", || net.of(&ders[1], |db| db.collections[&collection].frozen.is_none())).await;
        machines[1].append("finding", "In time", "").await.unwrap();

        // The leader's word: the ledger is closed first.
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        for machine in machines.iter_mut() {
            let over = machine.until("the epoch ended and its ledger is sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
            let said = ledger_of(&over);
            assert_eq!(said.heads.len(), 3, "a head a stream");
            assert!(!said.closing && said.refused.is_empty());
            assert_eq!(over.epoch.unwrap().end(), Outcome::Satisfied);
        }
        for der in &ders {
            eventually("the database took the seal", || net.of(der, |db| db.collections[&collection].sealed.is_some())).await;
        }
        let sealed: Vec<(String, Vec<serde_json::Value>, usize)> =
            ders.iter().map(|der| net.of(der, |db| (db.collections[&collection].sealed.clone().unwrap().digest, db.collections[&collection].documents(), db.collections[&collection].discarded.len()))).collect();
        assert!(sealed.iter().all(|(digest, documents, set_aside)| *digest == sealed[0].0 && *documents == sealed[0].1 && *set_aside == 0), "one digest, the same records, nothing set aside");
        assert_eq!(sealed[0].1.len(), 7, "three bindings, the charter's record, the frame's version and the two records");
        // What the seal says of itself is the leader's declare, with the key that signed it.
        let statement = net.of(&ders[1], |db| statement_of(&db.collections[&collection].sealed.as_ref().unwrap().statement)).expect("the seal carries the protocol's statement");
        // A machine that fetched no ledger is not asked for the list of the
        // ledgers it fetched once a peer tells a seal: no read of a
        // collection that is not there, which the database counts as an error.
        for der in &ders {
            net.of(der, |db| assert!(!db.refused.iter().any(|(_, code)| code == "COLLECTION_NOT_FOUND"), "refused: {:?}", db.refused));
        }
        assert_eq!(statement.epoch_id, epoch.id);
        assert!(statement.declare.is_some() && statement.key.is_some());
        // What each database was asked to be: frozen, thawed, frozen under the close's pause, sealed.
        for der in &ders {
            let made = net.of(der, |db| db.made.clone());
            assert!(matches!(made.as_slice(), [first, thaw, second, seal] if first.starts_with("freeze pause 1.") && thaw == "thaw" && second.starts_with("freeze pause 1.") && first != second && seal == "seal"), "{made:?}");
        }
        assert_eq!(machines[2].append("finding", "After the end", "").await.unwrap_err(), "the epoch has ended and its ledger is sealed: it takes no record");
        let status = machines[1].ledger(ledger_ask::Ask::Status(true)).await.status.unwrap();
        assert!(status.sealed && status.seal_digest == sealed[0].0 && status.set_aside == 0, "{status:?}");
        // And the epoch's line, at every machine: the seven records, all of them settled, under the seal's digest.
        for machine in machines.iter_mut() {
            let said = machine.until("the epoch's line says the seal's digest", |s| !ledger_of(s).digest.is_empty()).await;
            assert_eq!((ledger_of(&said).records, ledger_of(&said).settled, ledger_of(&said).digest.as_str()), (7, 7, sealed[0].0.as_str()));
        }
    }

    /// A leader can ratify a version of the frame and end the epoch in one
    /// breath. What closes the ledger freezes it, and a frozen one takes no
    /// record: the version's is written before that, and is in every sealed
    /// ledger.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_version_of_the_frame_right_before_the_end_is_in_the_sealed_ledger() {
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-last-word", &net).await;
        let collection = crate::ledger::collection_of(&machines[0].snapshot().await.epoch.unwrap().id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        for der in &ders {
            eventually("the machine's stream is bound", || own_stream_is_bound(&net, der, &collection)).await;
        }
        let mut next = machines[0].snapshot().await.frame.expect("the epoch's frame");
        next.kinds.push(embra_swarm::proto::KindDecl { name: "challenge".to_string(), may_send: embra_swarm::proto::Sender::Any as i32, expects_answer: false, max_bytes: 2048, meaning: "A kind the members agreed on.".to_string(), ordinal: 0, by: 0 });
        machines[0].control(Control::Ratify(embra_swarm::proto::RatifyFrame { proposal: None, frame: Some(next) })).await.unwrap();
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        for der in &ders {
            eventually("the database took the seal", || net.of(der, |db| db.collections[&collection].sealed.is_some())).await;
            let logged: Vec<String> = net.of(der, |db| db.collections[&collection].documents().iter().filter(|document| document["kind"] == crate::ledger::KIND_LOG).map(|document| document["title"].to_string()).collect());
            assert_eq!(logged, ["\"ratify\""]);
        }
    }

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The ledger's database refuses the service nothing at an epoch's
    /// start, nor at the service's start again in an open epoch: the
    /// epoch's collection is made before it is first read, and what a
    /// stream holds (its binding, the charter's record) is not written into
    /// it again; nor is an entry's, which the node hands over again before it
    /// names its epoch. The database counts every refusal among its
    /// clients' errors (its `[stats]` line), which the instances read as one
    /// they could not attribute. The binding says when it was written, as
    /// every record the service writes does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_ledgers_database_refuses_nothing_at_an_epochs_start_or_at_a_services_start_again() {
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-quiet", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = crate::ledger::collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        let bindings = |der: &Vec<u8>| -> Vec<serde_json::Value> {
            net.of(der, |db| db.collections.get(&collection).map(|held| held.documents().into_iter().filter(|document| document["kind"] == crate::ledger::KIND_BINDING).collect()).unwrap_or_default())
        };
        for der in &ders {
            eventually("every stream's binding is in the machine's database", || bindings(der).len() == 3).await;
            assert!(bindings(der).iter().all(|binding| binding["at_ms"].as_u64().is_some_and(|at| at > 0)), "{:?}", bindings(der));
        }

        // The machine that formed the epoch ratifies a version of the frame:
        // its stream holds its binding, the charter's record and the
        // entry's. Then its service stops and starts again, the epoch open,
        // and is handed its entries again.
        let kinds = |der: &Vec<u8>, kind: &str| net.of(der, |db| db.collections[&collection].documents().iter().filter(|document| document["kind"] == kind).count());
        let mut next = machines[0].snapshot().await.frame.expect("the epoch's frame");
        next.kinds.push(embra_swarm::proto::KindDecl { name: "challenge".to_string(), may_send: embra_swarm::proto::Sender::Any as i32, expects_answer: false, max_bytes: 2048, meaning: "A kind the members agreed on.".to_string(), ordinal: 0, by: 0 });
        machines[0].control(Control::Ratify(embra_swarm::proto::RatifyFrame { proposal: None, frame: Some(next) })).await.unwrap();
        eventually("the entry's record is in the machine's database", || kinds(&ders[0], crate::ledger::KIND_LOG) == 1).await;
        let former = machines.remove(0);
        let (port, dir) = (former.link_port, former.stop().await);
        let mut back = Machine::start_with_ledger(dir, "Embra", &cas[0], port, &net).await;
        back.until("the machine is in its epoch again, its ledger open", |s| s.epoch.as_ref().is_some_and(|held| held.id == epoch.id) && ledger_of(s).stand() == LedgerStand::Open).await;
        let mut written = back.append("finding", "After a start again", "").await;
        for _ in 0..600 {
            if written.as_ref().is_err_and(|why| why == crate::ledger::NOT_BOUND) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                written = back.append("finding", "After a start again", "").await;
            }
        }
        assert_eq!(written.unwrap().oseq, 4, "after the binding, the charter's record and the entry's its stream held before the start");
        assert_eq!((bindings(&ders[0]).len(), kinds(&ders[0], crate::ledger::KIND_CHARTER), kinds(&ders[0], crate::ledger::KIND_LOG)), (3, 1, 1));
        for der in &ders {
            net.of(der, |db| assert!(db.refused.is_empty(), "refused: {:?}", db.refused));
        }
    }

    /// A version of the epoch's frame with one more kind, ratified by whoever
    /// leads: on a machine under load the lead can have passed while a service
    /// started again.
    async fn ratified(machines: &mut [&mut Machine], kind: &str) {
        let waited = tokio::time::timeout(WITHIN, async {
            loop {
                for machine in machines.iter_mut() {
                    let Some(mut next) = machine.snapshot().await.frame else { continue };
                    next.kinds.push(embra_swarm::proto::KindDecl { name: kind.to_string(), may_send: embra_swarm::proto::Sender::Any as i32, expects_answer: false, max_bytes: 2048, meaning: "A kind the members agreed on.".to_string(), ordinal: 0, by: 0 });
                    if machine.control(Control::Ratify(embra_swarm::proto::RatifyFrame { proposal: None, frame: Some(next) })).await.is_ok() {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        waited.await.expect("a leader takes the version");
    }

    /// The documents of a kind in the epoch's ledger, as one machine's
    /// database holds them.
    fn kept(net: &crate::ledger::fake::Net, der: &[u8], collection: &str, kind: &str) -> Vec<serde_json::Value> {
        net.of(der, |db| db.collections.get(collection).map(|held| held.documents().into_iter().filter(|document| document["kind"] == kind).collect()).unwrap_or_default())
    }

    /// The versions of the frame that are records there: whose, and their
    /// place in that member's log. Who takes the lead writes a claim, which is
    /// a record as well.
    fn logged(net: &crate::ledger::fake::Net, der: &[u8], collection: &str) -> Vec<(u64, u64)> {
        let ratified = kept(net, der, collection, crate::ledger::KIND_LOG).into_iter().filter(|document| document["title"] == embra_swarm::frame::RATIFY);
        let mut found: Vec<(u64, u64)> = ratified.map(|document| (document["member"].as_u64().unwrap(), document["seq"].as_u64().unwrap())).collect();
        found.sort_unstable();
        found
    }

    /// Three machines in an epoch whose leader lost its ledger's directory
    /// behind a version of the frame, which every database has the record of,
    /// while no member's database reaches the leader's. Its service started
    /// twice since: the stream it begun anew holds its binding. The leader
    /// first.
    async fn with_a_lost_ledger(tag: &str, net: &crate::ledger::fake::Net) -> (Vec<Vec<u8>>, String, Vec<Machine>) {
        let (cas, mut machines) = formed_with_ledgers(tag, net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = crate::ledger::collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        ratified(&mut [&mut machines[0]], "challenge").await;
        for der in &ders {
            eventually("the version is a record of every database", || logged(net, der, &collection).len() == 1).await;
        }
        let former = machines.remove(0);
        let (mut port, mut dir) = (former.link_port, former.stop().await);
        net.of(&ders[0], crate::ledger::fake::State::lose_everything);
        for other in &ders[1..] {
            net.cut(&ders[0], other, true);
        }
        for start in ["the first", "a further"] {
            let mut back = Machine::start_with_ledger(dir, "Embra", &cas[0], port, net).await;
            back.until("the machine is in its epoch again", |s| s.epoch.as_ref().is_some_and(|held| held.id == epoch.id) && s.members.iter().filter(|row| row.link == MemberLink::Up as i32).count() == 2).await;
            eventually("its new stream is bound", || kept(net, &ders[0], &collection, crate::ledger::KIND_BINDING).len() == 1).await;
            tokio::time::sleep(crate::ledger::LOOK_EVERY * 6).await;
            assert_eq!(logged(net, &ders[0], &collection), [], "no member's database has told what it holds ({start} start)");
            if start == "a further" {
                machines.insert(0, back);
                return (ders, collection, machines);
            }
            (port, dir) = (back.link_port, back.stop().await);
        }
        unreachable!("the further start returns");
    }

    /// A ledger's directory that was lost is filled again from the members,
    /// and with it the records of this machine's own entries, in the stream it
    /// had. The stream that is begun then holds none of them: they were handed
    /// over again at the service's start, and every one was a record twice. So
    /// they wait until a member's database has told what it holds, over a
    /// further start of the service too, which finds the new stream there. Where
    /// the old stream's binding does not read here, and the ledger with it, its
    /// records say whose it is, each asked for by its id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_entry_is_one_record_after_the_ledgers_directory_was_lost() {
        let comes_back = async |tag: &str, unread: bool| {
            let net = crate::ledger::fake::Net::default();
            let (ders, collection, mut machines) = with_a_lost_ledger(tag, &net).await;
            if unread {
                let was = kept(&net, &ders[1], &collection, crate::ledger::KIND_LOG)[0]["_origin"].as_str().unwrap().to_string();
                net.of(&ders[0], |db| db.keeps_back = Some(format!("{was}.binding")));
            }
            for other in &ders[1..] {
                net.cut(&ders[0], other, false);
            }
            eventually("its new stream stands beside the one it had", || kept(&net, &ders[0], &collection, crate::ledger::KIND_BINDING).len() == 4).await;
            if !unread {
                machines[0].until("its ledger is open", |s| ledger_of(s).stand() == LedgerStand::Open).await;
            }
            // What is to be recorded from here on is.
            ratified(&mut machines.iter_mut().collect::<Vec<_>>(), "rejoinder").await;
            for der in &ders {
                eventually("the next version is a record of every database", || logged(&net, der, &collection).len() >= 2).await;
                let mut once = logged(&net, der, &collection);
                once.dedup();
                assert_eq!((once.len(), logged(&net, der, &collection).len()), (2, 2), "each entry once ({tag}): {:?}", kept(&net, der, &collection, crate::ledger::KIND_LOG));
            }
        };
        tokio::join!(comes_back("ledger-lost", false), comes_back("ledger-lost-unread", true));
    }

    /// What waits for a member's word is written before the ledger is frozen
    /// all the same. An end begins with a pause like any other, and behind it
    /// the ledger takes nothing more: a record twice, where the stream that was
    /// lost comes back, and not none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_waits_for_a_members_word_is_a_record_before_the_ledger_is_frozen() {
        let net = crate::ledger::fake::Net::default();
        let (ders, collection, mut machines) = with_a_lost_ledger("ledger-lost-paused", &net).await;
        let mut paused = false;
        for _ in 0..600 {
            for machine in machines.iter_mut() {
                paused = paused || machine.control(Control::Pause(true)).await.is_ok();
            }
            if paused {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(paused, "whoever leads pauses the epoch");
        eventually("its database is frozen", || net.of(&ders[0], |db| db.collections[&collection].frozen.is_some())).await;
        assert_eq!(logged(&net, &ders[0], &collection).len(), 1);
    }

    /// What settled while the epoch was paused is in the ledger once it goes
    /// on, a start of the service in between or not. A paused ledger takes no
    /// record, so the entry waited in the service alone; the start dropped it
    /// with the entries that were records already, and nothing handed it over
    /// again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_settled_in_a_pause_is_a_record_after_a_start_of_the_service() {
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-pause-start", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = crate::ledger::collection_of(&epoch.id);
        let der = cas[0].der();
        let logged = || -> Vec<u64> { net.of(&der, |db| db.collections.get(&collection).map(|held| held.documents().iter().filter(|document| document["kind"] == crate::ledger::KIND_LOG).filter_map(|document| document["seq"].as_u64()).collect()).unwrap_or_default()) };
        let ratify = |frame: Option<embra_swarm::proto::Frame>, kind: &str| {
            let mut next = frame.expect("the epoch's frame");
            next.kinds.push(embra_swarm::proto::KindDecl { name: kind.to_string(), may_send: embra_swarm::proto::Sender::Any as i32, expects_answer: false, max_bytes: 2048, meaning: "A kind the members agreed on.".to_string(), ordinal: 0, by: 0 });
            Control::Ratify(embra_swarm::proto::RatifyFrame { proposal: None, frame: Some(next) })
        };
        // One version before the pause, which is a record, and one in it.
        let before = machines[0].snapshot().await.frame;
        machines[0].control(ratify(before, "challenge")).await.unwrap();
        eventually("the first version is a record", || logged().len() == 1).await;
        machines[0].control(Control::Pause(true)).await.unwrap();
        machines[0].until("the ledger is paused", |s| ledger_of(s).stand() == LedgerStand::Paused).await;
        eventually("the database is frozen", || net.of(&der, |db| db.collections[&collection].frozen.is_some())).await;
        let before = machines[0].snapshot().await.frame;
        machines[0].control(ratify(before, "rejoinder")).await.unwrap();
        for machine in machines.iter_mut() {
            machine.until("the second version is every member's", |s| s.frame.as_ref().is_some_and(|frame| frame.kinds.iter().any(|kind| kind.name == "rejoinder"))).await;
        }
        assert_eq!(logged().len(), 1, "a paused ledger takes none");

        let former = machines.remove(0);
        let (port, dir) = (former.link_port, former.stop().await);
        let mut back = Machine::start_with_ledger(dir, "Embra", &cas[0], port, &net).await;
        back.until("the machine is in its paused epoch again, both members linked", |s| {
            s.epoch.as_ref().is_some_and(|held| held.id == epoch.id) && ledger_of(s).stand() == LedgerStand::Paused && s.members.iter().filter(|row| row.link == MemberLink::Up as i32).count() == 2
        })
        .await;
        assert_eq!(logged().len(), 1);
        back.control(Control::Pause(false)).await.unwrap();
        back.until("the ledger is open again", |s| ledger_of(s).stand() == LedgerStand::Open).await;
        eventually("the version of the pause is a record too", || logged().len() == 2).await;
        net.of(&der, |db| assert!(!db.refused.iter().any(|(_, code)| code == "DOCUMENT_CONFLICT"), "no record is written twice: {:?}", db.refused));
    }

    /// A machine that was away while the epoch ended learns the end when
    /// it is back, seals where the others sealed, and sets aside the record
    /// it wrote that reached none of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_that_was_away_seals_where_the_others_did_and_sets_its_late_record_aside() {
        use crate::ledger::collection_of;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-away", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        // A record in the epoch's first moment waits for its stream's
        // binding: the binding is the stream's first record.
        let mut first = machines[2].append("finding", "Read by all", "").await;
        for _ in 0..600 {
            if first.as_ref().is_err_and(|why| why == crate::ledger::NOT_BOUND) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                first = machines[2].append("finding", "Read by all", "").await;
            }
        }
        let first = first.unwrap();
        assert_eq!(first.oseq, 2, "after its stream's binding");
        eventually("the record reached every database", || {
            ders.iter().all(|der| net.of(der, |db| db.collections.get(&collection).is_some_and(|held| held.documents().iter().any(|document| document["_id"] == first.id.as_str()))))
        })
        .await;

        // The third machine's database reaches no other, its intelligence
        // writes a record, and its service stops.
        net.cut(&ders[2], &ders[0], true);
        net.cut(&ders[2], &ders[1], true);
        let late = machines[2].append("finding", "Read by none", "").await.unwrap();
        let away = machines.pop().unwrap();
        let (port, dir) = (away.link_port, away.stop().await);
        machines[0].until("the third machine is not linked", |s| s.members[2].link != MemberLink::Up as i32).await;

        // The two that are left end the epoch. The leader waits until it
        // hears the third no longer, and is asked again until then.
        let mut asked = 0;
        loop {
            asked += 1;
            assert!(asked < 30, "the close was refused every time");
            assert_eq!(machines[0].control(end("Two archives are mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
            // The end is written and settled, or the close is refused.
            let said = machines[0].until("the close is over", |s| s.phase == Phase::Ended as i32 || !ledger_of(s).refused.is_empty()).await;
            if said.phase == Phase::Ended as i32 {
                break;
            }
            assert!(ledger_of(&said).refused.contains("Cerulean"), "the member it waited for is named: {}", ledger_of(&said).refused);
        }
        for machine in machines.iter_mut() {
            machine.until("the ledger is sealed", |s| ledger_of(s).stand() == LedgerStand::Sealed).await;
        }
        eventually("the two databases took the seal", || ders[..2].iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_some()))).await;
        let digest = net.of(&ders[0], |db| db.collections[&collection].sealed.clone().unwrap().digest);
        assert!(net.of(&ders[0], |db| db.collections[&collection].documents().iter().all(|document| document["_id"] != late.id.as_str())), "the late record reached nobody");
        assert!(net.of(&ders[2], |db| db.collections[&collection].sealed.is_none() && db.collections[&collection].sealing.is_none()));

        // The third machine is back, and its database reaches the others.
        net.cut(&ders[2], &ders[0], false);
        net.cut(&ders[2], &ders[1], false);
        let mut back = Machine::start_with_ledger(dir, "Cerulean", &cas[2], port, &net).await;
        back.until("the machine that was away holds the epoch as over, its ledger sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        eventually("its database took the seal", || net.of(&ders[2], |db| db.collections[&collection].sealed.is_some())).await;
        net.of(&ders[2], |db| {
            let held = &db.collections[&collection];
            assert_eq!(held.sealed.as_ref().unwrap().digest, digest, "the same seal");
            assert_eq!(held.discarded.iter().map(|document| document["_id"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>(), std::slice::from_ref(&late.id), "its late record is set aside, and kept");
        });
        let all: Vec<Vec<serde_json::Value>> = ders.iter().map(|der| net.of(der, |db| db.collections[&collection].documents())).collect();
        assert!(all[1] == all[0] && all[2] == all[0], "every database holds the same records");
        assert_eq!(back.ledger(ledger_ask::Ask::Status(true)).await.status.unwrap().set_aside, 1);
    }

    /// One machine is cut off; the two that are left end the epoch and put
    /// it away, and the leader stops. The machine that was cut off is back
    /// and reaches no member's service in that epoch: nobody tells it the
    /// end. Its ledger database reads the seal at the survivor's, and its
    /// service takes the end from what the seal says. It seals where they
    /// sealed, sets its late record aside, and the epoch begins nowhere
    /// again: the survivor stays in none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_that_returns_after_the_epoch_was_put_away_takes_the_end_from_the_survivors_ledger() {
        use crate::ledger::collection_of;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-put-away", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        eventually("every stream is bound", || {
            ders.iter().all(|der| net.of(der, |db| db.collections.get(&collection).is_some_and(|held| held.documents().iter().filter(|document| document["kind"] == crate::ledger::KIND_BINDING).count() == 3)))
        })
        .await;
        // The third machine is cut off: its database reaches no other, it
        // writes a record, and its service stops.
        net.cut(&ders[2], &ders[0], true);
        net.cut(&ders[2], &ders[1], true);
        let late = machines[2].append("finding", "Read by none", "").await.unwrap();
        let away = machines.pop().unwrap();
        let (port, dir) = (away.link_port, away.stop().await);
        machines[0].until("the third machine is not linked", |s| s.members[2].link != MemberLink::Up as i32).await;
        // The two that are left end the epoch, asked again until the
        // leader hears the third no longer.
        let mut asked = 0;
        loop {
            asked += 1;
            assert!(asked < 30, "the close was refused every time");
            assert_eq!(machines[0].control(end("Two archives are mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
            let said = machines[0].until("the close is over", |s| s.phase == Phase::Ended as i32 || !ledger_of(s).refused.is_empty()).await;
            if said.phase == Phase::Ended as i32 {
                break;
            }
        }
        machines[1].until("the survivor's ledger is sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        eventually("the two databases took the seal", || ders[..2].iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_some()))).await;
        let digest = net.of(&ders[1], |db| db.collections[&collection].sealed.clone().unwrap().digest);
        let ended_at = machines[1].snapshot().await.epoch.unwrap().ended_ms;
        // Both put the epoch away, and the leader stops for good.
        for machine in machines.iter_mut() {
            assert_eq!(machine.control(Control::Dismiss(true)).await.unwrap(), "The epoch is put away.");
            machine.until("in no epoch", |s| s.phase == Phase::Idle as i32 && s.epoch.is_none()).await;
        }
        let survivor = machines.pop().unwrap();
        drop(machines);
        net.of(&ders[0], |db| db.down = Some("the leader stopped".to_string()));

        // The third machine is back. Its database reaches the survivor's.
        net.cut(&ders[2], &ders[1], false);
        let mut back = Machine::start_with_ledger(dir, "Cerulean", &cas[2], port, &net).await;
        let first = back.snapshot().await;
        assert!(first.phase != Phase::Ended as i32 && ledger_of(&first).stand() != LedgerStand::Sealed, "by what it knows, the epoch runs: {:?}", Phase::try_from(first.phase));
        // The seal is read at once, and is taken only after a takeover's
        // time: a member that is there would tell the end sooner. Until
        // then nothing of this machine's ledger is sealed.
        eventually("the survivor's seal is read", || net.of(&ders[2], |db| db.peers.len() == 2)).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let waiting = back.snapshot().await;
        assert!(waiting.phase != Phase::Ended as i32, "not at once");
        assert!(net.of(&ders[2], |db| db.collections[&collection].sealed.is_none() && db.collections[&collection].sealing.is_none() && !db.made.iter().any(|made| made == "seal")), "and nothing is sealed before");
        let over = back.until("the machine that was away holds the epoch as over, its ledger sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        let line = over.epoch.unwrap();
        assert_eq!((line.end(), line.reason.as_str(), line.ended_ms), (Outcome::Satisfied, "Two archives are mapped.", ended_at), "the end, its words and its time are the leader's");
        assert!(over.can.iter().any(|can| can == "dismiss"));
        eventually("its database took the seal", || net.of(&ders[2], |db| db.collections[&collection].sealed.is_some())).await;
        net.of(&ders[2], |db| {
            let held = &db.collections[&collection];
            assert_eq!(held.sealed.as_ref().unwrap().digest, digest, "the survivor's seal");
            assert_eq!(held.discarded.iter().map(|document| document["_id"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>(), std::slice::from_ref(&late.id), "its late record is set aside");
        });
        let (theirs, mine) = (net.of(&ders[1], |db| db.collections[&collection].documents()), net.of(&ders[2], |db| db.collections[&collection].documents()));
        assert_eq!(mine, theirs, "the same records as the survivor's");
        // The epoch began nowhere again: the survivor is in none, and its ledger is as it sealed it.
        let mut survivor = survivor;
        let idle = survivor.snapshot().await;
        assert!(idle.phase == Phase::Idle as i32 && idle.epoch.is_none(), "the survivor stays in no epoch");
        assert_eq!(net.of(&ders[1], |db| db.collections[&collection].sealed.clone().unwrap().digest), digest);
        // Its service starts again: the end it took is its store's to say,
        // from the service's first word.
        let (port, dir) = (back.link_port, back.stop().await);
        assert!(dir.join(hex_of(&epoch.id)).join("end").exists(), "the store kept the end");
        let mut again = Machine::start_with_ledger(dir, "Cerulean", &cas[2], port, &net).await;
        let first = again.snapshot().await;
        assert_eq!(Phase::try_from(first.phase), Ok(Phase::Ended), "over from its first word");
        let line = first.epoch.unwrap();
        assert_eq!((line.end(), line.reason.as_str(), line.ended_ms), (Outcome::Satisfied, "Two archives are mapped.", ended_at));
        // Put away there too, the machine is free.
        assert_eq!(again.control(Control::Dismiss(true)).await.unwrap(), "The epoch is put away.");
    }

    /// A machine whose logs said the epoch's end, and whose ledger is
    /// sealed, starts again without what its store kept of what is
    /// settled, and alone: the seal in its own database says the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_that_starts_again_knowing_less_holds_the_epoch_as_over_by_its_own_sealed_ledger() {
        use crate::ledger::collection_of;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-own-seal", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        for machine in machines.iter_mut() {
            machine.until("the epoch ended and its ledger is sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        }
        eventually("every database took the seal", || ders.iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_some()))).await;
        let ended_at = machines[2].snapshot().await.epoch.unwrap().ended_ms;
        // Every service stops, and every database. The third machine
        // starts again alone: its store holds no word of what was settled
        // and none of the end, and its database, started again too, holds
        // nothing it once read of the others'.
        let away = machines.pop().unwrap();
        let (port, dir) = (away.link_port, away.stop().await);
        drop(machines);
        for der in &ders[..2] {
            net.of(der, |db| db.down = Some("the machine is stopped".to_string()));
        }
        net.of(&ders[2], |db| db.started_again());
        let kept = dir.join(hex_of(&epoch.id));
        let _ = std::fs::remove_file(kept.join("settled"));
        assert!(!kept.join("end").exists(), "its logs said the end: it took none from a ledger");
        let mut alone = Machine::start_with_ledger(dir, "Cerulean", &cas[2], port, &net).await;
        let over = alone.until("the epoch is over by its own ledger's seal", |s| s.phase == Phase::Ended as i32).await;
        let line = over.epoch.unwrap();
        assert_eq!((line.end(), line.reason.as_str(), line.ended_ms), (Outcome::Satisfied, "Every archive is mapped.", ended_at));
        assert_eq!(ledger_of(&alone.snapshot().await).stand(), LedgerStand::Sealed);
        assert!(ders[..2].iter().all(|der| net.of(der, |db| db.down.is_some())), "no other database said it");
    }

    /// A machine that was no member reads a sealed ledger only with its
    /// holder's grant: its database is refused by the holder's until the
    /// holder's operator grants the ledger, and then holds the same
    /// records under the same seal. A ledger is granted once it is sealed,
    /// and to a machine the holder was paired with.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sealed_ledger_is_read_by_another_machine_with_its_holders_grant_and_not_without() {
        use crate::ledger::collection_of;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-grant", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        let share = |machine: &str, at: Option<u16>| LedgerShare {
            epoch_id: epoch.id.clone(),
            machine: machine.to_string(),
            at: at.map(|port| Endpoint { ip: vec![127, 0, 0, 1], scope: 0, port: u32::from(port) }),
        };
        let mut written = machines[1].append("finding", "What was found", "").await;
        for _ in 0..600 {
            if written.as_ref().is_err_and(|why| why == crate::ledger::NOT_BOUND) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                written = machines[1].append("finding", "What was found", "").await;
            }
        }
        written.unwrap();
        // A fourth machine, in no epoch, with a database of its own.
        let delta = Ca::new("Delta");
        let dir = std::env::temp_dir().join(format!("embra-swarmd-ledger-grant-Delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut fourth = Machine::start_with_ledger(dir, "Delta", &delta, 0, &net).await;
        let fourth_port = fourth.link_port;

        // A ledger that is not sealed is granted to nobody, and no machine
        // the holder was not paired with is granted one.
        eventually("the holder's database has the collection", || net.of(&ders[0], |db| db.collections.contains_key(&collection))).await;
        let early = machines[0].ledger(ledger_ask::Ask::Grant(share("Aspen", None))).await;
        assert!(!early.ok && early.said == "that epoch's ledger is not sealed here: a ledger is granted once it is", "{}", early.said);
        let stranger = machines[0].ledger(ledger_ask::Ask::Grant(share("Delta", Some(fourth_port)))).await;
        assert!(!stranger.ok && stranger.said == "this machine was paired with no machine named Delta", "{}", stranger.said);
        let own = machines[1].ledger(ledger_ask::Ask::Fetch(share("Embra", None))).await;
        assert!(!own.ok && own.said == "this machine keeps that epoch's ledger as a member of it: it is read from the members", "{}", own.said);
        let unknown = machines[0].ledger(ledger_ask::Ask::Grant(LedgerShare { epoch_id: vec![7; 16], ..share("Aspen", None) })).await;
        assert!(!unknown.ok && unknown.said == "this machine holds no ledger of that epoch", "{}", unknown.said);
        for asked in [ledger_ask::Ask::Grant(LedgerShare { epoch_id: vec![7; 15], ..share("Aspen", None) }), ledger_ask::Ask::Fetch(LedgerShare { epoch_id: Vec::new(), ..share("Aspen", None) })] {
            let short = machines[0].ledger(asked).await;
            assert!(!short.ok && short.said == "an epoch is named by its id", "{}", short.said);
        }

        // The epoch ends, its ledger is sealed, and its leader puts it away.
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        for machine in machines.iter_mut() {
            machine.until("the epoch ended and its ledger is sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        }
        eventually("every database took the seal", || ders.iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_some()))).await;
        let sealed = net.of(&ders[0], |db| (db.collections[&collection].sealed.clone().unwrap().digest, db.collections[&collection].documents()));
        machines[0].control(Control::Dismiss(true)).await.unwrap();
        machines[0].until("in no epoch", |s| s.phase == Phase::Idle as i32).await;

        // The holder and the fourth machine are paired: an invitation whose
        // code both operators confirm, and no epoch comes of it.
        fourth.control(Control::Open(true)).await.unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Address(Endpoint { ip: vec![127, 0, 0, 1], scope: 0, port: u32::from(fourth_port) })) }];
        machines[0].control(Control::Form(FormEpoch { name: "census".to_string(), goal: "Count the archives.".to_string(), bound: 12, frame: None, invite })).await.unwrap();
        let asked = machines[0].until("a code for the fourth machine", |s| s.invitations.first().is_some_and(|row| row.asks_code)).await;
        let theirs = fourth.until("the fourth machine's code", |s| s.invitations.first().is_some_and(|row| row.asks_code)).await;
        fourth.control(Control::Confirm(ConfirmCode { peer: theirs.invitations[0].peer.clone(), same: true })).await.unwrap();
        machines[0].control(Control::Confirm(ConfirmCode { peer: asked.invitations[0].peer.clone(), same: true })).await.unwrap();
        fourth.until("the charter is before the fourth machine", |s| s.can.iter().any(|can| can == "accept")).await;
        machines[0].control(Control::Withdraw("no epoch after all".to_string())).await.unwrap();
        machines[0].until("nothing is formed", |s| s.phase == Phase::Idle as i32).await;
        fourth.until("nothing is formed there", |s| s.phase == Phase::Idle as i32).await;

        // Without a grant: the fourth machine asks, and is served nothing.
        let fetched = fourth.ledger(ledger_ask::Ask::Fetch(share("Embra", Some(machines[0].link_port)))).await;
        assert!(fetched.ok && fetched.said == "That epoch's ledger is read from Embra: it is here once that machine serves it.", "{}", fetched.said);
        tokio::time::sleep(crate::ledger::LOOK_EVERY * 6).await;
        net.of(&delta.der(), |db| {
            let held = &db.collections[&collection];
            assert!(held.documents().is_empty() && held.sealed.is_none() && held.sealing.is_none(), "nothing of the ledger is here");
            let (wanted, _) = &db.peers[&crate::ledger::peer_name(&ders[0])];
            assert_eq!(wanted.shares[&collection], (false, true), "read, and served nothing");
        });
        assert!(net.of(&ders[0], |db| !db.peers.contains_key(&crate::ledger::peer_name(&delta.der()))), "the holder knows no such peer");
        let held = fourth.ledger(ledger_ask::Ask::Query(LedgerQuery { epoch_id: epoch.id.clone(), with_the_services_own: true, limit: 100, ..LedgerQuery::default() })).await;
        assert!(held.ok && held.records.is_empty(), "{}", held.said);
        assert!(held.status.as_ref().is_some_and(|status| !status.sealed && status.seal_digest.is_empty() && status.epoch_id == epoch.id), "where it stands goes with the records: nothing sealed here yet");

        // A fetch that was cut between the collection's making and its enabling is made to its end by the next one.
        net.of(&delta.der(), |db| db.half_made.insert(collection.clone()));
        let again = fourth.ledger(ledger_ask::Ask::Fetch(share("Embra", Some(machines[0].link_port)))).await;
        assert!(again.ok && net.of(&delta.der(), |db| db.half_made.is_empty()), "{}", again.said);

        // With the holder's grant it is served the ledger, and seals as the holder did.
        let granted = machines[0].ledger(ledger_ask::Ask::Grant(share("Delta", Some(fourth_port)))).await;
        assert!(granted.ok && granted.said == "Delta may read that epoch's ledger from this machine.", "{}", granted.said);
        net.of(&ders[0], |db| assert_eq!(db.peers[&crate::ledger::peer_name(&delta.der())].0.shares[&collection], (true, false), "served, and read for nothing"));
        eventually("the fourth machine's database took the holder's seal", || net.of(&delta.der(), |db| db.collections[&collection].sealed.is_some())).await;
        let theirs = net.of(&delta.der(), |db| (db.collections[&collection].sealed.clone().unwrap().digest, db.collections[&collection].documents()));
        assert_eq!(theirs, sealed, "one digest, the same records");
        // The records, as a machine that holds no charter of the epoch reads them.
        let read = fourth.ledger(ledger_ask::Ask::Query(LedgerQuery { epoch_id: epoch.id.clone(), limit: 100, ..LedgerQuery::default() })).await;
        assert_eq!(read.records.iter().map(|record| (record.title.as_str(), record.member, record.bound, record.settled)).collect::<Vec<_>>(), [("What was found", 1, false, true)], "{}", read.said);
        // The seal goes with the records (the swarm tracker's #64).
        assert_eq!(read.status.as_ref().map(|status| (status.sealed, status.seal_digest.clone())), Some((true, sealed.0.clone())), "the holder's seal, as this database took it");
        let none = fourth.ledger(ledger_ask::Ask::Query(LedgerQuery { epoch_id: vec![7; 16], limit: 100, ..LedgerQuery::default() })).await;
        assert!(!none.ok && none.said == "this machine holds no ledger of that epoch", "{}", none.said);
        let status = fourth.ledger(ledger_ask::Ask::Status(true)).await.status.unwrap();
        assert_eq!(status.held, std::slice::from_ref(&epoch.id), "the ledger it holds");
        assert_eq!(
            status.held_ledgers.iter().map(|held| (held.epoch_id.clone(), held.database.as_str(), held.sealed, held.seal_digest.clone())).collect::<Vec<_>>(),
            [(epoch.id.clone(), "", true, sealed.0.clone())],
            "and where it stands"
        );
        // The database's own list says that it was fetched: nothing else is ever sealed so.
        let listed = net.of(&delta.der(), |db| db.collections[crate::ledger::FETCHED].documents().iter().map(|document| document["collection"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>());
        assert_eq!(listed, std::slice::from_ref(&collection));
        assert!(net.of(&ders[1], |db| !db.collections.contains_key(crate::ledger::FETCHED)), "a member fetched none, and has no such list");
        // A machine that put the epoch away keeps its ledger as a member's: it is not fetched over it.
        let again = machines[0].ledger(ledger_ask::Ask::Fetch(share("Delta", Some(fourth_port)))).await;
        assert!(!again.ok && again.said == "this machine keeps that epoch's ledger as a member of it: it is read from the members", "{}", again.said);
        // The members' ledgers are as they were.
        assert_eq!(net.of(&ders[1], |db| db.collections[&collection].sealed.clone().unwrap().digest), sealed.0);
        // The fourth machine holds a sealed ledger now, and grants it on:
        // the machine it reads it from is then served it too.
        let onward = fourth.ledger(ledger_ask::Ask::Grant(share("Embra", Some(machines[0].link_port)))).await;
        assert!(onward.ok, "{}", onward.said);
        net.of(&delta.der(), |db| assert_eq!(db.peers[&crate::ledger::peer_name(&ders[0])].0.shares[&collection], (true, true), "read as before, and served"));
    }

    /// A member whose ledger database does not answer holds the close: the
    /// leader's word is not written, the epoch's line names the member,
    /// and the epoch stays paused. With the database back, the leader ends
    /// the epoch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_whose_ledger_database_does_not_answer_is_named_and_the_epoch_stays_paused() {
        use crate::ledger::collection_of;
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = formed_with_ledgers("ledger-down", &net).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        eventually("every database has the collection", || ders.iter().all(|der| net.of(der, |db| db.collections.contains_key(&collection)))).await;
        net.of(&ders[2], |db| db.down = Some("the test stopped it".to_string()));
        let status = machines[2].ledger(ledger_ask::Ask::Status(true)).await.status.unwrap();
        assert!(status.kept && status.database.contains("the test stopped it"), "its own service says why: {status:?}");

        eventually("the leader wrote its key: its own stream is bound", || own_stream_is_bound(&net, &ders[0], &collection)).await;
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap_err(), "the epoch's end is on its way: its ledger is closed first");
        let refused = machines[0].until("the close is refused", |s| !ledger_of(s).refused.is_empty()).await;
        assert_eq!(ledger_of(&refused).refused, "The epoch's end was not written: the ledger of Cerulean was not gathered in time. The epoch stays paused: end it again, or resume it.");
        let line = refused.epoch.unwrap();
        assert!(line.paused && line.end() == Outcome::Unspecified && refused.phase == Phase::Paused as i32);
        // A database that does not answer is asked how it stands at each
        // look, and is asked to be nothing: what it is is not known. This
        // test stops the database at no chosen place, so the first call
        // it did not answer may be one of a look under way (the test
        // below makes it a record's write).
        let asked = net.of(&ders[2], |db| db.asked_while_down.clone());
        assert!(asked.len() >= 10, "asked at each look while the close waited, ten calls at least, and there were {}: {asked:?}", asked.len());
        assert!(asked_only_how_it_stands(&asked), "{asked:?}");
        assert!(net.of(&ders[0], |db| db.collections[&collection].sealed.is_none()));

        net.of(&ders[2], |db| db.down = None);
        eventually("the database that is back is frozen under the pause", || net.of(&ders[2], |db| db.collections[&collection].frozen.is_some())).await;

        // The leader's own database stops answering: what it held when it
        // was last seen is no ground for an end. The leader names itself.
        net.of(&ders[0], |db| db.down = Some("the test stopped it".to_string()));
        tokio::time::sleep(crate::ledger::LOOK_EVERY * 3).await;
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        let refused = machines[0].until("the close is refused again", |s| !ledger_of(s).refused.is_empty()).await;
        assert_eq!(ledger_of(&refused).refused, "The epoch's end was not written: the ledger of Embra was not gathered in time. The epoch stays paused: end it again, or resume it.");
        net.of(&ders[0], |db| db.down = None);
        eventually("the leader's service sees its database again", || net.of(&ders[0], |db| db.asked_while_down.len() >= 2)).await;
        tokio::time::sleep(crate::ledger::LOOK_EVERY * 3).await;

        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), embra_swarm::node::CLOSING);
        for machine in machines.iter_mut() {
            machine.until("the epoch ended and its ledger is sealed", |s| s.phase == Phase::Ended as i32 && ledger_of(s).stand() == LedgerStand::Sealed).await;
        }
        eventually("every database took the seal", || ders.iter().all(|der| net.of(der, |db| db.collections[&collection].sealed.is_some()))).await;
    }

    /// A database that stops answering in the middle of a look. The call
    /// that look was at is the first it does not answer, whatever it is,
    /// and from the next look on the database is asked how it stands and
    /// nothing else. Twice here.
    ///
    /// First at the first record its service writes into it, this
    /// machine's binding. Held: the write is not tried again while the
    /// database does not answer; the freeze that the epoch's pause asks
    /// for meanwhile is not asked of it; once it answers it is frozen
    /// under the pause; and after the resume every member's database
    /// holds the record that was under way. The keeper holds no stand at
    /// this stop (the member tells none of a database it has not seen),
    /// and the binding comes back because the keeper asks for it again
    /// (`Said::Unbound`): neither is held here.
    ///
    /// Then at the freeze a second pause asks for, a stand the keeper
    /// keeps when its call is not answered. Held: the freeze is asked for
    /// at no later look while the database does not answer, and the
    /// database is frozen once it does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_database_that_stops_in_the_middle_of_a_look_is_asked_how_it_stands_from_the_next_look_on() {
        use crate::ledger::{collection_of, KIND_BINDING};
        let net = crate::ledger::fake::Net::default();
        let (cas, mut machines) = started_with_ledgers("ledger-down-mid-look", &net).await;
        let ders: Vec<Vec<u8>> = cas.iter().map(Ca::der).collect();
        net.of(&ders[2], |db| db.stops_at = Some(("insert", "the test stopped it at a write".to_string())));
        form(&mut machines).await;
        let epoch = machines[0].snapshot().await.epoch.unwrap();
        let collection = collection_of(&epoch.id);
        eventually("the database stopped at the first record written into it", || net.of(&ders[2], |db| db.down.is_some())).await;
        let bindings = |der: &[u8]| net.of(der, |db| db.collections.get(&collection).map_or(0, |held| held.documents().iter().filter(|document| document["kind"] == KIND_BINDING).count()));
        assert!(!own_stream_is_bound(&net, &ders[2], &collection), "the record it stopped at is not in it");

        // The leader pauses the epoch's work meanwhile: a paused member's
        // ledger is frozen, and this one's cannot be asked.
        eventually("the leader wrote its key: its own stream is bound", || own_stream_is_bound(&net, &ders[0], &collection)).await;
        machines[0].control(Control::Pause(true)).await.unwrap();
        eventually("the two databases that answer are frozen under the pause", || ders[..2].iter().all(|der| net.of(der, |db| db.collections.get(&collection).is_some_and(|held| held.frozen.is_some())))).await;
        eventually("the database that does not answer is asked look after look", || net.of(&ders[2], |db| db.asked_while_down.len() >= 10)).await;
        let asked = net.of(&ders[2], |db| db.asked_while_down.clone());
        assert_eq!(asked[0], "insert", "the call the look was at when the database stopped: {asked:?}");
        assert!(asked_only_how_it_stands(&asked), "from the next look on it is asked how it stands, and nothing else: {asked:?}");

        net.of(&ders[2], |db| db.down = None);
        eventually("the database that is back is frozen under the pause", || net.of(&ders[2], |db| db.collections[&collection].frozen.is_some())).await;

        // The work goes on. Every member's database comes to hold the
        // record that was under way, beside the two others' bindings.
        machines[0].control(Control::Pause(false)).await.unwrap();
        for der in &ders {
            eventually("every stream's binding is in every database", || bindings(der) == 3).await;
        }
        eventually("the database is open again", || net.of(&ders[2], |db| db.collections[&collection].frozen.is_none())).await;

        // The second time it stops at the call that makes it something:
        // the freeze of a second pause.
        net.of(&ders[2], |db| {
            db.asked_while_down.clear();
            db.stops_at = Some(("freeze", "the test stopped it at the freeze".to_string()));
        });
        machines[0].control(Control::Pause(true)).await.unwrap();
        eventually("the database stopped at the freeze the pause asks for", || net.of(&ders[2], |db| db.down.is_some())).await;
        eventually("the database that does not answer is asked look after look", || net.of(&ders[2], |db| db.asked_while_down.len() >= 10)).await;
        let asked = net.of(&ders[2], |db| db.asked_while_down.clone());
        assert_eq!(asked[0], "freeze", "the call the look was at when the database stopped: {asked:?}");
        assert!(asked_only_how_it_stands(&asked), "the freeze is asked for at no later look: {asked:?}");
        net.of(&ders[2], |db| db.down = None);
        eventually("the database that is back is frozen under the second pause", || net.of(&ders[2], |db| db.collections[&collection].frozen.is_some())).await;
    }

    /// A service that keeps no ledger says so, and ends its epoch as
    /// before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_keeps_no_ledger_says_so_and_writes_no_record() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("no-ledger", name, ca).await);
        }
        form(&mut machines).await;
        assert!(machines[0].snapshot().await.epoch.unwrap().ledger.is_none(), "the epoch's line says nothing of a ledger");
        assert_eq!(machines[0].append("decision", "x", "").await.unwrap_err(), "this instance's swarm service keeps no ledger");
        let asked = machines[0].ledger(ledger_ask::Ask::Query(LedgerQuery::default())).await;
        assert!(!asked.ok && asked.said == "this instance's swarm service keeps no ledger");
        let status = machines[0].ledger(ledger_ask::Ask::Status(true)).await;
        assert!(status.ok && !status.status.unwrap().kept);
        assert_eq!(machines[0].control(end("Every archive is mapped.")).await.unwrap(), "The epoch ends once a majority holds this.");
    }

    #[derive(Clone)]
    struct Sink(&'static std::sync::Mutex<Vec<u8>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Sink {
            self.clone()
        }
    }

    /// The services' log in this test process, written by one global
    /// subscriber installed on first use: a subscriber scoped to one test
    /// misses a line whose callsite another test's thread hit first. A test
    /// finds its own lines by its epoch's id.
    fn service_log() -> &'static std::sync::Mutex<Vec<u8>> {
        static SINK: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            let subscriber = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::new("embra_swarmd=info")).with_writer(Sink(&SINK)).with_ansi(false).finish();
            tracing::subscriber::set_global_default(subscriber).expect("the test process has no other global subscriber");
        });
        &SINK
    }

    /// What a service says of an epoch reaches its log: each of the two
    /// services says that the epoch runs, by its name and its id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_epochs_events_reach_the_services_log() {
        let log = service_log();
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("log", name, ca).await);
        }
        form(&mut machines).await;
        let id = machines[0].snapshot().await.epoch.expect("the epoch").id;
        let runs = format!("the epoch atlas ({}) runs", crate::store::hex(&id));
        let said = |what: &str| {
            let written = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
            let at = written.find(&runs);
            at.map_or(0, |at| written[at..].lines().take(3).filter(|line| line.contains(what)).count())
        };
        tokio::time::timeout(WITHIN, async {
            while said(&runs) < 1 || said("term 1: Embra leads") < 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("a service says \"{runs}\" in its log, and who leads by the charter's name"));
    }

    /// Three services form an epoch over TLS links alone and pass a task:
    /// the member it names is handed it, its report reaches the leader,
    /// and a watcher of the third is told of both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_services_form_an_epoch_and_pass_a_task() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen"), Ca::new("Cerulean")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen", "Cerulean"].iter().zip(&cas) {
            machines.push(Machine::start("task", name, ca).await);
        }
        let first = machines[0].snapshot().await;
        assert_eq!(first.phase, Phase::Idle as i32, "a service with its certificate and its brain is in no epoch");
        let mut watched = machines[2].client.watch(WatchRequest {}).await.unwrap().into_inner();
        let Some(watch_frame::Frame::Snapshot(_)) = watched.message().await.unwrap().and_then(|frame| frame.frame) else { panic!("a watcher is sent the state first") };

        form(&mut machines).await;
        let leader = machines[0].snapshot().await;
        assert_eq!(leader.epoch.as_ref().map(|epoch| (epoch.name.as_str(), epoch.leader, epoch.term)), Some(("atlas", 0, 1)));
        assert_eq!(leader.members.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(), ["Embra", "Aspen", "Cerulean"]);

        let sent = machines[0].client.send(SendRequest { kind: "task".to_string(), to: vec![1], re: None, payload: b"Compare the two archives.".to_vec() }).await.unwrap().into_inner();
        assert_eq!(sent.refused, "");
        let task = sent.at.expect("the task's place in the leader's log");
        let delivery = machines[1].handed("the task", |down| if let brain_down::Down::Delivery(delivery) = down { Some(delivery) } else { None }).await;
        assert_eq!((delivery.at, delivery.author.as_str()), (Some(task), "Embra"));
        let body = delivery.body.unwrap();
        assert_eq!((body.kind.as_str(), body.payload.as_slice(), body.to.as_slice()), ("task", &b"Compare the two archives."[..], &[1][..]));
        machines[1].up.send(BrainUp { up: Some(brain_up::Up::Ack(task)) }).await.unwrap();

        let report = SendRequest { kind: "report".to_string(), to: vec![0], re: Some(task), payload: b"They differ in three places.".to_vec() };
        let reported = machines[1].client.send(report).await.unwrap().into_inner().at.expect("the report's place");
        let delivery = machines[0].handed("the report", |down| if let brain_down::Down::Delivery(delivery) = down { Some(delivery) } else { None }).await;
        assert_eq!((delivery.at, delivery.author.as_str(), delivery.body.unwrap().re), (Some(reported), "Aspen", Some(task)));

        // The third machine is named by neither: its brain is handed nothing, and its watcher sees both on the wire.
        let mut seen: Vec<EntryRef> = Vec::new();
        let told = tokio::time::timeout(WITHIN, async {
            while !(seen.contains(&task) && seen.contains(&reported)) {
                let frame = watched.message().await.unwrap().expect("the watcher's stream").frame;
                if let Some(watch_frame::Frame::Event(event)) = frame
                    && let Some(watch_event::Change::Entry(entry)) = event.change
                    && entry.work
                {
                    assert_eq!(entry.refused, "");
                    seen.extend(entry.at);
                }
            }
        });
        told.await.expect("the watcher is told of the task and the report");
        assert_eq!(machines[1].client.send(SendRequest { kind: "task".to_string(), to: vec![2], re: None, payload: Vec::new() }).await.unwrap().into_inner().refused, "the kind \"task\" is the leader's, and this instance does not lead");

        let health = machines[2].client.health_check(embra_common::proto::common::HealthCheckRequest {}).await.unwrap().into_inner();
        assert_eq!((health.service_name.as_str(), health.details.get("phase").map(String::as_str)), ("embra-swarmd", Some("running")));
    }

    /// The machine that begins an epoch holds it on its own disk before any
    /// other is handed the sealed charter: with the power gone between the two
    /// the members were in an epoch whose leader was in none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_members_are_handed_the_charter_once_the_leader_holds_it_on_its_disk() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen"), Ca::new("Cerulean")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen", "Cerulean"].iter().zip(&cas) {
            machines.push(Machine::start("charter-waits", name, ca).await);
        }
        let holds_nothing = store::seals_nothing_in_a_test(&machines[0].dir);
        std::fs::write(&holds_nothing, "").unwrap();
        // `begin` looks at the members while the leader's disk takes nothing, and gives it back.
        form(&mut machines).await;
        assert!(!holds_nothing.exists());
    }

    /// What a brain was handed of an epoch and did not take is of that
    /// epoch. A message is known by its author and its place in that
    /// member's log, which begins anew with each epoch: one of the next at
    /// such a place was taken for one the brain had, and never handed over
    /// for as long as the brain and the service ran.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn work_of_the_next_epoch_is_handed_over_whatever_was_left_of_the_one_before() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("next", name, ca).await);
        }
        form(&mut machines).await;
        let task = |body: &str| SendRequest { kind: "task".to_string(), to: vec![1], re: None, payload: body.as_bytes().to_vec() };
        let body_of = |down: brain_down::Down| if let brain_down::Down::Delivery(delivery) = down { delivery.body.map(|body| (delivery.at, body.payload)) } else { None };
        let left = machines[0].client.send(task("Compare the two archives.")).await.unwrap().into_inner().at;
        assert_eq!(machines[1].handed("the task", body_of).await.0, left);
        // Its brain takes it at no time: the epoch is over first.
        machines[0].control(Control::Void("The goal changed.".to_string())).await.unwrap();
        for machine in machines.iter_mut() {
            machine.until("the epoch is over", |s| s.phase == Phase::Ended as i32).await;
        }
        for machine in machines.iter_mut() {
            machine.control(Control::Dismiss(true)).await.unwrap();
        }
        let invite = vec![machines[1].reach()];
        let form = FormEpoch { name: "borealis".to_string(), goal: "Say where the two archives agree.".to_string(), bound: 12, frame: None, invite };
        machines[0].control(Control::Form(form)).await.unwrap();
        begin(&mut machines).await;
        let next = machines[0].client.send(task("Read the second archive.")).await.unwrap().into_inner().at;
        assert_eq!(next, left, "the same place, in another epoch's log");
        assert_eq!(machines[1].handed("the next epoch's task", body_of).await, (next, b"Read the second archive.".to_vec()));
    }

    /// A brain that holds all it may of what it did not take is told how
    /// many more there are as they come, though it is handed none of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_brain_that_holds_all_it_may_is_told_how_many_more_wait() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("more", name, ca).await);
        }
        form(&mut machines).await;
        for n in 0..260 {
            let finding = SendRequest { kind: "finding".to_string(), to: vec![1], re: None, payload: format!("Finding {n}.").into_bytes() };
            machines[0].client.send(finding).await.unwrap();
        }
        let four = |down: brain_down::Down| if let brain_down::Down::Waiting(waiting) = down { (waiting.others == 4).then_some(waiting.work) } else { None };
        assert_eq!(machines[1].handed("what waits", four).await, 0);
    }

    /// One address has a few handshakes at the links' port at once: a further
    /// caller from it is closed as it comes, and the few when their time is
    /// over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silent_callers_of_one_address_are_closed_past_a_few() {
        use tokio::io::AsyncReadExt as _;
        let machine = Machine::start("silent", "Embra", &Ca::new("Embra")).await;
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..10 {
            let mut call = tokio::net::TcpStream::connect(("127.0.0.1", machine.link_port)).await.unwrap();
            calls.spawn(async move {
                let _ = call.read(&mut [0u8; 1]).await;
                std::time::Instant::now()
            });
        }
        let mut closed = calls.join_all().await;
        closed.sort();
        let kept = closed[6] - closed[5];
        assert!(kept > Duration::from_secs(2), "six are closed at once, and four {kept:?} later");
    }

    /// A service that is stopped and started again is in its epoch from
    /// its store, links to the members again, and hands its brain what it
    /// had not acknowledged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_is_started_again_is_in_its_epoch() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("again", name, ca).await);
        }
        form(&mut machines).await;
        let sent = machines[0].client.send(SendRequest { kind: "task".to_string(), to: vec![1], re: None, payload: b"first".to_vec() }).await.unwrap().into_inner();
        let task = sent.at.unwrap();
        machines[1].handed("the task", |down| if let brain_down::Down::Delivery(delivery) = down { delivery.at } else { None }).await;

        // The second machine's service stops; its directory stays.
        let epoch = machines[1].snapshot().await.epoch.unwrap();
        let dir = machines.pop().unwrap().stop().await;
        machines[0].until("the leader hears it no longer", |s| s.members[1].link == MemberLink::Lost as i32).await;

        // What its store keeps is the charter as its leader sealed it: the
        // charter says it is sealed as a set, and the leader's certificate
        // key signed the answers. Without that word it is none to a
        // machine it is handed to.
        use embra_swarm::chain::X509;
        use embra_swarm::charter::{CharterView, NOT_THE_SET, Sealed};
        use embra_swarm::proto::SealedCharter;
        use prost::Message as _;
        let file = dir.join(hex_of(&epoch.id)).join("charter");
        let kept = SealedCharter::decode(std::fs::read(&file).unwrap().as_slice()).unwrap();
        assert!(CharterView::read(&kept.charter, &X509).unwrap().charter.sealed_as_a_set && kept.set.is_some());
        assert_eq!(Sealed::read(&kept, &X509).map(|sealed| sealed.members().count()).map_err(|fault| fault.0), Ok(2));
        let without = SealedCharter { set: None, ..kept };
        assert_eq!(Sealed::read(&without, &X509).unwrap_err().0, NOT_THE_SET);
        // A release before the set kept a charter without it: the service
        // that starts on such a directory is in its epoch all the same.
        std::fs::write(&file, without.encode_to_vec()).unwrap();
        let mut again = Machine::start_in(dir, "Aspen", &cas[1]).await;
        let delivery = again.handed("the task, again", |down| if let brain_down::Down::Delivery(delivery) = down { delivery.at } else { None }).await;
        assert_eq!(delivery, task, "what the brain did not acknowledge is handed over again");
        again.until("it is in its epoch and linked", |s| s.phase == Phase::Running as i32 && s.members.iter().any(|row| row.link == MemberLink::Up as i32)).await;
        machines[0].until("the leader hears it again", |s| s.members[1].link == MemberLink::Up as i32).await;
    }

    /// An epoch's machines all run one build, the one embrad hands each
    /// service (`--build`, `embra_swarm::builds`). Two services of two
    /// builds form nothing: the invited one refuses the charter before its
    /// soul is asked, and the inviter's row says both builds. A member
    /// whose service starts on another build is in no epoch and says why,
    /// and is in its epoch again once it starts on the epoch's build.
    #[tokio::test(flavor = "multi_thread")]
    async fn services_of_two_builds_form_nothing_and_a_start_on_another_build_takes_no_part() {
        let later = "0.37.0-phase2 ffffffffff";
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let dir = |name: &str| std::env::temp_dir().join(format!("embra-swarmd-builds-{name}-{}", std::process::id()));
        let mut machines = vec![Machine::start_of_build(dir("Embra"), "Embra", &cas[0], BUILD).await, Machine::start_of_build(dir("Aspen"), "Aspen", &cas[1], later).await];
        assert_eq!(machines[1].snapshot().await.this.unwrap().build, later, "the service runs the build it was handed");
        machines[1].control(Control::Open(true)).await.unwrap();
        let atlas = FormEpoch { name: "atlas".to_string(), goal: "Map the archives and say where they disagree.".to_string(), bound: 12, frame: None, invite: vec![machines[1].reach()] };
        machines[0].control(Control::Form(atlas)).await.unwrap();
        let asked = machines[0].until("a code", |s| s.invitations.first().is_some_and(|row| row.asks_code)).await;
        let theirs = machines[1].until("the invited machine's code", |s| s.invitations.first().is_some_and(|row| row.asks_code)).await;
        let inviter = theirs.invitations[0].peer.clone();
        machines[1].control(Control::Confirm(ConfirmCode { peer: inviter, same: true })).await.unwrap();
        machines[0].control(Control::Confirm(ConfirmCode { peer: asked.invitations[0].peer.clone(), same: true })).await.unwrap();
        let refused = embra_swarm::builds::not_this_build(BUILD, later);
        let mine = format!("this machine runs build {later}");
        machines[0]
            .until("the invited machine's row says its build", |s| s.invitations.first().is_some_and(|row| row.standing == InviteStanding::Failed as i32 && row.why.contains(&mine)))
            .await;
        let invited = machines[1].until("the invited machine is in nothing, and says why", |s| s.phase == Phase::Idle as i32 && s.note == refused).await;
        assert!(invited.charter.is_empty(), "no charter was before its soul");
        drop(machines);

        // A member that starts again on another build takes no part.
        let mut machines = vec![Machine::start("builds-again", "Embra", &cas[0]).await, Machine::start("builds-again", "Aspen", &cas[1]).await];
        form(&mut machines).await;
        let dir = machines.pop().unwrap().stop().await;
        let mut later_start = Machine::start_of_build(dir, "Aspen", &cas[1], later).await;
        let held = embra_swarm::builds::held_apart(BUILD, later);
        let said = later_start.until("in no epoch, saying why", |s| s.phase == Phase::Idle as i32 && s.this.as_ref().is_some_and(|this| this.not_taken_up == held)).await;
        assert!(said.epoch.is_none());
        let dir = later_start.stop().await;
        let mut again = Machine::start_of_build(dir, "Aspen", &cas[1], BUILD).await;
        again.until("in its epoch again", |s| s.phase == Phase::Running as i32 && s.this.as_ref().is_some_and(|this| this.not_taken_up.is_empty())).await;
    }

    /// A service whose store writes nothing says why on its stream, where
    /// the brain and the page read it, and says it no more once what waited
    /// is on the disk. Its health alone said it. Here what it keeps of the
    /// epoch being formed has no place: a directory stands under its name.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_that_writes_nothing_is_said_to_the_watchers_until_it_writes_again() {
        let fault = |s: &Snapshot| s.this.as_ref().is_some_and(|this| !this.store_fault.is_empty());
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = vec![Machine::start("store-fault", "Embra", &cas[0]).await, Machine::start("store-fault", "Aspen", &cas[1]).await];
        assert!(!fault(&machines[0].snapshot().await));
        let in_the_way = machines[0].dir.join("pending");
        std::fs::create_dir_all(in_the_way.join("something")).unwrap();
        form(&mut machines).await;
        let said = machines[0].until("why it writes nothing", fault).await;
        assert_eq!(said.phase, Phase::Running as i32, "the epoch goes on: {said:?}");
        assert!(!fault(&machines[1].snapshot().await), "it is this machine's alone");
        std::fs::remove_dir_all(&in_the_way).unwrap();
        machines[0].until("it writes again", |s| !fault(s)).await;
    }

    /// Whoever has a message written is answered once it is on the disk, or
    /// with why it is not. The answer came before the store had tried, and
    /// called a message sent that was on no disk.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_is_answered_when_the_store_has_it_or_says_why_it_waits() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = vec![Machine::start("send-waits", "Embra", &cas[0]).await, Machine::start("send-waits", "Aspen", &cas[1]).await];
        form(&mut machines).await;
        let full = store::full_by_a_test(&machines[1].dir);
        std::fs::write(&full, "").unwrap();
        let ask = |text: &str| SendRequest { kind: "ask".to_string(), to: vec![0], re: None, payload: text.as_bytes().to_vec() };
        let first = machines[1].client.send(ask("Which shelf is cold?")).await.unwrap().into_inner();
        assert!(first.at.is_some() && first.refused.is_empty() && first.waits.starts_with("DATA has less than 256 MiB free"), "{first:?}");
        // The next one waits behind it, and is told so as well.
        let second = machines[1].client.send(ask("And is it whole?")).await.unwrap().into_inner();
        assert_eq!(second.waits, first.waits);
        std::fs::remove_file(&full).unwrap();
        let delivery = machines[0].handed("what waited", |down| if let brain_down::Down::Delivery(delivery) = down { delivery.at } else { None }).await;
        assert_eq!(Some(delivery), first.at);
        let next = machines[1].client.send(ask("And the third?")).await.unwrap().into_inner();
        assert!(next.at.is_some() && next.waits.is_empty(), "{next:?}");

        // A disk that takes nothing and refuses nothing holds nobody up.
        let hangs = store::hangs_in_a_test(&machines[1].dir);
        std::fs::write(&hangs, "").unwrap();
        let slow = tokio::time::timeout(WITHIN, machines[1].client.send(ask("And the fourth?"))).await.expect("an answer").unwrap().into_inner();
        std::fs::remove_file(&hangs).unwrap();
        assert!(slow.at.is_some() && slow.waits.contains("is slow"), "{slow:?}");
    }

    /// An end that the leader declares over an epoch with a ledger begins
    /// with the pause of its work, and is answered by what became of that
    /// entry. It was answered at once, as declared, by a leader whose DATA
    /// was full, and reached nobody.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_end_that_waits_for_the_disk_is_said_to_wait() {
        let net = crate::ledger::fake::Net::default();
        let (_cas, mut machines) = formed_with_ledgers("declare-waits", &net).await;
        let full = store::full_by_a_test(&machines[0].dir);
        std::fs::write(&full, "").unwrap();
        let declare = end("the map is whole");
        let declared = machines[0].client.control(ControlRequest { control: Some(declare) }).await.unwrap().into_inner();
        std::fs::remove_file(&full).unwrap();
        assert!(declared.ok && declared.waits.starts_with("DATA has less than 256 MiB free"), "{declared:?}");
    }

    /// The third machine's service stops and its swarm directory is gone.
    /// It starts again on its port with nothing, and its brain names the
    /// epoch its session goes on in (or names it only later): the others'
    /// calls are refused, they hand it the sealed charter once it has been
    /// absent the absence time, and it takes the epoch back.
    /// How the lost machine's brain comes to name the epoch.
    #[derive(Clone, Copy, PartialEq)]
    enum Named {
        /// In the greeting it attaches with.
        AtOnce,
        /// In a greeting it sends again once attached.
        Later,
        /// In the greeting of a brain that attaches again.
        Reattached,
    }

    async fn lose_the_third(tag: &str, named: Named) {
        let cas = [Ca::new("Embra"), Ca::new("Aspen"), Ca::new("Cerulean")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen", "Cerulean"].iter().zip(&cas) {
            machines.push(Machine::start(tag, name, ca).await);
        }
        form(&mut machines).await;
        let epoch = machines[2].snapshot().await.epoch.unwrap().id;
        let port = machines[2].link_port;
        let dir = machines.pop().unwrap().stop().await;
        std::fs::remove_dir_all(&dir).unwrap();
        machines[0].until("the leader hears it no longer", |s| s.members[2].link == MemberLink::Lost as i32).await;
        let open = epoch[..6].to_vec();
        let mut again = Machine::start_with(dir, "Cerulean", &cas[2], port, if named == Named::AtOnce { open.clone() } else { Vec::new() }).await;
        if named != Named::AtOnce {
            again.until("in no epoch, and nothing lost that its brain names", |s| s.phase == Phase::Idle as i32 && s.this.as_ref().is_some_and(|this| this.lost_epoch.is_empty())).await;
            let hello = BrainHello { instance: "Cerulean".to_string(), soul_sha256: vec![8; 32], release: "0.33.0".to_string(), known: Vec::new(), epoch_open: open.clone() };
            if named == Named::Later {
                again.up.send(BrainUp { up: Some(brain_up::Up::Hello(hello)) }).await.unwrap();
            } else {
                let (up, ups) = mpsc::channel(64);
                up.send(BrainUp { up: Some(brain_up::Up::Hello(hello)) }).await.unwrap();
                again.down = again.client.attach(tokio_stream::wrappers::ReceiverStream::new(ups)).await.expect("the brain attaches again").into_inner();
                again.up = up;
            }
        }
        let back = again.until("it took its epoch back and read its log back", |s| s.epoch.as_ref().and_then(|epoch| epoch.taken_back).is_some_and(|taken| taken.whole)).await;
        let taken = back.epoch.as_ref().and_then(|epoch| epoch.taken_back).unwrap();
        assert!(taken.from < 2, "a member handed it: {taken:?}");
        assert_eq!(back.epoch.unwrap().id, epoch);
        // The store's thread writes behind the loop: the epoch is this machine's on its disk in a moment.
        let (current, taking_back) = (again.dir.join("current"), again.dir.join("taking-back"));
        tokio::time::timeout(WITHIN, async {
            while !current.exists() || taking_back.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the store names the epoch taken back as this machine's, and no longer as one taken back");
        again.until("it is in its epoch, linked", |s| s.phase == Phase::Running as i32 && s.members.iter().filter(|row| row.link == MemberLink::Up as i32).count() == 2).await;
        machines[0].until("the leader hears it again", |s| s.members[2].link == MemberLink::Up as i32).await;
        let sent = machines[0].client.send(SendRequest { kind: "task".to_string(), to: vec![2], re: None, payload: b"Map the third archive again.".to_vec() }).await.unwrap().into_inner();
        let task = sent.at.unwrap();
        let delivery = again.handed("the task", |down| if let brain_down::Down::Delivery(delivery) = down { delivery.at.filter(|at| *at == task) } else { None }).await;
        assert_eq!(delivery, task);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_whose_directory_is_gone_takes_its_epoch_back_from_its_members() {
        lose_the_third("back", Named::AtOnce).await;
    }

    /// The brain names the epoch only after it attached (its greeting is
    /// sent again when its open session changes): the service takes the
    /// epoch back then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_whose_brain_names_the_epoch_after_it_attached_takes_it_back_then() {
        lose_the_third("named-later", Named::Later).await;
    }

    /// A brain that attaches again names the epoch: the service takes it
    /// back then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_whose_brain_attaches_again_naming_the_epoch_takes_it_back_then() {
        lose_the_third("reattached", Named::Reattached).await;
    }

    /// A member whose certificate is not good by this machine's clock (it
    /// started again with one that begins in 2099: its clock is ahead, as
    /// this machine sees it) is said so on its row: this machine's calls to
    /// it fail on the certificate's dates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_whose_certificate_is_not_good_by_this_clock_is_said_so_on_its_row() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("dates", name, ca).await);
        }
        form(&mut machines).await;
        assert!(!machines[0].snapshot().await.members[1].dates_refused);
        let port = machines[1].link_port;
        let dir = machines.pop().unwrap().stop().await;
        machines[0].until("the leader hears it no longer", |s| s.members[1].link == MemberLink::Lost as i32).await;
        let _again = Machine::start_leaf(dir, "Aspen", cas[1].peer_dated((2099, 1, 1), (2100, 1, 1)), port, Vec::new(), Ipv4Addr::LOCALHOST.into()).await;
        machines[0].until("its row says its certificate is not good by this machine's clock", |s| s.members[1].dates_refused).await;
    }

    /// An epoch that was over is over when the service starts again, with
    /// nobody left to say so. The store keeps how far the leader's log was
    /// settled (`settled`, in the epoch's directory), and a start takes
    /// the epoch up from there. A service that kept nothing was back at
    /// its charter: the epoch ran again there, its brain was told so, and
    /// a member's console was held for an epoch the others had put away.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_is_started_again_holds_an_epoch_that_was_over_as_over() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            machines.push(Machine::start("over", name, ca).await);
        }
        form(&mut machines).await;
        machines[0].control(Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: "Every archive is mapped.".to_string(), ..Default::default() })).await.unwrap();
        for machine in machines.iter_mut() {
            machine.until("the epoch is over", |s| s.phase == Phase::Ended as i32).await;
        }
        // The store's thread writes behind the loop: the file is there in a moment.
        let epoch = std::fs::read_to_string(machines[1].dir.join("current")).expect("the store names its epoch");
        let kept = machines[1].dir.join(epoch.trim()).join("settled");
        tokio::time::timeout(WITHIN, async {
            while !kept.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the store was handed what is settled");
        let words: Vec<u64> = std::fs::read_to_string(&kept).unwrap().split_ascii_whitespace().map(|word| word.parse().expect("a number")).collect();
        assert!(matches!(words[..], [1, mark] if mark > 0), "the term and the mark: {words:?}");

        // Both services stop, the leader's for good. The member's starts again, alone.
        let dir = machines.pop().unwrap().stop().await;
        drop(machines);
        let mut again = Machine::start_in(dir, "Aspen", &cas[1]).await;
        let first = again.snapshot().await;
        assert_eq!(Phase::try_from(first.phase), Ok(Phase::Ended), "over from its first word");
        let epoch = first.epoch.expect("the epoch it holds");
        assert_eq!((Outcome::try_from(epoch.end), epoch.reason.as_str()), (Ok(Outcome::Satisfied), "Every archive is mapped."));
        assert_eq!(first.can, ["dismiss"]);
        assert_eq!(again.control(Control::Dismiss(true)).await.unwrap(), "The epoch is put away.");
        again.until("it is in no epoch", |s| s.phase == Phase::Idle as i32).await;
    }

    /// The links' socket, bound to `::`, takes both families on one port:
    /// an IPv4 caller arrives as an IPv4 address mapped into IPv6, which is
    /// the IPv4 place; an IPv6 caller (over this host's loopback, where it
    /// has one) as itself.
    #[tokio::test]
    async fn the_links_listener_takes_ipv4_and_ipv6_on_one_port() {
        let listener = links_listener(Ipv6Addr::UNSPECIFIED.into(), 0).unwrap();
        let at = listener.local_addr().unwrap();
        assert!(at.is_ipv6() && at.ip().is_unspecified(), "{at}");
        let _v4 = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, at.port())).await.unwrap();
        let (_, from) = listener.accept().await.unwrap();
        assert_eq!(from.ip(), "::ffff:127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(crate::driver::endpoint_of(from).ip, [127, 0, 0, 1], "an IPv4 place");
        match tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, at.port())).await {
            Ok(_v6) => assert_eq!(listener.accept().await.unwrap().1.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST)),
            Err(e) => eprintln!("this host has no IPv6 loopback ({e}): the IPv6 caller is not tried"),
        }
    }

    /// Two services whose links are taken on `::` form an epoch over IPv4
    /// (each invited at 127.0.0.1), and a caller that reaches one of them on
    /// an IPv6 address that is not a link-local one, here the host's
    /// loopback, is closed before a word of TLS.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn services_on_both_families_form_an_epoch_over_ipv4_and_close_a_caller_on_another_ipv6_address() {
        let cas = [Ca::new("Embra"), Ca::new("Aspen")];
        let mut machines = Vec::new();
        for (name, ca) in ["Embra", "Aspen"].iter().zip(&cas) {
            let dir = std::env::temp_dir().join(format!("embra-swarmd-families-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            machines.push(Machine::start_leaf(dir, name, ca.peer(), 0, Vec::new(), Ipv6Addr::UNSPECIFIED.into()).await);
        }
        form(&mut machines).await;
        let Ok(mut caller) = tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, machines[1].link_port)).await else {
            eprintln!("this host has no IPv6 loopback: the refusal is checked by its rule alone (over_ipv6_a_link_is_taken_on_the_links_own_address_alone)");
            return;
        };
        // A hello that is no TLS: a socket that takes the call answers it
        // with TLS's alert; one that closed it says nothing.
        let _ = tokio::io::AsyncWriteExt::write_all(&mut caller, &[0x16, 0x03, 0x01, 0x00, 0x04, 0x01, 0x00, 0x00, 0x00]).await;
        let mut said = [0u8; 64];
        let read = tokio::time::timeout(WITHIN, tokio::io::AsyncReadExt::read(&mut caller, &mut said)).await.expect("closed within the deadline");
        assert!(matches!(read, Ok(0) | Err(_)), "closed with nothing said: {read:?}");
        // Over IPv4 the same socket takes such a call, and answers it.
        let mut over_v4 = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, machines[1].link_port)).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut over_v4, &[0x16, 0x03, 0x01, 0x00, 0x04, 0x01, 0x00, 0x00, 0x00]).await.unwrap();
        let read = tokio::time::timeout(WITHIN, tokio::io::AsyncReadExt::read(&mut over_v4, &mut said)).await.expect("answered within the deadline");
        assert!(matches!(read, Ok(n) if n > 0 && said[0] == 0x15), "TLS's alert: {read:?}");
    }

    /// Where the kernel has no IPv6, links bound to `::` are taken on
    /// `0.0.0.0`, on the same port; an address named by the flag is bound
    /// as it is or not at all, and any other failure is the failure.
    #[test]
    fn a_kernel_without_ipv6_takes_links_on_ipv4_alone() {
        let no_ipv6 = |address: SocketAddr| if address.is_ipv6() { Err(std::io::Error::from_raw_os_error(libc::EAFNOSUPPORT)) } else { Ok(address) };
        assert_eq!(bound_or_on_ipv4(Ipv6Addr::UNSPECIFIED.into(), 3347, no_ipv6).unwrap(), "0.0.0.0:3347".parse().unwrap());
        assert!(bound_or_on_ipv4("fe80::1".parse().unwrap(), 3347, no_ipv6).is_err(), "an address the flag names");
        let in_use = |address: SocketAddr| if address.is_ipv6() { Err(std::io::Error::from_raw_os_error(libc::EADDRINUSE)) } else { Ok(address) };
        assert!(bound_or_on_ipv4(Ipv6Addr::UNSPECIFIED.into(), 3347, in_use).is_err(), "the port is taken: no other socket is made");
        assert_eq!(bound_or_on_ipv4(Ipv6Addr::UNSPECIFIED.into(), 3347, Ok).unwrap(), "[::]:3347".parse().unwrap());
    }

    /// A form that names a machine under `.local` asks for it on every card
    /// first, from the service itself: where no card is on a network there
    /// is nowhere to ask, the operator is told so, and nothing is formed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_form_naming_a_machine_under_local_where_no_card_can_ask_forms_nothing() {
        let ca = Ca::new("Aspen");
        let mut machine = Machine::start("local", "Aspen", &ca).await;
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Local("orrery.local".to_string())) }];
        let form = FormEpoch { name: "atlas".to_string(), goal: "Map the archives.".to_string(), bound: 12, frame: None, invite };
        assert_eq!(machine.control(Control::Form(form)).await.unwrap_err(), "no card of this machine is on a network to ask for orrery.local on");
        let after = machine.snapshot().await;
        assert_eq!((after.phase, after.invitations.len()), (Phase::Idle as i32, 0), "nothing is formed");
    }

    /// The service's own start serves its loopback over TLS to its callers,
    /// with the certificate the trust service mints for its name under
    /// `localhost`, asked before anything is run: the swarm on or off.
    #[test]
    fn the_loopback_port_is_served_over_tls_to_its_callers_once_its_certificate_is_held() {
        let code = include_str!("main.rs");
        let main = &code[code.find("async fn main()").unwrap()..];
        let main = &main[..main.find("\n}\n").unwrap()];
        let identity = main.find("embra_common::tls::own_identity(&trust, embra_boot::swarm::SERVICE_NAME, embra_common::proto::trust::CertRole::Server)").expect("its own certificate, a server's");
        let served = main.find("let grpc = embra_common::tls::serving(grpc, &trust.authority()?, &identity, service::loopback_callers())?;").expect("over TLS, to its callers");
        let run = main.find("run(config, grpc, leaf").expect("the service");
        assert!(identity < served && served < run);
    }

    /// With the swarm off the service answers for mDNS alone: it takes no
    /// link (the test holds the links' port, and a service that asked for it
    /// would end at its start), stores nothing (no directory is made), joins
    /// no bus and asks for no certificate (the swarm's loop, which owns them,
    /// is not run), and a caller of the swarm's is told so in one sentence;
    /// its health says the swarm is off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_the_swarm_off_the_service_opens_no_link_and_no_bus_and_says_so_to_a_caller() {
        let dir = std::env::temp_dir().join(format!("embra-swarmd-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let links = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let link_port = links.local_addr().unwrap().port();
        let grpc = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let grpc_at = grpc.local_addr().unwrap();
        let loopback = embra_common::tls::test_support::TestCa::new();
        let grpc = embra_common::tls::serving(grpc, &loopback.authority(), &loopback.service("embra-swarmd", embra_common::tls::test_support::Usage::Server), crate::service::loopback_callers()).unwrap();
        let config = Config {
            swarm: false,
            mdns: None,
            data_dir: dir.clone(),
            trust_addr: "127.0.0.1:1".parse().unwrap(),
            link_bind: Ipv4Addr::LOCALHOST.into(),
            link_port,
            grpc: grpc_at,
            bus: BusCards::Off,
            bus_group: embra_boot::swarm::BUS_GROUP_V4,
            bus_group_v6: embra_boot::swarm::BUS_GROUP_V6,
            bus_port: embra_boot::swarm::BUS_PORT,
            handed_back_after_ms: 2_000,
            ledger: None,
            build: BUILD.to_string(),
            qnm_addr: None,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let running = tokio::spawn(run(config, grpc, LeafFrom::Trustd(trust::Link::at("127.0.0.1:1".parse().unwrap())), async move {
            let _ = stopped.await;
        }));
        let as_service = |service: Option<&str>| {
            let identity = service.map(|service| loopback.service(service, embra_common::tls::test_support::Usage::Client));
            let config = embra_common::tls::client_config(&loopback.authority(), identity.as_ref(), embra_common::tls::ALPN_H2).unwrap();
            SwarmServiceClient::new(embra_common::tls::channel(config, grpc_at, "embra-swarmd", Some(WITHIN)))
        };
        let mut client = as_service(Some("embra-brain"));
        let refused = client.status(StatusRequest {}).await.unwrap_err();
        assert_eq!((refused.code(), refused.message()), (tonic::Code::FailedPrecondition, crate::service::SWARM_OFF));
        assert_eq!(client.control(ControlRequest { control: Some(Control::Open(true)) }).await.unwrap_err().message(), crate::service::SWARM_OFF);
        let health = client.health_check(embra_common::proto::common::HealthCheckRequest {}).await.unwrap().into_inner();
        assert_eq!(health.details.get("phase").map(String::as_str), Some("off"));
        assert!(!health.details.contains_key("mdns"), "no responder: no word of it");
        // Over its TLS, by the caller's certificate: the web console watches
        // and asks its health, a caller without one (embrad) its health
        // alone, and another service is refused in the handshake.
        let mut web = as_service(Some("embra-web"));
        assert_eq!(web.status(StatusRequest {}).await.unwrap_err().code(), tonic::Code::PermissionDenied);
        assert_eq!(web.control(ControlRequest { control: Some(Control::Open(true)) }).await.unwrap_err().code(), tonic::Code::PermissionDenied);
        assert_eq!(web.watch(WatchRequest {}).await.err().map(|refused| refused.message().to_string()).as_deref(), Some(crate::service::SWARM_OFF), "past the rule, the swarm is off");
        assert!(web.health_check(embra_common::proto::common::HealthCheckRequest {}).await.is_ok());
        let mut embrad = as_service(None);
        assert!(embrad.health_check(embra_common::proto::common::HealthCheckRequest {}).await.is_ok(), "embrad's look");
        assert_eq!(embrad.status(StatusRequest {}).await.unwrap_err().code(), tonic::Code::PermissionDenied);
        assert_eq!(embrad.watch(WatchRequest {}).await.err().map(|refused| refused.code()), Some(tonic::Code::PermissionDenied));
        let mut console = as_service(Some("embra-console"));
        assert!(console.health_check(embra_common::proto::common::HealthCheckRequest {}).await.is_err(), "not on the list: refused in the handshake");
        assert!(!running.is_finished(), "the links' port is taken, and it never asked for it");
        drop(links);
        assert!(!dir.exists(), "nothing was stored");
        stop.send(()).unwrap();
        tokio::time::timeout(WITHIN, running).await.expect("it ends at its stop").unwrap().unwrap();
    }

    /// What the brain reports of itself reaches the service's watchers:
    /// since when it forms an epoch, for the page, and then none again.
    #[tokio::test]
    async fn the_brains_report_that_it_forms_an_epoch_reaches_the_watchers() {
        let ca = Ca::new("Embra");
        let mut machine = Machine::start("forming", "Embra", &ca).await;
        let report = |state: BrainState, forming_since_ms: u64| BrainUp { up: Some(brain_up::Up::Report(BrainReport { state: state as i32, paused: false, turns_this_hour: 0, forming_since_ms })) };
        machine.up.send(report(BrainState::Turn, 1_784_505_600_000)).await.unwrap();
        machine.until("the forming is shown", |s| s.this.as_ref().is_some_and(|this| this.forming_since_ms == 1_784_505_600_000)).await;
        machine.up.send(report(BrainState::Idle, 0)).await.unwrap();
        machine.until("its end is shown", |s| s.this.as_ref().is_some_and(|this| this.forming_since_ms == 0)).await;
    }

    /// Machines that are no members are linked a few at a time from one
    /// address: such a caller shows a certificate that is checked against
    /// nothing but itself, so anyone who reaches the links' port makes one.
    /// One more than the few is closed as soon as it is up, and the ones
    /// taken before it stay.
    #[tokio::test]
    async fn callers_that_are_no_members_are_taken_a_few_at_a_time() {
        use tokio::io::AsyncReadExt as _;
        let ca = Ca::new("atlas");
        let machine = Machine::start("callers", "atlas", &ca).await;
        let stranger = crate::tls::Tls::new(Arc::new(Ca::new("stranger").peer()));
        let call = || async {
            let tcp = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, machine.link_port)).await.unwrap();
            stranger.connect_candidate(tcp, Ipv4Addr::LOCALHOST.into(), crate::tls::test_support::now_secs()).await.unwrap().0
        };
        let mut taken = Vec::new();
        for _ in 0..crate::driver::CALLERS_OF_ONE_ADDRESS {
            taken.push(call().await);
        }
        let mut one_more = call().await;
        let mut byte = [0u8; 1];
        // The wait ends when the service closes it; the deadline is only for a run that would never end.
        let closed = tokio::time::timeout(Duration::from_secs(60), one_more.read(&mut byte)).await.expect("the service closes the caller that is one too many");
        assert!(closed.unwrap_or(0) == 0);
        for stream in &mut taken {
            assert!(tokio::time::timeout(Duration::from_millis(100), stream.read(&mut byte)).await.is_err(), "the callers taken before it are there");
        }
    }

    /// The health says why the store writes nothing while it does not, and
    /// nothing of the store otherwise: a machine whose DATA is full holds
    /// its epoch's entries back, and an error in the service's own log was
    /// all that said so.
    #[tokio::test]
    async fn the_service_says_in_its_health_why_its_store_writes_nothing() {
        use crate::driver::{Ask, Input};
        use embra_swarm::proto::swarm_service_server::SwarmService;
        let (_says, heard) = watch::channel(None);
        let (inputs, mut asked) = mpsc::channel(8);
        let service = crate::service::Service::new(inputs, heard);
        let fault = Arc::new(std::sync::Mutex::new(None::<String>));
        let told = fault.clone();
        tokio::spawn(async move {
            while let Some(input) = asked.recv().await {
                match input {
                    Input::Ask(Ask::Status { reply }) => drop(reply.send(embra_swarm::proto::Snapshot::default())),
                    Input::Ask(Ask::Store { reply }) => drop(reply.send(told.lock().unwrap().clone())),
                    _ => {}
                }
            }
        });
        let request = || tonic::Request::new(embra_common::proto::common::HealthCheckRequest {});
        assert!(!service.health_check(request()).await.unwrap().into_inner().details.contains_key("store"), "a store that writes says nothing");
        *fault.lock().unwrap() = Some("DATA is full: the swarm stores no more entries until there is room".to_string());
        let details = service.health_check(request()).await.unwrap().into_inner().details;
        assert_eq!(details.get("store").map(String::as_str), Some("DATA is full: the swarm stores no more entries until there is room"));
    }

    /// A watcher that came before the service had its node holds the state of
    /// a service that starts, and what passed between the members is in no
    /// change: its page said that nothing had, until the stream was renewed.
    /// The node's making ends the channel it watches, and it is sent the
    /// whole state.
    #[tokio::test]
    async fn a_watcher_from_before_the_node_is_sent_the_whole_state() {
        use crate::driver::{Ask, Input};
        use embra_swarm::proto::swarm_service_server::SwarmService;
        let (_says, heard) = watch::channel(None);
        let (inputs, mut asked) = mpsc::channel(8);
        let service = crate::service::Service::new(inputs, heard);
        let (made, mut is_made) = mpsc::channel::<()>(1);
        tokio::spawn(async move {
            let mut changes = tokio::sync::broadcast::channel(8).0;
            for seq in 1u64..=2 {
                let Some(Input::Ask(Ask::Watch { reply })) = asked.recv().await else { return };
                let _ = reply.send((Snapshot { seq, ..Snapshot::default() }, changes.subscribe()));
                let _ = is_made.recv().await;
                changes = tokio::sync::broadcast::channel(8).0;
            }
        });
        let mut request = tonic::Request::new(WatchRequest {});
        request.extensions_mut().insert(embra_common::tls::Caller { service: Some("embra-web".to_string()), remote: None });
        let mut watched = service.watch(request).await.unwrap().into_inner();
        for seq in 1u64..=2 {
            let frame = tokio::time::timeout(WITHIN, tokio_stream::StreamExt::next(&mut watched)).await.expect("the state comes").unwrap().unwrap().frame;
            assert!(matches!(&frame, Some(watch_frame::Frame::Snapshot(state)) if state.seq == seq), "{seq}: {frame:?}");
            made.send(()).await.unwrap();
        }
        let driver = include_str!("driver.rs");
        let at = |what: &str| driver.find(what).unwrap_or_else(|| panic!("{what}"));
        assert!(at("self.node = Some(node);") < at("self.watch = broadcast::channel(WATCH_HOLDS).0;") && at("self.watch = broadcast::channel(WATCH_HOLDS).0;") < at("self.act(outs);\n                if self.brain.is_some() {"), "made, then what the node says first is told");
    }

    /// The health check carries what mDNS's responder says of itself and the
    /// name it answers to, with the swarm on or off.
    #[tokio::test]
    async fn the_service_says_the_responders_state_in_its_health() {
        use embra_swarm::proto::swarm_service_server::SwarmService;
        let (says, heard) = watch::channel(None);
        let service = crate::service::Service::mdns_alone(heard);
        let request = || tonic::Request::new(embra_common::proto::common::HealthCheckRequest {});
        assert!(!service.health_check(request()).await.unwrap().into_inner().details.contains_key("mdns"), "nothing said yet");
        for (state, word) in [(crate::mdns::responder::State::Probing, "probing"), (crate::mdns::responder::State::Running, "running"), (crate::mdns::responder::State::Conflict, "conflict")] {
            says.send(Some(crate::mdns::sockets::Says { state, name: "orrery.local".into() })).unwrap();
            let details = service.health_check(request()).await.unwrap().into_inner().details;
            assert_eq!((details.get("mdns").map(String::as_str), details.get("mdns_name").map(String::as_str)), (Some(word), Some("orrery.local")));
        }
    }
}
