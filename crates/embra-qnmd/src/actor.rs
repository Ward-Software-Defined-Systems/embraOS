//! Symplectic World-State Actor & Wait-Free `ArcSwap<PublishedSnapshot>` Publisher (`actor.rs`).
//!
//! Owns the mutable [`TemporalMultigraph`], `f64` Lie–Poisson arena state $x_t \in \mathbb{R}^n$,
//! Casimir leaf invariants $\psi_0$, [`EpochGateState`], and pending pre-flight action context
//! map. Publishes immutable [`PublishedSnapshot`]s into `ArcSwap` so concurrent hot-path RPCs
//! (`EvaluatePreFlight`, `QueryCognitiveFrame`, `GetHealthAndInvariants`) execute with zero
//! lock contention even while `PushWorldDeltas` or `SCHED_IDLE` consolidation runs.
//!
//! The actor is the one writer, and it owns what it writes: the store and the ring of recorded
//! transitions are its own, behind no lock. It runs on a thread of its own, so a step of the
//! arena or a write to the disk holds up no call at the port. The learner, which runs at idle
//! priority, holds nothing of the actor's: it asks for a copy of the ring and hands a model it
//! admitted over to be written (`ActorCmd::ReplaySnapshot`, `ActorCmd::PromoteModel`). A lock
//! shared with a thread that the scheduler may leave waiting for seconds would leave the actor
//! waiting with it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use burn_ndarray::{NdArray, NdArrayDevice};
use embra_common::proto::qnm::v1::{EpochStateSummary, OutcomeRecord, RecordAck};
use embra_qnm::{
    CandidateActionSpec, DeterministicRng, EffectiveHamiltonian, EgoSubgraph, GraphPoissonAlgebra,
    MidpointConfig, MidpointIntegrator, MultigraphConfig, ObservedOutcomeSpec,
    QnmModelCheckpointDto, QnmWorldModel, TemporalMultigraph, TransitionSample,
};
use nalgebra::DVector;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::ingest::{IngestItem, drain_coalesced_burst};
use crate::storage::{PersistedArenaStateDto, QNM_ARENA_STATE_FORMAT_VERSION, QnmStore};

type CpuBackend = NdArray<f32>;

/// The most scored calls that are held until their outcome is told. Each holds the graph's view
/// and the arena as they were when it was scored; the oldest goes first. (An estimate: a turn
/// has a handful of calls under way at once.)
pub const MAX_PENDING_ACTIONS: usize = 64;
/// The most commands that wait for the actor.
pub const ACTOR_QUEUE_CAPACITY: usize = 256;

/// Symplectic step size $\Delta t$ per coalesced world-delta tick.
const ACTOR_DT: f64 = 0.01;

/// Blend factor $\alpha$ folding contextual GNN node embeddings back into persistent node memory.
const MEMORY_WRITEBACK_ALPHA: f32 = 0.15;

/// Immutable hot-path snapshot read wait-free via `ArcSwap` by gRPC handlers.
pub struct PublishedSnapshot {
    pub ready: bool,
    pub degraded_baseline_only: bool,
    pub algebra: Option<Arc<GraphPoissonAlgebra>>,
    pub model: Option<Arc<QnmWorldModel<CpuBackend>>>,
    pub ego_subgraph: Option<Arc<EgoSubgraph>>,
    pub core_state: DVector<f64>,
    pub epoch_id: u64,
    pub epoch_gate: embra_qnm::EpochGateState,
    pub psi_initial: f64,
    pub psi_current: f64,
    pub psi_residual: f64,
    pub latest_surprise: f32,
    pub suggest_epoch_close: bool,
    pub active_graph_nodes: u32,
}

impl PublishedSnapshot {
    /// Unsealed or tampered standby snapshot (`ready = false, degraded_baseline_only = true`).
    pub fn standby() -> Self {
        Self {
            ready: false,
            degraded_baseline_only: true,
            algebra: None,
            model: None,
            ego_subgraph: None,
            core_state: DVector::zeros(0),
            epoch_id: 0,
            epoch_gate: embra_qnm::EpochGateState::default(),
            psi_initial: 0.0,
            psi_current: 0.0,
            psi_residual: 0.0,
            latest_surprise: 0.0,
            suggest_epoch_close: false,
            active_graph_nodes: 0,
        }
    }
}

