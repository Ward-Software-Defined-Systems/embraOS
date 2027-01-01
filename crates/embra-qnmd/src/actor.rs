//! Symplectic World-State Actor & Wait-Free `ArcSwap<PublishedSnapshot>` Publisher (`actor.rs`).
//!
//! Owns the mutable [`TemporalMultigraph`], `f64` Lie–Poisson arena state $x_t \in \mathbb{R}^n$,
//! Casimir leaf invariants $\psi_0$, [`EpochGateState`], and pending pre-flight action context
//! map. Publishes immutable [`PublishedSnapshot`]s into `ArcSwap` so concurrent hot-path RPCs
//! (`EvaluatePreFlight`, `QueryCognitiveFrame`, `GetHealthAndInvariants`) execute with zero
//! lock contention even while `PushWorldDeltas` or `SCHED_IDLE` consolidation runs.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use burn_ndarray::{NdArray, NdArrayDevice};
use embra_common::proto::qnm::v1::{EpochStateSummary, OutcomeRecord, RecordAck};
use embra_qnm::{
    CandidateActionSpec, DeterministicRng, EffectiveHamiltonian, EgoSubgraph, GraphPoissonAlgebra,
    MidpointConfig, MidpointIntegrator, MultigraphConfig, ObservedOutcomeSpec, QnmWorldModel,
    TemporalMultigraph, TransitionSample,
};
use nalgebra::DVector;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::ingest::{IngestItem, drain_coalesced_burst};
use crate::storage::{PersistedArenaStateDto, QNM_ARENA_STATE_FORMAT_VERSION, QnmStore};

type CpuBackend = NdArray<f32>;

/// Maximum pending pre-flight candidate contexts cached awaiting `RecordOutcome`.
const MAX_PENDING_ACTIONS: usize = 256;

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
    PromoteModel {
        model: Arc<QnmWorldModel<CpuBackend>>,
        ack: oneshot::Sender<()>,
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
    pub actor_tx: mpsc::Sender<ActorCmd>,
}

/// Spawns the single-writer symplectic state actor loop for a verified sealed soul.
#[allow(clippy::too_many_arguments)]
pub fn spawn_sealed_actor(
    algebra: Arc<GraphPoissonAlgebra>,
    soul_sha256: String,
    initial_model: Arc<QnmWorldModel<CpuBackend>>,
    degraded_baseline_only: bool,
    shared_replay: Arc<Mutex<VecDeque<TransitionSample>>>,
    shared_store: Arc<Mutex<QnmStore>>,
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
        let store = shared_store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    let initial_replay_len = {
        let g = shared_replay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.len() as u64
    };
    let replay_entries = Arc::new(AtomicU64::new(initial_replay_len));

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
    let (actor_tx, mut actor_rx) = mpsc::channel::<ActorCmd>(256);

    let pub_clone = published.clone();
    let replay_cnt_clone = replay_entries.clone();

    tokio::spawn(async move {
        let mut mg = multigraph;
        let mut active_model = initial_model;
        let mut is_degraded = degraded_baseline_only;
        let mut curr_ego = initial_ego;
        let mut prev_ego = curr_ego.clone();
        let mut curr_x = x_t;
        let mut prev_x = curr_x.clone();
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

                            let (ego_t, x_start, action_spec) = match matched {
                                Some(ctx) => ((*ctx.ego_t).clone(), ctx.x_t, ctx.action),
                                None => (
                                    (*prev_ego).clone(),
                                    prev_x.clone(),
                                    CandidateActionSpec {
                                        action_id: record.action_id.clone(),
                                        action_kind: "tool_call".to_string(),
                                        target_name: record.action_id.clone(),
                                        arg_embedding: vec![0.0; active_model.cfg.d_ext],
                                        touched_node_ids: Vec::new(),
                                        mutates_state: !record.succeeded || record.guardian_blocked,
                                    },
                                ),
                            };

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

                            let res = {
                                let mut store = shared_store
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let mut ring = shared_replay
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                store
                                    .append_transition(&mut ring, sample)
                                    .map(|len| {
                                        replay_cnt_clone.store(len, Ordering::Relaxed);
                                        RecordAck { replay_ring_len: len }
                                    })
                                    .map_err(|e| format!("failed to record transition: {e:#}"))
                            };
                            let _ = reply.send(res);
                        }
                        ActorCmd::PromoteModel { model, ack } => {
                            active_model = model;
                            is_degraded = false;
                            gate_state.reset_for_promoted_encoder();
                            persist_arena_if_validated(
                                &shared_store,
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
                            let _ = ack.send(());
                        }
                        ActorCmd::Shutdown { ack } => {
                            persist_arena_if_validated(
                                &shared_store,
                                &soul_sha256,
                                &algebra,
                                active_model.generation,
                                is_degraded,
                                &curr_x,
                                &psi_ker_0,
                                &gate_state,
                            );
                            let store = shared_store
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let _ = store.sync_replay();
                            let _ = ack.send(());
                            return;
                        }
                    }
                }
                Some(first_delta) = ingest_rx.recv() => {
                    let (nodes, edges, replies) = drain_coalesced_burst(first_delta, &mut ingest_rx);
                    prev_ego = curr_ego.clone();
                    prev_x = curr_x.clone();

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
                            let suggest_close = crossed;
                            curr_ego = Arc::new(ego);
                            if crossed {
                                persist_arena_if_validated(
                                    &shared_store,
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
    });

    RuntimeShared {
        published,
        replay_entries,
        actor_tx,
    }
}

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
fn persist_arena_if_validated(
    shared_store: &Arc<Mutex<QnmStore>>,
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
    let store = shared_store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(e) = store.save_arena_state(&dto) {
        warn!(error = %e, "failed to persist state.cbor");
    }
}

fn compute_total_psi_norm(alg: &GraphPoissonAlgebra, psi_ker: &DVector<f64>) -> f64 {
    let w_norm_sq: f64 = alg.w_seal().iter().map(|&w| w * w).sum();
    (w_norm_sq + psi_ker.norm_squared()).sqrt()
}
