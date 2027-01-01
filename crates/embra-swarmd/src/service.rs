//! The loopback gRPC service: what the brain, the web console and embrad
//! ask of the swarm service. Every call is one question to the service's
//! loop and its answer; nothing is decided here. With the swarm switched off
//! the service runs for mDNS alone: there is no loop, the swarm's calls are
//! refused with one sentence, and the health check still answers.

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use embra_boot::swarm::SERVICE_NAME;
use embra_common::proto::common::{HealthCheckRequest, HealthCheckResponse, HealthStatus};
use embra_swarm::proto::swarm_service_server::SwarmService;
use embra_swarm::proto::{
    BrainDown, BrainUp, ControlReply, ControlRequest, LedgerAnswer, LedgerAsk, Phase, ReadReply, ReadRequest, SendReply, SendRequest, Snapshot, StatusRequest, WatchFrame,
    WatchRequest, brain_up, watch_frame,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt as _};
use tonic::{Request, Response, Status, Streaming};

use crate::driver::{Ask, Input};
use crate::mdns::sockets::Says;

/// What a call of the swarm's is told while the swarm is off.
pub const SWARM_OFF: &str = "the swarm is switched off on this machine: its service answers for mDNS alone";

pub struct Service {
    /// The service's loop; none while the swarm is off.
    inputs: Option<mpsc::Sender<Input>>,
    /// What mDNS's responder says of itself, while it runs.
    mdns: watch::Receiver<Option<Says>>,
    started: Instant,
    attaches: AtomicU64,
}

impl Service {
    pub fn new(inputs: mpsc::Sender<Input>, mdns: watch::Receiver<Option<Says>>) -> Self {
        Self { inputs: Some(inputs), mdns, started: Instant::now(), attaches: AtomicU64::new(0) }
    }

    /// The service with the swarm off: its health, and mDNS's word in it.
    pub fn mdns_alone(mdns: watch::Receiver<Option<Says>>) -> Self {
        Self { inputs: None, mdns, started: Instant::now(), attaches: AtomicU64::new(0) }
    }

    fn inputs(&self) -> Result<&mpsc::Sender<Input>, Status> {
        self.inputs.as_ref().ok_or_else(|| Status::failed_precondition(SWARM_OFF))
    }

    async fn ask<R>(&self, make: impl FnOnce(oneshot::Sender<R>) -> Ask) -> Result<R, Status> {
        let (reply, answer) = oneshot::channel();
        self.inputs()?.send(Input::Ask(make(reply))).await.map_err(|_| Status::unavailable("the swarm service is stopping"))?;
        answer.await.map_err(|_| Status::unavailable("the swarm service is stopping"))
    }
}

type Down<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// The callers the loopback port takes, by the certificates they show in
/// the handshake: the brain and the web console, and a caller with none,
/// which embrad is (it asks the service's health alone).
pub(crate) const CALLERS: &[&str] = &["embra-brain", "embra-web"];

pub(crate) fn loopback_callers() -> embra_common::tls::Callers {
    embra_common::tls::Callers::OneOfOrNone(CALLERS.iter().map(|service| service.to_string()).collect())
}

/// What a caller asks of the loopback port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    /// The brain's own: its stream, its messages, its controls, its reads
    /// and the epoch's state.
    Brains,
    /// The swarm's feed.
    Watch,
    /// The service's health.
    Health,
}

/// Who may ask what, by the certificate the caller showed: the brain
/// anything, the web console the swarm's feed alone, and a caller without a
/// certificate (embrad) the service's health alone.
pub(crate) fn may_ask(caller: Option<&str>, asked: Asked) -> bool {
    matches!((caller, asked), (Some("embra-brain"), _) | (Some("embra-web"), Asked::Watch) | (_, Asked::Health))
}

