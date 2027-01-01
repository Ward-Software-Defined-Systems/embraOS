//! Dedicated `libc::SCHED_IDLE` Shadow Learner thread (`QNM-BRIDGE-SPEC.md` §2 & §3.4).
//!
//! Runs reverse-mode `Autodiff<NdArray<f32>>` Graph-JEPA + operational cost + contrastive
//! Hamiltonian + variance-floor gradient steps on a dedicated OS thread scheduled under
//! `SCHED_IDLE` (with `nice(19)` fallback), validates candidates through the 64-step
//! [`InvariantGate`], and hands an accepted model to the state actor, which writes it to
//! `/embra/data/qnm/<soul>/checkpoints/` and publishes it. The thread writes no file and holds
//! no lock of the actor's: what it needs of the ring it asks the actor for.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use burn_autodiff::Autodiff;
use burn_ndarray::{NdArray, NdArrayDevice};
use embra_qnm::{
    AnchorRolloutCase, AnchorValidationSet, CouplingConfig, DEFAULT_EMA_TAU, DeterministicRng,
    EmaTargetEncoder, GateRejection, GraphPoissonAlgebra, InvariantGate, InvariantGateConfig,
    MultigraphConfig, QnmModelCheckpointDto, QnmWorldModel, ShadowLossConfig, ShadowTrainer,
    TemporalMultigraph, TransitionSample, evaluate_shadow_loss,
};
use nalgebra::DVector;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::actor::ActorCmd;

type CpuBackend = NdArray<f32>;
type TrainBackend = Autodiff<NdArray<f32>>;

/// Minimum real closed transitions required in `replay.ring` before promoting `generation = 0 -> 1`
/// (with `"QNR2"` slim frames, 480-generator / 512-node rings hold 18–24+ transitions in 12 MiB).
pub const MIN_ADMISSION_TRANSITIONS: usize = 8;

/// Maximum consecutive `HoldoutLossRegression` windows across which `shadow_model`, `shadow_ema`,
/// and `ShadowTrainer` (AdamW moments) accumulate before reverting to `accepted_dto` (`F2`).
const MAX_SHADOW_REJECTION_PATIENCE: u32 = 8;

/// Diagnostics describing whether the OS accepted `SCHED_IDLE` / `nice(19)` lowering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LearnerSchedStatus {
    pub sched_idle_applied: bool,
    pub nice_low_applied: bool,
}

/// Result returned to `TriggerConsolidation` callers.
#[derive(Debug, Clone, Copy)]
pub struct ConsolidationResult {
    pub promoted_new_generation: bool,
    pub active_model_generation: u64,
    pub validation_jepa_loss: f32,
    pub validation_max_psi_residual: f64,
    pub steps_run: u32,
}

/// Commands processed by the dedicated `qnm-shadow-learner` OS thread.
pub enum LearnerCmd {
    Consolidate {
        max_gradient_steps: u32,
        time_budget_ms: u32,
        reply: oneshot::Sender<Result<ConsolidationResult, String>>,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

/// Cloneable handle to the background `SCHED_IDLE` learner thread.
#[derive(Clone)]
pub struct LearnerHandle {
    /// Room for one pass beside the one that runs: the learner runs at idle priority, and what
    /// it is asked meanwhile would otherwise pile up behind it without a bound.
    tx: std::sync::mpsc::SyncSender<LearnerCmd>,
    sched_idle_flag: Arc<AtomicBool>,
}

/// The exit code of a service whose learner ended in a panic.
pub const LEARNER_GONE_EXIT: i32 = 71;

/// What a caller is told when a pass is asked for while one waits already.
pub const LEARNER_BUSY: &str = "a learning pass waits already behind the one that runs";

impl LearnerHandle {
    pub fn sched_idle_active(&self) -> bool {
        self.sched_idle_flag.load(Ordering::Relaxed)
    }

    pub async fn trigger_consolidation(
        &self,
        max_gradient_steps: u32,
        time_budget_ms: u32,
    ) -> Result<ConsolidationResult, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .try_send(LearnerCmd::Consolidate {
                max_gradient_steps: max_gradient_steps.clamp(1, 256),
                time_budget_ms: if time_budget_ms == 0 {
                    2_000
                } else {
                    time_budget_ms.min(60_000)
                },
                reply: reply_tx,
            })
            .map_err(|e| match e {
                std::sync::mpsc::TrySendError::Full(_) => LEARNER_BUSY.to_string(),
                std::sync::mpsc::TrySendError::Disconnected(_) => "shadow learner thread is offline".to_string(),
            })?;
        reply_rx
            .await
            .map_err(|_| "shadow learner dropped consolidation reply".to_string())?
    }

    /// Tells the learner to end, and waits `within` for its word at most. It writes nothing and
    /// holds nothing of the actor's, so a service that ends does not wait for a pass to finish:
    /// the thread ends with the process.
    pub async fn shutdown(&self, within: Duration) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.try_send(LearnerCmd::Shutdown { ack: ack_tx }).is_ok() {
            let _ = tokio::time::timeout(within, ack_rx).await;
        }
    }
}