/// Cached pre-execution context recorded during `EvaluatePreFlight` so `RecordOutcome`
/// closes a complete `(G_t, x_t, a_t, G_{t+1}, x_{t+1}, c_{t+1})` tuple.
#[derive(Clone)]
pub struct PendingActionContext {
    pub action_id: String,
    pub ego_t: Arc<EgoSubgraph>,
    pub x_t: DVector<f64>,
    pub action: CandidateActionSpec,
}

/// Control messages handled by the QNM state actor alongside delta ingestion.
pub enum ActorCmd {
    RegisterPreFlightCandidates {
        contexts: Vec<PendingActionContext>,
    },
    RecordOutcome {
        record: OutcomeRecord,
        reply: oneshot::Sender<Result<RecordAck, String>>,
    },
    /// The learner's copy of what was recorded.
    ReplaySnapshot {
        reply: oneshot::Sender<Vec<TransitionSample>>,
    },
    /// A model the learner's checks admitted: it is written first and used then. The answer is
    /// why it could not be written, and then it is not used either.
    PromoteModel {
        model: Arc<QnmWorldModel<CpuBackend>>,
        checkpoint: Box<QnmModelCheckpointDto>,
        ack: oneshot::Sender<Result<(), String>>,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

/// Shared lock-free state & channels exposed to the Tonic gRPC service.
#[derive(Clone)]
pub struct RuntimeShared {
    pub published: Arc<ArcSwap<PublishedSnapshot>>,
    pub replay_entries: Arc<AtomicU64>,
    /// The outcomes that were told of a call nobody scored here, and made no transition.
    pub unscored_outcomes: Arc<AtomicU64>,
    pub actor_tx: mpsc::Sender<ActorCmd>,
}

/// The exit code of a service whose actor ended in a panic.
pub const ACTOR_GONE_EXIT: i32 = 70;

/// Runs the actor to its end on the thread that calls this, with a runtime of that thread's
/// own: what the actor computes and writes holds up no call at the port. Where it ends in a
/// panic, `end` is called with the panic's words. An actor that returned, as at a stop or once
/// every sender is gone, is no fault and ends nothing.
fn on_a_thread_of_its_own(actor: impl Future<Output = ()>, end: impl FnOnce(String)) {
    let gone = panic_of(|| {
        // The actor waits on its two queues alone: it needs no timer and no socket.
        match tokio::runtime::Builder::new_current_thread().build() {
            Ok(runtime) => runtime.block_on(actor),
            Err(e) => panic!("no runtime could be made for the actor ({e})"),
        }
    });
    if let Some(why) = gone {
        end(why);
    }
}

/// Runs `body` to its end on this thread, and says the panic's words where it ended in one.
/// For the two threads whose end is the service's: the actor's and the learner's.
pub(crate) fn panic_of(body: impl FnOnce()) -> Option<String> {
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).err()?;
    Some(payload.downcast_ref::<&str>().map(|text| (*text).to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "with no words".to_string()))
}

/// Spawns the single-writer symplectic state actor loop for a verified sealed soul.
pub fn spawn_sealed_actor(
    algebra: Arc<GraphPoissonAlgebra>,
    soul_sha256: String,
    initial_model: Arc<QnmWorldModel<CpuBackend>>,
    degraded_baseline_only: bool,
    recorded: VecDeque<TransitionSample>,
    store: QnmStore,
    mut ingest_rx: mpsc::Receiver<IngestItem>,
) -> RuntimeShared {
    let mg_cfg = MultigraphConfig {
        memory_dim: initial_model.cfg.d_model,
        external_feature_dim: initial_model.cfg.d_ext,
        ..MultigraphConfig::default()
    };
    let multigraph = TemporalMultigraph::from_sealed_algebra(&algebra, mg_cfg);
    let initial_ego = Arc::new(multigraph.extract_ego_subgraph(0, &[]));

    let restored_arena = if !degraded_baseline_only && initial_model.generation >= 1 {
        store.load_validated_arena_state(&algebra, &soul_sha256, initial_model.generation)
    } else {
        None
    };

    let (x_t, psi_ker_0, epoch_gate) = match restored_arena {
        Some((rx, rpsi, rgate)) => {
            info!(
                generation = initial_model.generation,
                epoch_id = rgate.epoch_id,
                "restored validated QNM arena state and epoch gate from state.cbor"
            );
            (rx, rpsi, rgate)
        }
        None => {
            // Energy-normalized deterministic genesis arena state x_0 on the sealed leaf (H_0(x_0) = 1.0)
            let mut rng = DeterministicRng::new(0x656d_6272_615f_716e);
            let mut x0 = DVector::from_iterator(
                algebra.vertex_dim(),
                (0..algebra.vertex_dim()).map(|_| f64::from(rng.uniform(1.0))),
            );
            let h0 = algebra.baseline_h0(&x0);
            if h0 > 1e-12 {
                x0 *= (1.0 / h0).sqrt();
            }
            let pker = algebra.vertex_casimir_coords(&x0);
            (x0, pker, embra_qnm::EpochGateState::default())
        }
    };

    let psi_initial = compute_total_psi_norm(&algebra, &psi_ker_0);
    let psi_current_init =
        compute_total_psi_norm(&algebra, &algebra.vertex_casimir_coords(&x_t));
    let psi_residual_init = if algebra.vertex_casimir_dim() > 0 {
        (algebra.vertex_casimir_coords(&x_t) - &psi_ker_0).amax()
    } else {
        0.0
    };

    let replay_entries = Arc::new(AtomicU64::new(recorded.len() as u64));
    let unscored_outcomes = Arc::new(AtomicU64::new(0));

    let initial_snap = PublishedSnapshot {
        ready: true,
        degraded_baseline_only,
        algebra: Some(algebra.clone()),
        model: Some(initial_model.clone()),
        ego_subgraph: Some(initial_ego.clone()),
        core_state: x_t.clone(),
        epoch_id: epoch_gate.epoch_id,
        epoch_gate: epoch_gate.clone(),
        psi_initial,
        psi_current: psi_current_init,
        psi_residual: psi_residual_init,
        latest_surprise: 0.0,
        suggest_epoch_close: false,
        active_graph_nodes: multigraph.num_nodes() as u32,
    };
    let published = Arc::new(ArcSwap::from_pointee(initial_snap));
    let (actor_tx, mut actor_rx) = mpsc::channel::<ActorCmd>(ACTOR_QUEUE_CAPACITY);

    let pub_clone = published.clone();
    let replay_cnt_clone = replay_entries.clone();
    let unscored_clone = unscored_outcomes.clone();

    let actor = async move {
        let mut store = store;
        let mut ring = recorded;
        let mut mg = multigraph;
        let mut active_model = initial_model;
        let mut is_degraded = degraded_baseline_only;
        let mut curr_ego = initial_ego;
        let mut curr_x = x_t;
        let mut gate_state = epoch_gate;
        let mut latest_surprise = 0.0_f32;
        let mut psi_current = psi_current_init;
        let mut psi_residual = psi_residual_init;
        let mut pending_actions: VecDeque<PendingActionContext> =
            VecDeque::with_capacity(MAX_PENDING_ACTIONS);

        let integrator = MidpointIntegrator::new(MidpointConfig::hot_path());
        let device = NdArrayDevice::Cpu;

        loop {
            tokio::select! {
                biased;
                Some(cmd) = actor_rx.recv() => {
                    match cmd {
                        ActorCmd::RegisterPreFlightCandidates { contexts } => {
                            for ctx in contexts {
                                pending_actions.retain(|p| p.action_id != ctx.action_id);
                                if pending_actions.len() >= MAX_PENDING_ACTIONS {
                                    pending_actions.pop_front();
                                }
                                pending_actions.push_back(ctx);
                            }
                        }
                        ActorCmd::RecordOutcome { record, reply } => {
                            let matched = pending_actions
                                .iter()
                                .position(|p| p.action_id == record.action_id)
                                .and_then(|idx| pending_actions.remove(idx));

                            // A transition is what a scored call came to: the graph's view and
                            // the arena as they were when it was scored, the call, and what
                            // followed. An outcome of a call that was not scored here has no
                            // such beginning, and none is made up for it: a made-up one would
                            // carry its own outcome in what the model is given to predict it
                            // from.
                            let Some(ctx) = matched else {
                                unscored_clone.fetch_add(1, Ordering::Relaxed);
                                let _ = reply.send(Ok(RecordAck { replay_ring_len: ring.len() as u64, recorded: false }));
                                continue;
                            };
                            let (ego_t, x_start, action_spec) = ((*ctx.ego_t).clone(), ctx.x_t, ctx.action);

                            let sample = TransitionSample {
                                ego_t,
                                x_t: x_start,
                                action: action_spec,
                                ego_next: (*curr_ego).clone(),
                                x_next: curr_x.clone(),
                                outcome: ObservedOutcomeSpec {
                                    succeeded: record.succeeded,
                                    guardian_blocked: record.guardian_blocked,
                                    observed_latency_ms: record.observed_latency_ms,
                                    resource_delta: record.resource_delta,
                                    swarm_budget_delta: record.swarm_budget_delta,
                                },
                            };

                            let res = store
                                .append_transition(&mut ring, sample)
                                .map(|len| {
                                    replay_cnt_clone.store(len, Ordering::Relaxed);
                                    RecordAck { replay_ring_len: len, recorded: true }
                                })
                                .map_err(|e| format!("failed to record transition: {e:#}"));
                            let _ = reply.send(res);
                        }
                        ActorCmd::ReplaySnapshot { reply } => {
                            let _ = reply.send(ring.iter().cloned().collect());
                        }
                        ActorCmd::PromoteModel { model, checkpoint, ack } => {
                            // On the disk first: a model that is used and not kept would be
                            // gone at the next start, with an arena that was moved by it.
                            if let Err(e) = store.promote_checkpoint(&checkpoint) {
                                warn!(generation = model.generation, "a model the learner admitted could not be written, and is not used: {e:#}");
                                let _ = ack.send(Err(format!("the model could not be written: {e:#}")));
                                continue;
                            }
                            active_model = model;
                            is_degraded = false;
                            gate_state.reset_for_promoted_encoder();
                            persist_arena_if_validated(
                                &store,
                                &soul_sha256,
                                &algebra,
                                active_model.generation,
                                is_degraded,
                                &curr_x,
                                &psi_ker_0,
                                &gate_state,
                            );
                            pub_clone.store(Arc::new(PublishedSnapshot {
                                ready: true,
                                degraded_baseline_only: false,
                                algebra: Some(algebra.clone()),
                                model: Some(active_model.clone()),
                                ego_subgraph: Some(curr_ego.clone()),
                                core_state: curr_x.clone(),
                                epoch_id: gate_state.epoch_id,
                                epoch_gate: gate_state.clone(),
                                psi_initial,
                                psi_current,
                                psi_residual,
                                latest_surprise,
                                suggest_epoch_close: false,
                                active_graph_nodes: mg.num_nodes() as u32,
                            }));
                            let _ = ack.send(Ok(()));
                        }
                        ActorCmd::Shutdown { ack } => {
                            persist_arena_if_validated(
                                &store,
                                &soul_sha256,
                                &algebra,
                                active_model.generation,
                                is_degraded,
                                &curr_x,
                                &psi_ker_0,
                                &gate_state,
                            );
                            let _ = store.sync_replay();
                            let _ = ack.send(());
                            return;
                        }
                    }
                }
                Some(first_delta) = ingest_rx.recv() => {
                    let (nodes, edges, replies) = drain_coalesced_burst(first_delta, &mut ingest_rx);

                    let stats = mg.apply_deltas(&nodes, &edges);
                    let now_ms = mg.latest_timestamp_ms();
                    let ego = mg.extract_ego_subgraph(now_ms, &stats.touched_node_ids);

                    // Run encoder + symplectic midpoint step on spawn_blocking if large, or inline
                    let step_result = advance_symplectic_tick(
                        &algebra,
                        &active_model,
                        is_degraded,
                        &mut mg,
                        &ego,
                        &curr_x,
                        &psi_ker_0,
                        &mut gate_state,
                        &integrator,
                        &device,
                    );

                    match step_result {
                        Ok((next_x, step_psi_res, surprise, crossed)) => {
                            curr_x = next_x;
                            psi_residual = step_psi_res;
                            let psi_ker_now = algebra.vertex_casimir_coords(&curr_x);
                            psi_current = compute_total_psi_norm(&algebra, &psi_ker_now);
                            latest_surprise = surprise;
                            // Said to the tellers only under an admitted model, as the frame says it.
                            let suggest_close = crossed && !is_degraded && active_model.generation >= 1;
                            curr_ego = Arc::new(ego);
                            if crossed {
                                persist_arena_if_validated(
                                    &store,
                                    &soul_sha256,
                                    &algebra,
                                    active_model.generation,
                                    is_degraded,
                                    &curr_x,
                                    &psi_ker_0,
                                    &gate_state,
                                );
                            }

                            pub_clone.store(Arc::new(PublishedSnapshot {
                                ready: true,
                                degraded_baseline_only: is_degraded,
                                algebra: Some(algebra.clone()),
                                model: Some(active_model.clone()),
                                ego_subgraph: Some(curr_ego.clone()),
                                core_state: curr_x.clone(),
                                epoch_id: gate_state.epoch_id,
                                epoch_gate: gate_state.clone(),
                                psi_initial,
                                psi_current,
                                psi_residual,
                                latest_surprise,
                                suggest_epoch_close: suggest_close,
                                active_graph_nodes: mg.num_nodes() as u32,
                            }));

                            let summary = EpochStateSummary {
                                epoch_id: gate_state.epoch_id,
                                psi_residual,
                                latest_surprise,
                                suggest_epoch_close: suggest_close,
                            };
                            for r in replies {
                                let _ = r.send(Ok(summary));
                            }
                        }
                        Err(err_msg) => {
                            for r in replies {
                                let _ = r.send(Err(err_msg.clone()));
                            }
                        }
                    }
                }
                else => break,
            }
        }
    };
    // Gone in a panic, the actor would leave a process that still answers its health with what
    // was published last and takes nothing it is told: the process ends instead, and embrad
    // starts the service again.
    let started = std::thread::Builder::new().name("qnm-actor".to_string()).spawn(move || {
        on_a_thread_of_its_own(actor, |why| {
            tracing::error!("the QNM service's actor ended in a panic ({why}): the service ends");
            std::process::exit(ACTOR_GONE_EXIT)
        });
    });
    if let Err(e) = started {
        // Without its writer the service would answer and take nothing in.
        tracing::error!("the QNM service's actor could not be started ({e}): the service ends");
        std::process::exit(ACTOR_GONE_EXIT);
    }

    RuntimeShared {
        published,
        replay_entries,
        unscored_outcomes,
        actor_tx,
    }
}

#[expect(clippy::too_many_arguments, reason = "one step of the actor over its own state, which lives in the loop that calls it")]
fn advance_symplectic_tick(
    algebra: &GraphPoissonAlgebra,
    model: &QnmWorldModel<CpuBackend>,
    degraded_baseline_only: bool,
    mg: &mut TemporalMultigraph,
    ego: &EgoSubgraph,
    curr_x: &DVector<f64>,
    psi_ker_0: &DVector<f64>,
    gate_state: &mut embra_qnm::EpochGateState,
    integrator: &MidpointIntegrator,
    device: &NdArrayDevice,
) -> Result<(DVector<f64>, f64, f32, bool), String> {
    if degraded_baseline_only {
        // Pure H_0 symplectic baseline flow when running without a learned checkpoint
        let h0 = EffectiveHamiltonian::new(algebra.m_seal_diag().clone(), model.eps0);
        let step_out = match integrator.step_graph(algebra, &h0, curr_x, ACTOR_DT, Some(psi_ker_0)) {
            Ok(out) => out,
            Err(embra_qnm::QnmError::MidpointNonConvergence {
                max_iter,
                initial_residual,
                residual,
                ..
            }) => {
                warn!(
                    max_iter,
                    initial_residual,
                    residual,
                    "baseline H_0 Picard ceiling reached; engaging damped-Newton fallback"
                );
                let fallback = MidpointIntegrator::new(MidpointConfig::hot_path_with_newton());
                fallback
                    .step_graph(algebra, &h0, curr_x, ACTOR_DT, Some(psi_ker_0))
                    .map_err(|e| format!("baseline damped-Newton midpoint fallback failed: {e}"))?
            }
            Err(e) => return Err(format!("baseline midpoint step failed: {e}")),
        };
        return Ok((step_out.next_state, step_out.psi_residual, 0.0, false));
    }

    let encoded = model
        .encoder
        .encode(ego, curr_x, device)
        .map_err(|e| format!("CouplingEncoder failed: {e}"))?;
    let frozen_u = model
        .potential
        .snapshot_f64(&encoded.generator_context)
        .map_err(|e| format!("ConditionedPotential snapshot failed: {e}"))?;
    let xi = model.lift_head.compute_lift_f64(&encoded, &[], device);

    // Smoothly fold contextual GNN embeddings back into persistent multigraph node memories
    let h_flat: Vec<f32> = encoded
        .node_embeddings
        .into_data()
        .convert::<f32>()
        .to_vec::<f32>()
        .expect("f32 node embeddings");
    let _ = mg.write_back_memories(&ego.node_ids, &h_flat, MEMORY_WRITEBACK_ALPHA);

    let h_ego_vec: Vec<f32> = encoded
        .ego_latent
        .into_data()
        .convert::<f32>()
        .to_vec::<f32>()
        .expect("f32 ego latent");
    let (surprise, crossed) = gate_state.observe_ego_latent(&h_ego_vec);

    let h_eff = EffectiveHamiltonian::new(algebra.m_seal_diag().clone(), model.eps0)
        .with_potential(&frozen_u)
        .with_impulse_lift(xi);
    let step_out = match integrator.step_graph(algebra, &h_eff, curr_x, ACTOR_DT, Some(psi_ker_0)) {
        Ok(out) => out,
        Err(embra_qnm::QnmError::MidpointNonConvergence {
            max_iter,
            initial_residual,
            residual,
            ..
        }) => {
            warn!(
                generation = model.generation,
                max_iter,
                initial_residual,
                residual,
                "active H_eff Picard ceiling reached; engaging damped-Newton fallback"
            );
            let fallback = MidpointIntegrator::new(MidpointConfig::hot_path_with_newton());
            fallback
                .step_graph(algebra, &h_eff, curr_x, ACTOR_DT, Some(psi_ker_0))
                .map_err(|e| format!("damped-Newton midpoint fallback failed: {e}"))?
        }
        Err(e) => return Err(format!("midpoint step failed: {e}")),
    };

    Ok((step_out.next_state, step_out.psi_residual, surprise, crossed))
}

#[expect(clippy::too_many_arguments, reason = "what is written names the soul, the model and the arena it is of")]
fn persist_arena_if_validated(
    store: &QnmStore,
    soul_sha256: &str,
    algebra: &GraphPoissonAlgebra,
    model_generation: u64,
    is_degraded: bool,
    curr_x: &DVector<f64>,
    psi_ker_0: &DVector<f64>,
    gate_state: &embra_qnm::EpochGateState,
) {
    if is_degraded || model_generation == 0 {
        return;
    }
    let dto = PersistedArenaStateDto {
        format_version: QNM_ARENA_STATE_FORMAT_VERSION,
        soul_sha256: soul_sha256.to_string(),
        n_generators: algebra.vertex_dim(),
        m_edges: algebra.edge_dim(),
        model_generation,
        x_t: curr_x.as_slice().to_vec(),
        psi_ker_initial: psi_ker_0.as_slice().to_vec(),
        epoch_gate: gate_state.clone(),
    };
    if let Err(e) = store.save_arena_state(&dto) {
        warn!(error = %e, "failed to persist state.cbor");
    }
}

fn compute_total_psi_norm(alg: &GraphPoissonAlgebra, psi_ker: &DVector<f64>) -> f64 {
    let w_norm_sq: f64 = alg.w_seal().iter().map(|&w| w * w).sum();
    (w_norm_sq + psi_ker.norm_squared()).sqrt()
}

#[cfg(test)]
mod tests {
    use super::on_a_thread_of_its_own;
    use std::sync::{Arc, Mutex};