/// [`may_ask`] for a request, refused with the caller named.
fn admitted<T>(request: &Request<T>, asked: Asked) -> Result<(), Status> {
    let caller = embra_common::tls::Caller::of(request).and_then(|caller| caller.service.as_deref());
    if may_ask(caller, asked) {
        return Ok(());
    }
    Err(Status::permission_denied(format!("{} may not ask this of the swarm service", caller.unwrap_or("a caller without a certificate"))))
}

#[tonic::async_trait]
impl SwarmService for Service {
    type AttachStream = Down<BrainDown>;

    async fn attach(&self, request: Request<Streaming<BrainUp>>) -> Result<Response<Self::AttachStream>, Status> {
        admitted(&request, Asked::Brains)?;
        let inputs = self.inputs()?.clone();
        let mut up = request.into_inner();
        let Some(brain_up::Up::Hello(hello)) = up.message().await?.and_then(|first| first.up) else {
            return Err(Status::invalid_argument("the brain greets first: its instance's name and its soul's seal"));
        };
        let id = self.attaches.fetch_add(1, Ordering::Relaxed) + 1;
        let (down, owed) = mpsc::channel(1024);
        inputs.send(Input::Ask(Ask::Attach { id, hello, down })).await.map_err(|_| Status::unavailable("the swarm service is stopping"))?;
        tokio::spawn(async move {
            while let Ok(Some(message)) = up.message().await {
                if let Some(up) = message.up
                    && inputs.send(Input::Ask(Ask::Brain { id, up })).await.is_err()
                {
                    return;
                }
            }
            // The stream is the brain's presence: without it the instance is away.
            let _ = inputs.send(Input::Ask(Ask::BrainGone { id })).await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(owed).map(Ok))))
    }

    async fn send(&self, request: Request<SendRequest>) -> Result<Response<SendReply>, Status> {
        admitted(&request, Asked::Brains)?;
        let request = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Send { request, reply }).await?))
    }

    async fn control(&self, request: Request<ControlRequest>) -> Result<Response<ControlReply>, Status> {
        admitted(&request, Asked::Brains)?;
        let request = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Control { request, reply }).await?))
    }

    async fn read(&self, request: Request<ReadRequest>) -> Result<Response<ReadReply>, Status> {
        admitted(&request, Asked::Brains)?;
        let request = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Read { request, reply }).await?))
    }

    async fn status(&self, request: Request<StatusRequest>) -> Result<Response<Snapshot>, Status> {
        admitted(&request, Asked::Brains)?;
        Ok(Response::new(self.ask(|reply| Ask::Status { reply }).await?))
    }

    /// The epoch's ledger: a record written, records read, where it stands.
    async fn ledger(&self, request: Request<LedgerAsk>) -> Result<Response<LedgerAnswer>, Status> {
        admitted(&request, Asked::Brains)?;
        let ask = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Ledger { ask, reply }).await?))
    }

    type WatchStream = Down<WatchFrame>;

    /// A snapshot, then every change. A watcher that falls behind is sent
    /// the snapshot again: the changes it missed are in it.
    async fn watch(&self, request: Request<WatchRequest>) -> Result<Response<Self::WatchStream>, Status> {
        admitted(&request, Asked::Watch)?;
        let (snapshot, mut changes) = self.ask(|reply| Ask::Watch { reply }).await?;
        let inputs = self.inputs()?.clone();
        let (frames, out) = mpsc::channel(256);
        tokio::spawn(async move {
            let frame = |frame| WatchFrame { frame: Some(frame) };
            if frames.send(frame(watch_frame::Frame::Snapshot(snapshot))).await.is_err() {
                return;
            }
            loop {
                let next = match changes.recv().await {
                    Ok(event) => watch_frame::Frame::Event(event),
                    // It fell behind, or the node was made since (the
                    // service's loop takes another channel then): what a
                    // change does not carry, the wire among it, is in the
                    // state alone. A service that is gone answers nothing.
                    Err(broadcast::error::RecvError::Lagged(_) | broadcast::error::RecvError::Closed) => {
                        let (reply, answer) = oneshot::channel();
                        if inputs.send(Input::Ask(Ask::Watch { reply })).await.is_err() {
                            return;
                        }
                        let Ok((snapshot, again)) = answer.await else { return };
                        changes = again;
                        watch_frame::Frame::Snapshot(snapshot)
                    }
                };
                if frames.send(frame(next)).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(out).map(Ok))))
    }

    /// The service's health: the swarm's phase (`off` while the swarm is
    /// switched off), why its store writes nothing while it does not
    /// (`store`), and while mDNS's responder runs what it says of itself
    /// (`mdns`: probing, running, conflict, stopped) and its name.
    async fn health_check(&self, request: Request<HealthCheckRequest>) -> Result<Response<HealthCheckResponse>, Status> {
        admitted(&request, Asked::Health)?;
        let mut details = std::collections::HashMap::new();
        if self.inputs.is_some() {
            let snapshot = self.ask(|reply| Ask::Status { reply }).await?;
            let phase = Phase::try_from(snapshot.phase).unwrap_or(Phase::Starting);
            details.insert("phase".to_string(), phase.as_str_name().trim_start_matches("PHASE_").to_lowercase());
            if !snapshot.note.is_empty() {
                details.insert("note".to_string(), snapshot.note);
            }
            if let Some(why) = self.ask(|reply| Ask::Store { reply }).await? {
                details.insert("store".to_string(), why);
            }
        } else {
            details.insert("phase".to_string(), "off".to_string());
        }
        if let Some(says) = self.mdns.borrow().clone() {
            details.insert("mdns".to_string(), says.state.word().to_string());
            details.insert("mdns_name".to_string(), says.name);
        }
        Ok(Response::new(HealthCheckResponse {
            status: HealthStatus::Healthy as i32,
            service_name: SERVICE_NAME.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds: self.started.elapsed().as_secs(),
            details,
        }))
    }
}