/// Spawns the dedicated `qnm-shadow-learner` OS thread.
pub fn spawn_shadow_learner(
    algebra: Arc<GraphPoissonAlgebra>,
    initial_dto: QnmModelCheckpointDto,
    replay_capacity: usize,
    actor_tx: tokio::sync::mpsc::Sender<ActorCmd>,
) -> LearnerHandle {
    let (tx, rx) = std::sync::mpsc::sync_channel::<LearnerCmd>(1);
    let sched_idle_flag = Arc::new(AtomicBool::new(false));
    let flag_clone = sched_idle_flag.clone();

    std::thread::Builder::new()
        .name("qnm-shadow-learner".to_string())
        .spawn(move || {
            let sched = apply_sched_idle_to_current_thread();
            flag_clone.store(sched.sched_idle_applied, Ordering::Relaxed);
            info!(
                sched_idle = sched.sched_idle_applied,
                nice_19 = sched.nice_low_applied,
                "qnm-shadow-learner thread started"
            );
            // Gone in a panic, the learner would leave a service that admits no model again and
            // says so nowhere: the process ends instead, and embrad starts the service again.
            let gone = crate::actor::panic_of(|| {
                run_learner_loop(
                    algebra,
                    initial_dto,
                    replay_capacity,
                    actor_tx,
                    rx,
                );
            });
            if let Some(why) = gone {
                tracing::error!("the QNM service's learner ended in a panic ({why}): the service ends");
                std::process::exit(LEARNER_GONE_EXIT);
            }
        })
        .expect("spawn qnm-shadow-learner OS thread");

    LearnerHandle {
        tx,
        sched_idle_flag,
    }
}

