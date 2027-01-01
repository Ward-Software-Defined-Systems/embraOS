//! `embra-qnmd` library surface: TLS 1.3 bootstrap, soul verification, `/embra/data/qnm/<soul>/`
//! recovery, dual-loop `ArcSwap` actor + `SCHED_IDLE` shadow learner orchestration, and graceful
//! wind-down.

pub mod actor;
pub mod config;
pub mod grpc;
pub mod ingest;
pub mod learner;
pub mod soul;
pub mod storage;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use burn_ndarray::{NdArray, NdArrayDevice};
use embra_common::proto::qnm::v1::qnm_service_server::QnmServiceServer;
use embra_common::proto::trust::CertRole;
use embra_common::tls;
use embra_qnm::{CouplingConfig, DEFAULT_EMA_TAU, EmaTargetEncoder, QnmWorldModel};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tonic::transport::Server;
use tracing::{info, warn};

use crate::actor::{ActorCmd, PublishedSnapshot, RuntimeShared, spawn_sealed_actor};
use crate::config::Config;
use crate::grpc::{QnmGrpcService, loopback_callers};
use crate::ingest::IngestHandle;
use crate::learner::{LearnerHandle, spawn_shadow_learner};
use crate::soul::VerifiedSoul;
use crate::storage::{CheckpointLoadOutcome, QnmStore, load_cpu_checkpoint};

type CpuBackend = NdArray<f32>;

/// How long the end waits for the learner's word. It writes nothing, so nothing waits for a
/// pass of its to finish.
const LEARNER_TOLD_WITHIN: Duration = Duration::from_millis(250);
/// How long the end waits for the actor to write the arena and what was recorded.
const ACTOR_WRITES_WITHIN: Duration = Duration::from_secs(2);
/// How long the end waits for the port to close by itself.
const PORT_CLOSES_WITHIN: Duration = Duration::from_millis(250);
// The three together are what the service says its end takes, which embrad's grace is held to.
const _: () = assert!(
    LEARNER_TOLD_WITHIN.as_millis() + ACTOR_WRITES_WITHIN.as_millis() + PORT_CLOSES_WITHIN.as_millis()
        <= embra_boot::qnm::ENDS_WITHIN.as_millis()
);

/// Running `embra-qnmd` daemon handle (used by `main.rs` and multi-client mTLS integration tests).
pub struct RunningQnmDaemon {
    pub listen_addr: SocketAddr,
    pub sched_idle_active: bool,
    stop_tx: watch::Sender<bool>,
    actor_tx: Option<mpsc::Sender<ActorCmd>>,
    learner: Option<LearnerHandle>,
    server_task: tokio::task::JoinHandle<Result<()>>,
}

impl RunningQnmDaemon {
    /// Gracefully stops the gRPC listener, flushes `replay.ring` in the state actor, and shuts down
    /// the dedicated `SCHED_IDLE` learner thread.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.stop_tx.send(true);
        if let Some(learner) = &self.learner {
            learner.shutdown(LEARNER_TOLD_WITHIN).await;
        }
        if let Some(actor_tx) = &self.actor_tx {
            // The word and its answer within one time: a queue that is full must not hold the
            // end for longer than the answer may take.
            let (ack_tx, ack_rx) = oneshot::channel();
            let written = async {
                if actor_tx.send(ActorCmd::Shutdown { ack: ack_tx }).await.is_ok() {
                    let _ = ack_rx.await;
                }
            };
            if tokio::time::timeout(ACTOR_WRITES_WITHIN, written).await.is_err() {
                warn!("the actor did not write within its time: what it held since its last write is lost");
            }
        }
        let mut server_task = self.server_task;
        match tokio::time::timeout(PORT_CLOSES_WITHIN, &mut server_task).await {
            Ok(joined) => joined.context("gRPC server task panicked")?,
            Err(_) => {
                // Open HTTP/2 client keepalive channels prevent graceful drain from exiting on its
                // own; aborting drops the `TcpListener` deterministically before returning.
                server_task.abort();
                let _ = server_task.await;
                Ok(())
            }
        }
    }
}