#[cfg(test)]
mod caller_tests {
    use super::{Asked, may_ask};

    /// The brain asks anything of the loopback port; the web console the
    /// swarm's feed and the health alone; a caller without a certificate
    /// (embrad) the health alone; and any other service nothing (the
    /// handshake refuses it before this, by the list).
    #[test]
    fn the_web_console_watches_and_asks_nothing_else_of_the_service() {
        assert_eq!(super::CALLERS, ["embra-brain", "embra-web"]);
        for asked in [Asked::Brains, Asked::Watch, Asked::Health] {
            assert!(may_ask(Some("embra-brain"), asked), "{asked:?}");
        }
        assert_eq!([Asked::Brains, Asked::Watch, Asked::Health].map(|asked| may_ask(Some("embra-web"), asked)), [false, true, true]);
        assert_eq!([Asked::Brains, Asked::Watch, Asked::Health].map(|asked| may_ask(None, asked)), [false, false, true]);
        assert_eq!([Asked::Brains, Asked::Watch].map(|asked| may_ask(Some("embra-console"), asked)), [false, false]);
        let code = include_str!("service.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        let methods = [("attach", "Brains"), ("send", "Brains"), ("control", "Brains"), ("read", "Brains"), ("status", "Brains"), ("ledger", "Brains"), ("watch", "Watch"), ("health_check", "Health")];
        assert_eq!(code.matches("\n    async fn ").count(), methods.len() + 1, "every call of the service is in the list (and `ask`, which is none)");
        for (method, asked) in methods {
            let at = code.find(&format!("    async fn {method}(")).unwrap_or_else(|| panic!("{method}"));
            let first = code[at..].lines().nth(1).unwrap_or_default().trim();
            assert_eq!(first, format!("admitted(&request, Asked::{asked})?;"), "{method} asks the rule first");
        }
        let web = include_str!("../../embra-web/src/swarm_feed.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        let asked: Vec<&str> = ["attach(", "send(", "control(", "read(", "status(", "ledger(", "watch(", "health_check("].into_iter().filter(|call| web.contains(&format!("client.{call}"))).collect();
        assert_eq!(asked, ["watch("], "the web console's feed watches and asks nothing else");
    }
}