fn run_learner_loop(
    algebra: Arc<GraphPoissonAlgebra>,
    mut accepted_dto: QnmModelCheckpointDto,
    replay_capacity: usize,
    actor_tx: tokio::sync::mpsc::Sender<ActorCmd>,
    rx: std::sync::mpsc::Receiver<LearnerCmd>,
) {
    let device = NdArrayDevice::Cpu;
    let expected_cfg = accepted_dto.cfg.clone();

    let (mut shadow_model, mut shadow_ema) =
        QnmWorldModel::<TrainBackend>::from_checkpoint_dto(&accepted_dto, &expected_cfg, &device)
            .unwrap_or_else(|_| {
                let m = QnmWorldModel::<TrainBackend>::init(expected_cfg.clone(), 1, &device);
                let e = EmaTargetEncoder::from_online(&m.encoder, DEFAULT_EMA_TAU);
                (m, e)
            });

    let loss_cfg = ShadowLossConfig::default();
    let mut trainer = ShadowTrainer::<TrainBackend>::new(loss_cfg);
    let gate = InvariantGate::new(InvariantGateConfig::default());
    let genesis_anchors = build_genesis_anchor_cases(&algebra, &expected_cfg);
    let mut batch_cursor = 0usize;
    let mut consecutive_rejections = 0u32;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            LearnerCmd::Shutdown { ack } => {
                let _ = ack.send(());
                return;
            }
            LearnerCmd::Consolidate {
                max_gradient_steps,
                time_budget_ms,
                reply,
            } => {
                let outcome = execute_consolidation(
                    &algebra,
                    &expected_cfg,
                    replay_capacity,
                    &mut accepted_dto,
                    &mut shadow_model,
                    &mut shadow_ema,
                    &mut trainer,
                    &gate,
                    &loss_cfg,
                    &genesis_anchors,
                    &actor_tx,
                    &mut batch_cursor,
                    &mut consecutive_rejections,
                    max_gradient_steps,
                    Duration::from_millis(u64::from(time_budget_ms)),
                    &device,
                );
                let _ = reply.send(outcome);
            }
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "one pass of the learner over its own state, which lives in the loop that calls it")]
fn execute_consolidation(
    algebra: &GraphPoissonAlgebra,
    expected_cfg: &CouplingConfig,
    replay_capacity: usize,
    accepted_dto: &mut QnmModelCheckpointDto,
    shadow_model: &mut QnmWorldModel<TrainBackend>,
    shadow_ema: &mut EmaTargetEncoder<TrainBackend>,
    trainer: &mut ShadowTrainer<TrainBackend>,
    gate: &InvariantGate,
    loss_cfg: &ShadowLossConfig,
    genesis_rollouts: &[AnchorRolloutCase],
    actor_tx: &tokio::sync::mpsc::Sender<ActorCmd>,
    batch_cursor: &mut usize,
    consecutive_rejections: &mut u32,
    max_gradient_steps: u32,
    time_budget: Duration,
    device: &NdArrayDevice,
) -> Result<ConsolidationResult, String> {
    let deadline = Instant::now() + time_budget;

    // The actor's copy of what was recorded: this thread runs at idle priority and holds no
    // lock of the actor's, which would wait with it for as long as the scheduler leaves it.
    let replay_snapshot: Vec<TransitionSample> = {
        let (reply_tx, reply_rx) = oneshot::channel();
        actor_tx
            .blocking_send(ActorCmd::ReplaySnapshot { reply: reply_tx })
            .map_err(|_| "the actor is gone: nothing was learned".to_string())?;
        reply_rx.blocking_recv().map_err(|_| "the actor is gone: nothing was learned".to_string())?
    };

    let cap_floor = replay_capacity.max(4);
    let min_required = if accepted_dto.generation == 0 {
        MIN_ADMISSION_TRANSITIONS.min(cap_floor)
    } else {
        4usize.min(cap_floor)
    };
    if replay_snapshot.len() < min_required {
        info!(
            generation = accepted_dto.generation,
            have = replay_snapshot.len(),
            need = min_required,
            "deferring QNM shadow consolidation until replay.ring reaches transition floor"
        );
        return Ok(ConsolidationResult {
            promoted_new_generation: false,
            active_model_generation: accepted_dto.generation,
            validation_jepa_loss: 0.0,
            validation_max_psi_residual: 0.0,
            steps_run: 0,
        });
    }

    // Disjoint 75% train / 25% holdout split (`2..=8` newest transitions held out)
    let holdout_len = (replay_snapshot.len() / 4).clamp(1, 8);
    let split_at = replay_snapshot.len() - holdout_len;
    let train_pool = &replay_snapshot[..split_at];
    let holdout_slice: Vec<TransitionSample> = replay_snapshot[split_at..].to_vec();

    // Reconstruct active inner baseline to measure pre-consolidation holdout loss
    let (active_inner, active_ema_inner) =
        QnmWorldModel::<CpuBackend>::from_checkpoint_dto(accepted_dto, expected_cfg, device)
            .map_err(|e| format!("failed to reconstruct active baseline: {e}"))?;

    let active_holdout_loss = evaluate_shadow_loss(
        &active_inner,
        &active_ema_inner,
        &holdout_slice,
        loss_cfg,
        device,
    )
    .map_err(|e| format!("active holdout evaluation failed: {e}"))?
    .holdout_jepa_cost_loss;

    let batch_size = train_pool.len().clamp(1, 4);
    let mut steps_run = 0u32;
    for _ in 0..max_gradient_steps {
        if steps_run > 0 && Instant::now() >= deadline {
            break;
        }
        let mut mini_batch = Vec::with_capacity(batch_size);
        for k in 0..batch_size {
            let idx = (*batch_cursor + k) % train_pool.len();
            mini_batch.push(train_pool[idx].clone());
        }
        *batch_cursor = (*batch_cursor + batch_size) % train_pool.len();

        trainer
            .train_step(shadow_model, shadow_ema, &mini_batch, device)
            .map_err(|e| format!("shadow train_step failed: {e}"))?;
        steps_run += 1;
        // Yield cooperatively so SCHED_IDLE never hogs cache lines on single-core VMs
        std::thread::yield_now();
    }

    let mut candidate_inner = shadow_model.to_inner();
    candidate_inner.generation = accepted_dto.generation + 1;
    let candidate_ema_inner = shadow_ema.to_inner();

    let anchors = AnchorValidationSet {
        rollout_cases: genesis_rollouts.to_vec(),
        holdout_transitions: holdout_slice,
    };

    let verdict = gate
        .validate_candidate(
            algebra,
            &candidate_inner,
            &candidate_ema_inner,
            active_holdout_loss,
            &anchors,
            loss_cfg,
            device,
        )
        .map_err(|e| format!("InvariantGate validation error: {e}"))?;

    if verdict.accepted {
        *consecutive_rejections = 0;
        shadow_model.generation = candidate_inner.generation;
        let new_dto = candidate_inner.export_checkpoint_dto(Some(&candidate_ema_inner));
        // The actor writes it and uses it then; one it could not write is used by nobody, and
        // this pass's weights go back to the model in use.
        let (ack_tx, ack_rx) = oneshot::channel();
        let handed = actor_tx
            .blocking_send(ActorCmd::PromoteModel {
                model: Arc::new(candidate_inner),
                checkpoint: Box::new(new_dto.clone()),
                ack: ack_tx,
            })
            .map_err(|_| "the actor is gone: the admitted model is not used".to_string())
            .and_then(|()| ack_rx.blocking_recv().map_err(|_| "the actor is gone: the admitted model is not used".to_string()))
            .and_then(|written| written);
        if let Err(why) = handed {
            shadow_model.generation = accepted_dto.generation;
            if let Ok((rev_m, rev_e)) = QnmWorldModel::<TrainBackend>::from_checkpoint_dto(accepted_dto, expected_cfg, device) {
                *shadow_model = rev_m;
                *shadow_ema = rev_e;
                *trainer = ShadowTrainer::new(*loss_cfg);
            }
            return Err(why);
        }
        *accepted_dto = new_dto;

        info!(
            generation = accepted_dto.generation,
            steps_run,
            holdout_loss = verdict.candidate_holdout_loss,
            active_holdout_loss = verdict.active_holdout_loss,
            max_midpoint_iters = verdict.max_midpoint_iters_observed,
            first_step_initial_residual = verdict.first_step_initial_residual,
            max_step_residual = verdict.max_step_residual_observed,
            max_psi_residual = verdict.max_psi_residual,
            "InvariantGate passed; promoted new active QNM generation"
        );
        Ok(ConsolidationResult {
            promoted_new_generation: true,
            active_model_generation: accepted_dto.generation,
            validation_jepa_loss: verdict.candidate_holdout_loss,
            validation_max_psi_residual: verdict.max_psi_residual,
            steps_run,
        })
    } else {
        let can_accumulate = matches!(
            verdict.rejection,
            Some(GateRejection::HoldoutLossRegression { candidate_loss, .. }) if candidate_loss.is_finite()
        ) && (*consecutive_rejections + 1) < MAX_SHADOW_REJECTION_PATIENCE;

        if can_accumulate {
            *consecutive_rejections += 1;
            info!(
                rejection = ?verdict.rejection,
                steps_run,
                consecutive_rejections = *consecutive_rejections,
                max_midpoint_iters = verdict.max_midpoint_iters_observed,
                "InvariantGate deferred promotion on holdout loss; retaining shadow weights and AdamW state for next window"
            );
        } else {
            *consecutive_rejections = 0;
            warn!(
                rejection = ?verdict.rejection,
                steps_run,
                first_step_initial_residual = verdict.first_step_initial_residual,
                max_step_residual = verdict.max_step_residual_observed,
                "InvariantGate rejected shadow checkpoint; reverting shadow weights to active generation"
            );
            if let Ok((rev_m, rev_e)) = QnmWorldModel::<TrainBackend>::from_checkpoint_dto(
                accepted_dto,
                expected_cfg,
                device,
            ) {
                *shadow_model = rev_m;
                *shadow_ema = rev_e;
                *trainer = ShadowTrainer::new(*loss_cfg);
            }
        }
        Ok(ConsolidationResult {
            promoted_new_generation: false,
            active_model_generation: accepted_dto.generation,
            validation_jepa_loss: verdict.candidate_holdout_loss,
            validation_max_psi_residual: verdict.max_psi_residual,
            steps_run,
        })
    }
}

