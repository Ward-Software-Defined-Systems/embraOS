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
    BrainDown, BrainUp, ControlReply, ControlRequest, Phase, ReadReply, ReadRequest, SendReply, SendRequest, Snapshot, StatusRequest, WatchFrame, WatchRequest,
    brain_up, watch_frame,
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

#[tonic::async_trait]
impl SwarmService for Service {
    type AttachStream = Down<BrainDown>;

    async fn attach(&self, request: Request<Streaming<BrainUp>>) -> Result<Response<Self::AttachStream>, Status> {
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
        let request = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Send { request, reply }).await?))
    }

    async fn control(&self, request: Request<ControlRequest>) -> Result<Response<ControlReply>, Status> {
        let request = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Control { request, reply }).await?))
    }

    async fn read(&self, request: Request<ReadRequest>) -> Result<Response<ReadReply>, Status> {
        let request = request.into_inner();
        Ok(Response::new(self.ask(|reply| Ask::Read { request, reply }).await?))
    }

    async fn status(&self, _request: Request<StatusRequest>) -> Result<Response<Snapshot>, Status> {
        Ok(Response::new(self.ask(|reply| Ask::Status { reply }).await?))
    }

    type WatchStream = Down<WatchFrame>;

    /// A snapshot, then every change. A watcher that falls behind is sent
    /// the snapshot again: the changes it missed are in it.
    async fn watch(&self, _request: Request<WatchRequest>) -> Result<Response<Self::WatchStream>, Status> {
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
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (reply, answer) = oneshot::channel();
                        if inputs.send(Input::Ask(Ask::Watch { reply })).await.is_err() {
                            return;
                        }
                        let Ok((snapshot, again)) = answer.await else { return };
                        changes = again;
                        watch_frame::Frame::Snapshot(snapshot)
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                if frames.send(frame(next)).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(out).map(Ok))))
    }

    /// The service's health: the swarm's phase (`off` while the swarm is
    /// switched off), and while mDNS's responder runs what it says of
    /// itself (`mdns`: probing, running, conflict, stopped) and its name.
    async fn health_check(&self, _request: Request<HealthCheckRequest>) -> Result<Response<HealthCheckResponse>, Status> {
        let mut details = std::collections::HashMap::new();
        if self.inputs.is_some() {
            let snapshot = self.ask(|reply| Ask::Status { reply }).await?;
            let phase = Phase::try_from(snapshot.phase).unwrap_or(Phase::Starting);
            details.insert("phase".to_string(), phase.as_str_name().trim_start_matches("PHASE_").to_lowercase());
            if !snapshot.note.is_empty() {
                details.insert("note".to_string(), snapshot.note);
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