    /// An actor that ended in a panic ends the service, with the panic's words; one that
    /// returned, as at a stop, ends nothing. And it runs where it was started: on the thread
    /// that is its own, with a runtime of that thread's.
    #[test]
    fn an_actor_gone_in_a_panic_ends_the_service_and_one_that_stopped_does_not() {
        let said: Arc<Mutex<Vec<String>>> = Arc::default();
        let end = |said: &Arc<Mutex<Vec<String>>>| {
            let said = said.clone();
            move |why: String| said.lock().unwrap().push(why)
        };
        on_a_thread_of_its_own(async { panic!("the arena's step failed at node {}", 7) }, end(&said));
        on_a_thread_of_its_own(async { std::panic::panic_any(42_u8) }, end(&said));
        assert_eq!(*said.lock().unwrap(), ["the arena's step failed at node 7", "with no words"]);

        // One that waits on a queue and is told something runs to its end here, on this thread.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<std::thread::ThreadId>(1);
        let here = std::thread::current().id();
        let teller = std::thread::spawn(move || tx.blocking_send(std::thread::current().id()));
        let seen: Arc<Mutex<Option<(std::thread::ThreadId, std::thread::ThreadId)>>> = Arc::default();
        let seen_there = seen.clone();
        on_a_thread_of_its_own(
            async move {
                let from = rx.recv().await.expect("the teller's word");
                *seen_there.lock().unwrap() = Some((from, std::thread::current().id()));
            },
            end(&said),
        );
        teller.join().expect("the teller").expect("its word was taken");
        let (from, ran_on) = seen.lock().unwrap().expect("the actor ran");
        assert_eq!(ran_on, here, "on the thread it was started on");
        assert_ne!(from, here, "and told from another");
        assert_eq!(said.lock().unwrap().len(), 2, "a return ends nothing");
    }
}