fn build_genesis_anchor_cases(
    alg: &GraphPoissonAlgebra,
    cfg: &CouplingConfig,
) -> Vec<AnchorRolloutCase> {
    let mg_cfg = MultigraphConfig {
        memory_dim: cfg.d_model,
        external_feature_dim: cfg.d_ext,
        ..MultigraphConfig::default()
    };
    let mg = TemporalMultigraph::from_sealed_algebra(alg, mg_cfg);
    let ego = mg.extract_ego_subgraph(0, &[]);

    let make_state = |seed: u64| -> DVector<f64> {
        let mut rng = DeterministicRng::new(seed);
        let mut v = DVector::from_iterator(
            alg.vertex_dim(),
            (0..alg.vertex_dim()).map(|_| f64::from(rng.uniform(1.0))),
        );
        let h0 = alg.baseline_h0(&v);
        if h0 > 1e-12 {
            v *= (1.0 / h0).sqrt();
        }
        v
    };

    let x0 = make_state(101);
    let x1 = make_state(202);
    vec![
        AnchorRolloutCase {
            label: "genesis_anchor_0".to_string(),
            ego: ego.clone(),
            initial_state: x0.clone(),
            candidate_charge: Some(alg.w_seal().to_vec()),
            expected_vertex_casimir: Some(alg.vertex_casimir_coords(&x0)),
        },
        AnchorRolloutCase {
            label: "genesis_anchor_1".to_string(),
            ego,
            initial_state: x1.clone(),
            candidate_charge: Some(alg.w_seal().to_vec()),
            expected_vertex_casimir: Some(alg.vertex_casimir_coords(&x1)),
        },
    ]
}

/// Applies `libc::SCHED_IDLE` (`sched_priority = 0`, unprivileged on Linux $\ge 2.6.23$)
/// and `nice(19)` to the calling shadow-learner OS thread.
pub fn apply_sched_idle_to_current_thread() -> LearnerSchedStatus {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `sched_param` is POD initialized with `sched_priority = 0`, which is the only
        // valid priority for `SCHED_IDLE` on Linux (`tid = 0` targets the calling thread).
        let sched_idle_applied = unsafe {
            let mut param: libc::sched_param = std::mem::zeroed();
            param.sched_priority = 0;
            libc::sched_setscheduler(0, libc::SCHED_IDLE, &raw const param) == 0
        };
        // SAFETY: `setpriority(PRIO_PROCESS, 0, 19)` lowers only the calling Linux thread's nice value.
        let nice_low_applied = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) == 0 };
        LearnerSchedStatus {
            sched_idle_applied,
            nice_low_applied,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        LearnerSchedStatus {
            sched_idle_applied: false,
            nice_low_applied: false,
        }
    }
}