/// Starts `embra-qnmd` on a pre-bound `TcpListener` (allowing `127.0.0.1:0` ephemeral ports in tests
/// and `127.0.0.1:50004` in production).
pub async fn start_on_listener(config: Config, listener: TcpListener) -> Result<RunningQnmDaemon> {
    let listen_addr = listener
        .local_addr()
        .context("failed to query listener local_addr")?;
    let ca_path = config.tokens_dir.join(tls::CA_FILE);
    let trust = tls::Trust {
        ca: ca_path,
        address: config.trust_addr,
        tokens: config.tokens_dir.clone(),
    };

    let identity = tls::own_identity(&trust, tls::QNM_SERVICE, CertRole::Server)
        .await
        .map_err(|e| anyhow::anyhow!("embra-qnmd could not obtain loopback server certificate: {e}"))?;
    let authority = trust
        .authority()
        .map_err(|e| anyhow::anyhow!("embra-qnmd could not load machine CA authority: {e}"))?;

    // The soul before the port answers: a caller finds the service with
    // its soul, or standing by with the reason, and never in between.
    let soul_state = soul::sealed_soul(&config, &trust, soul::ASKED_EVERY).await?;
    let incoming = tls::serving(listener, &authority, &identity, loopback_callers())
        .map_err(|e| anyhow::anyhow!("failed to initialize TLS 1.3 incoming stream: {e}"))?;

    // What was learned under this soul lies in a directory of its hash, and
    // under another soul nothing of it is read. A directory that another
    // release wrote in another form is left as it is: the service stands by.
    let mut kept_in = None;
    let soul_state = match soul_state {
        VerifiedSoul::Sealed { algebra, soul_sha256 } => match storage::soul_dir(&config.store_dir, &soul_sha256)? {
            storage::SoulDir::Ready(dir) => {
                kept_in = Some(dir);
                VerifiedSoul::Sealed { algebra, soul_sha256 }
            }
            storage::SoulDir::OtherForm { found } => VerifiedSoul::Standby { reason: format!("{} (it names form {found:?}, and this release reads form {})", soul::OTHER_FORM, storage::STORE_FORMAT) },
        },
        standby => standby,
    };

    let (grpc_service, actor_tx_opt, learner_opt, sched_idle_active) = match soul_state {
        VerifiedSoul::Sealed {
            algebra,
            soul_sha256,
        } => {
            let Some(soul_dir) = kept_in.take() else {
                anyhow::bail!("a sealed soul's directory was not opened");
            };
            for gone in storage::give_up_older_souls(&config.store_dir, &soul_sha256) {
                info!(soul_sha256 = %gone, "an older soul's directory was removed: the one used before this soul is kept");
            }
            info!(
                soul_sha256 = %soul_sha256,
                soul_dir = %soul_dir.display(),
                "opening what was kept for this soul"
            );
            let (store, recovered_replay) = QnmStore::open(
                &soul_dir,
                config.replay_capacity,
                Some(algebra.vertex_dim()),
            )?;
            if config.roll_back {
                let outcome = store.roll_back()?;
                warn!(?outcome, "the model in use was given up on embrad's word: its invariant check failed");
            }
            let coupling_cfg =
                CouplingConfig::for_algebra_dims(algebra.vertex_dim(), algebra.edge_dim());
            let device = NdArrayDevice::Cpu;

            let (active_model, active_ema, degraded_due_to_corruption) =
                match load_cpu_checkpoint(&store, &coupling_cfg) {
                    CheckpointLoadOutcome::LoadedActive { model, ema } => (model, ema, false),
                    CheckpointLoadOutcome::RolledBackToPrevious {
                        model,
                        ema,
                        active_error,
                    } => {
                        warn!(error = %active_error, "active checkpoint corrupt; running on rolled-back previous generation");
                        (model, ema, false)
                    }
                    CheckpointLoadOutcome::ColdBaseline {
                        degraded_due_to_corruption,
                        ..
                    } => {
                        let model =
                            QnmWorldModel::<CpuBackend>::init(coupling_cfg.clone(), 0x514e_4d31, &device);
                        let ema = EmaTargetEncoder::from_online(&model.encoder, DEFAULT_EMA_TAU);
                        (model, ema, degraded_due_to_corruption)
                    }
                };

            let initial_dto = active_model.export_checkpoint_dto(Some(&active_ema));

            // The store and what was recorded are the actor's from here on, and nobody else's.
            let (ingest_handle, ingest_rx) = IngestHandle::channel();
            let runtime = spawn_sealed_actor(
                algebra.clone(),
                soul_sha256,
                Arc::new(active_model),
                degraded_due_to_corruption,
                recovered_replay,
                store,
                ingest_rx,
            );
            let actor_tx = runtime.actor_tx.clone();
            let learner = spawn_shadow_learner(
                algebra,
                initial_dto,
                config.replay_capacity,
                actor_tx.clone(),
            );
            // Brief yield so the learner OS thread records its SCHED_IDLE status
            tokio::time::sleep(Duration::from_millis(10)).await;
            let sched_idle = learner.sched_idle_active();

            let svc = QnmGrpcService::active(
                runtime,
                ingest_handle,
                learner.clone(),
            );
            (svc, Some(actor_tx), Some(learner), sched_idle)
        }
        VerifiedSoul::Standby { reason } => {
            info!(reason = %reason, "standing by: there is nothing to work from");
            let (dummy_tx, _dummy_rx) = mpsc::channel(1);
            let runtime = RuntimeShared {
                published: Arc::new(ArcSwap::from_pointee(PublishedSnapshot::standby())),
                replay_entries: Arc::new(AtomicU64::new(0)),
                unscored_outcomes: Arc::new(AtomicU64::new(0)),
                actor_tx: dummy_tx,
            };
            let svc = QnmGrpcService::standby(runtime, reason);
            (svc, None, None, false)
        }
    };

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server_task = tokio::spawn(async move {
        Server::builder()
            // Nothing larger than a request may be is decoded, whoever sends it.
            .add_service(QnmServiceServer::new(grpc_service).max_decoding_message_size(embra_common::qnm_wire::REQUEST_BYTES_MAX))
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = stop_rx.changed().await;
            })
            .await
            .context("embra-qnmd Tonic TLS server error")
    });

    info!(address = %listen_addr, "embra-qnmd serving TLS 1.3 gRPC as embra-qnmd.localhost");

    Ok(RunningQnmDaemon {
        listen_addr,
        sched_idle_active,
        stop_tx,
        actor_tx: actor_tx_opt,
        learner: learner_opt,
        server_task,
    })
}
