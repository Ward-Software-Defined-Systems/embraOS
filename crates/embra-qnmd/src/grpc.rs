//! Loopback TLS 1.3 Tonic implementation of `embra.qnm.v1.QnmService` (`QNM-BRIDGE-SPEC.md` §4).
//!
//! Takes each call by the caller's client certificate (`embra-brain` for everything,
//! `embra-swarmd` for what it tells of the swarm; a caller without one may ask the health, as
//! embrad does, and nothing else) and executes non-mutating hot-path
//! rollouts (`EvaluatePreFlight`, `QueryCognitiveFrame`) directly against wait-free `ArcSwap`
//! snapshots on `tokio::task::spawn_blocking`.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use burn_ndarray::NdArrayDevice;
use embra_common::proto::common::{HealthCheckRequest, HealthCheckResponse, HealthStatus};
use embra_common::proto::qnm::v1::qnm_service_server::QnmService;
use embra_common::proto::qnm::v1::{
    AttributionAnchor as WireAttribution, CandidateAction, CandidateEvaluation,
    CognitiveFrameRequest, CognitiveFrameResponse, ConsolidationRequest, ConsolidationResponse,
    EpochStateSummary, ForesightNode as WireForesightNode, GateDecision as WireGateDecision,
    HealthRequest, HealthResponse, OutcomeRecord, PreFlightRequest, PreFlightResponse,
    PushWorldDeltasRequest, RecordAck,
};
use embra_common::tls::{self, Caller, Callers};
use embra_qnm::{
    CandidateActionSpec, CognitiveFrameQuery, GateDecision as CoreGateDecision, PreFlightPolicy,
    evaluate_preflight, query_cognitive_frame,
};
use tokio::sync::oneshot;
use tonic::{Request, Response, Status};

use crate::actor::{ActorCmd, PendingActionContext, RuntimeShared};
use crate::ingest::{IngestHandle, NotTaken};
use embra_common::qnm_wire::{self, Teller};
use crate::learner::LearnerHandle;

/// Loopback client certificates accepted by `embra-qnmd`'s TLS 1.3 handshake.
pub const LOOPBACK_CERT_CALLERS: &[&str] = &["embra-brain", "embra-swarmd"];

/// Returns the `Callers::OneOfOrNone` configuration for `embra-qnmd` (`embra-brain` and
/// `embra-swarmd` by client certificate, plus connections without one, which may ask the
/// health alone: embrad's look).
pub fn loopback_callers() -> Callers {
    Callers::OneOfOrNone(
        LOOPBACK_CERT_CALLERS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcScope {
    /// Full cognitive/governance control (`embra-brain` client cert alone).
    BrainOnly,
    /// What the service is told (`embra-brain`, `embra-swarmd`): nobody without a certificate
    /// tells it anything, whatever token the caller shows.
    WorldDeltas,
    /// Read-only invariant & health checks (`embra-brain`, `embra-swarmd`, or a caller without
    /// a certificate).
    Health,
}

/// Tonic gRPC service handler backed by wait-free `ArcSwap` snapshots and decoupled actor/learner channels.
pub struct QnmGrpcService {
    runtime: RuntimeShared,
    ingest: Option<IngestHandle>,
    learner: Option<LearnerHandle>,
    started_at: Instant,
    unready_reason: Option<String>,
    /// The requests that found the queue full and were not taken.
    not_taken_full: std::sync::atomic::AtomicU64,
}

/// What a teller is answered whose request found the queue full.
pub const QUEUE_FULL: &str = "the QNM service has as much to take in as it holds: this was not taken";

impl QnmGrpcService {
    pub fn active(
        runtime: RuntimeShared,
        ingest: IngestHandle,
        learner: LearnerHandle,
    ) -> Self {
        Self {
            runtime,
            ingest: Some(ingest),
            learner: Some(learner),
            started_at: Instant::now(),
            unready_reason: None,
            not_taken_full: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn standby(runtime: RuntimeShared, reason: String) -> Self {
        Self {
            runtime,
            ingest: None,
            learner: None,
            started_at: Instant::now(),
            unready_reason: Some(reason),
            not_taken_full: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn authorize<T>(&self, request: &Request<T>, scope: RpcScope) -> Result<(), Status> {
        let cert_service = Caller::of(request).and_then(|c| c.service.as_deref());
        let allowed = matches!(
            (scope, cert_service),
            (_, Some("embra-brain")) | (RpcScope::WorldDeltas | RpcScope::Health, Some("embra-swarmd")) | (RpcScope::Health, None)
        );

        if allowed {
            Ok(())
        } else {
            let who = cert_service.unwrap_or("a caller without a client certificate");
            Err(Status::permission_denied(format!(
                "{who} is not permitted to invoke this QnmService method"
            )))
        }
    }

    fn ensure_ready_reason(&self) -> Status {
        Status::failed_precondition(
            self.unready_reason
                .as_deref()
                .unwrap_or("embra-qnmd is in unsealed/standby mode"),
        )
    }
}

#[tonic::async_trait]
impl QnmService for QnmGrpcService {
    async fn push_world_deltas(
        &self,
        request: Request<PushWorldDeltasRequest>,
    ) -> Result<Response<EpochStateSummary>, Status> {
        self.authorize(&request, RpcScope::WorldDeltas)?;
        let Some(ingest) = &self.ingest else {
            return Err(self.ensure_ready_reason());
        };
        // Who tells is the certificate's word; what each may tell is held here, before it is queued.
        let Some(teller) = Teller::of(Caller::of(&request).and_then(|c| c.service.as_deref())) else {
            return Err(Status::permission_denied("nobody but the brain and the swarm service tells the QNM service anything"));
        };
        let snap = self.runtime.published.load_full();
        let Some(algebra) = snap.algebra.clone() else {
            return Err(self.ensure_ready_reason());
        };
        let sealed: std::collections::HashSet<&str> = algebra.ids().iter().map(String::as_str).collect();
        let told = qnm_wire::admit(teller, request.into_inner(), &|id| sealed.contains(id)).map_err(|why| {
            // The rule and the place, which hold nothing of what was sent.
            tracing::warn!(teller = teller.name(), "a request was refused whole: {why}");
            Status::invalid_argument(why)
        })?;
        let summary = ingest.submit(told).await.map_err(|not_taken| match not_taken {
            NotTaken::Full => {
                // Said at the first, and then each time the count doubles: a teller that goes on
                // sending into a full queue must not fill the log as well.
                let so_far = self.not_taken_full.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if so_far.is_power_of_two() {
                    tracing::warn!(teller = teller.name(), so_far, "the queue is full: a request was not taken");
                }
                Status::resource_exhausted(QUEUE_FULL)
            }
            NotTaken::Stopping => Status::unavailable("the QNM service is stopping"),
            NotTaken::Failed(why) => Status::internal(why),
        })?;
        Ok(Response::new(summary))
    }

    async fn evaluate_pre_flight(
        &self,
        request: Request<PreFlightRequest>,
    ) -> Result<Response<PreFlightResponse>, Status> {
        self.authorize(&request, RpcScope::BrainOnly)?;
        let snap = self.runtime.published.load_full();
        if !snap.ready {
            return Err(self.ensure_ready_reason());
        }
        let (Some(alg), Some(model), Some(ego)) = (
            snap.algebra.clone(),
            snap.model.clone(),
            snap.ego_subgraph.clone(),
        ) else {
            return Err(self.ensure_ready_reason());
        };

        let req = request.into_inner();
        if let Some(why) = qnm_wire::scored_fault(&req) {
            return Err(Status::invalid_argument(why));
        }
        let horizon = if req.horizon_steps == 0 {
            2
        } else {
            (req.horizon_steps as usize).min(8)
        };
        let specs: Vec<CandidateActionSpec> = req
            .candidates
            .into_iter()
            .map(convert_candidate_action)
            .collect();
        let x_t = snap.core_state.clone();
        let epoch_id = snap.epoch_id;
        let actor_tx = self.runtime.actor_tx.clone();

        // Execute pure CPU rollout on blocking pool so Tokio I/O workers remain completely free
        let (batch_out, contexts) = tokio::task::spawn_blocking(move || {
            let policy = PreFlightPolicy {
                horizon_steps: horizon,
                ..PreFlightPolicy::default()
            };
            let out = evaluate_preflight(
                &alg,
                &model,
                &ego,
                &x_t,
                &specs,
                &policy,
                &NdArrayDevice::Cpu,
            )
            .map_err(|e| Status::internal(format!("evaluate_preflight failed: {e}")))?;

            let contexts: Vec<PendingActionContext> = specs
                .into_iter()
                .map(|s| PendingActionContext {
                    action_id: s.action_id.clone(),
                    ego_t: ego.clone(),
                    x_t: x_t.clone(),
                    action: s,
                })
                .collect();
            Ok::<_, Status>((out, contexts))
        })
        .await
        .map_err(|e| Status::internal(format!("pre-flight worker panicked: {e}")))??;

        if !contexts.is_empty() {
            let _ = actor_tx.try_send(ActorCmd::RegisterPreFlightCandidates { contexts });
        }

        // Unadmitted (`generation == 0`) or degraded `H_0` models compute and report shadow scores
        // without blocking or escalating live tool calls before a checkpoint passes InvariantGate.
        let model_admitted =
            !snap.degraded_baseline_only && batch_out.model_generation >= 1;

        let evaluations = batch_out
            .evaluations
            .into_iter()
            .map(|ev| {
                let wire_decision = if model_admitted {
                    map_gate_decision(ev.decision) as i32
                } else {
                    WireGateDecision::GateProceed as i32
                };
                CandidateEvaluation {
                    action_id: ev.action_id,
                    decision: wire_decision,
                    boundary_stress: ev.boundary_stress,
                    hamiltonian_delta: ev.hamiltonian_delta,
                    epistemic_surprise: ev.epistemic_surprise,
                    predicted_failure_prob: ev.predicted_failure_prob,
                    predicted_block_prob: ev.predicted_guardian_block_prob,
                    predicted_latency_ms: ev.predicted_latency_ms,
                    predicted_resource_pressure: ev.predicted_resource_pressure,
                    top_attributions: ev
                        .top_attributions
                        .into_iter()
                        .map(|a| WireAttribution {
                            identity_anchor_id: a.identity_anchor_id,
                            world_node_id: a.world_node_id,
                            attention_weight: a.attention_weight,
                        })
                        .collect(),
                }
            })
            .collect();

        Ok(Response::new(PreFlightResponse {
            epoch_id,
            model_generation: batch_out.model_generation,
            evaluations,
        }))
    }

    async fn query_cognitive_frame(
        &self,
        request: Request<CognitiveFrameRequest>,
    ) -> Result<Response<CognitiveFrameResponse>, Status> {
        self.authorize(&request, RpcScope::BrainOnly)?;
        let snap = self.runtime.published.load_full();
        if !snap.ready {
            return Err(self.ensure_ready_reason());
        }
        let (Some(alg), Some(model), Some(ego)) = (
            snap.algebra.clone(),
            snap.model.clone(),
            snap.ego_subgraph.clone(),
        ) else {
            return Err(self.ensure_ready_reason());
        };

        let req = request.into_inner();
        if let Some(why) = qnm_wire::frame_fault(&req) {
            return Err(Status::invalid_argument(why));
        }
        let max_nodes = if req.max_foresight_nodes == 0 {
            16
        } else {
            (req.max_foresight_nodes as usize).min(128)
        };
        let query = CognitiveFrameQuery {
            turn_embedding: req.turn_embedding,
            seed_kg_node_ids: req.seed_kg_node_ids,
            max_foresight_nodes: max_nodes,
            horizon_steps: 2,
        };
        let x_t = snap.core_state.clone();
        let gate_copy = snap.epoch_gate.clone();

        let frame = tokio::task::spawn_blocking(move || {
            query_cognitive_frame(
                &alg,
                &model,
                &ego,
                &x_t,
                &query,
                &gate_copy,
                &NdArrayDevice::Cpu,
            )
            .map_err(|e| Status::internal(format!("query_cognitive_frame failed: {e}")))
        })
        .await
        .map_err(|e| Status::internal(format!("cognitive frame worker panicked: {e}")))??;

        // What a model nobody admitted predicts lifts no memory and ends no stretch of the
        // conversation: the frame says which model it is of, and carries neither. (A call's
        // score is held the same way above.) The readout stays, and names its generation.
        let model_generation = snap.model.as_ref().map_or(0, |model| model.generation);
        let model_admitted = !snap.degraded_baseline_only && model_generation >= 1;
        Ok(Response::new(CognitiveFrameResponse {
            epoch_id: frame.epoch_id,
            epoch_boundary_crossed: model_admitted && frame.epoch_boundary_crossed,
            world_surprise: frame.world_surprise,
            foresight_nodes: if model_admitted {
                frame
                    .foresight_nodes
                    .into_iter()
                    .map(|f| WireForesightNode {
                        kg_node_id: f.kg_node_id,
                        activation_score: f.activation_score,
                        predicted_step_offset: f.predicted_step_offset,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            model_generation,
            model_admitted,
            structured_readout_block: frame.structured_readout_block,
        }))
    }

    async fn record_outcome(
        &self,
        request: Request<OutcomeRecord>,
    ) -> Result<Response<RecordAck>, Status> {
        self.authorize(&request, RpcScope::BrainOnly)?;
        let snap = self.runtime.published.load();
        if !snap.ready {
            return Err(self.ensure_ready_reason());
        }
        let record = request.into_inner();
        if let Some(why) = qnm_wire::outcome_fault(&record) {
            return Err(Status::invalid_argument(why));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.runtime
            .actor_tx
            .send(ActorCmd::RecordOutcome {
                record,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Status::unavailable("embra-qnmd state actor is stopping"))?;
        let ack = reply_rx
            .await
            .map_err(|_| Status::unavailable("embra-qnmd state actor dropped outcome reply"))?
            .map_err(Status::internal)?;
        Ok(Response::new(ack))
    }

    async fn get_health_and_invariants(
        &self,
        request: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        self.authorize(&request, RpcScope::Health)?;
        let snap = self.runtime.published.load();
        let active_gen = snap.model.as_ref().map_or(0, |m| m.generation);
        let replay_len = self.runtime.replay_entries.load(Ordering::Relaxed);
        let model_admitted = snap.ready && !snap.degraded_baseline_only && active_gen >= 1;
        let authored_inertia = snap
            .algebra
            .as_ref()
            .is_some_and(|a| a.has_authored_inertia());

        Ok(Response::new(HealthResponse {
            ready: snap.ready,
            degraded_baseline_only: snap.degraded_baseline_only,
            active_model_generation: active_gen,
            psi_initial: snap.psi_initial,
            psi_current: snap.psi_current,
            psi_residual: snap.psi_residual,
            active_graph_nodes: snap.active_graph_nodes,
            replay_ring_entries: replay_len,
            epoch_id: snap.epoch_id,
            model_admitted,
            authored_inertia,
            standby_reason: self.unready_reason.clone().unwrap_or_default(),
        }))
    }

    async fn trigger_consolidation(
        &self,
        request: Request<ConsolidationRequest>,
    ) -> Result<Response<ConsolidationResponse>, Status> {
        self.authorize(&request, RpcScope::BrainOnly)?;
        let Some(learner) = &self.learner else {
            return Err(self.ensure_ready_reason());
        };
        let req = request.into_inner();
        let res = learner
            .trigger_consolidation(req.max_gradient_steps, req.time_budget_ms)
            .await
            .map_err(|why| if why == crate::learner::LEARNER_BUSY { Status::resource_exhausted(why) } else { Status::internal(why) })?;
        Ok(Response::new(ConsolidationResponse {
            promoted_new_generation: res.promoted_new_generation,
            active_model_generation: res.active_model_generation,
            validation_jepa_loss: res.validation_jepa_loss,
            validation_max_psi_residual: res.validation_max_psi_residual,
            steps_run: res.steps_run,
        }))
    }

    async fn health_check(
        &self,
        request: Request<HealthCheckRequest>,
    ) -> Result<Response<HealthCheckResponse>, Status> {
        self.authorize(&request, RpcScope::Health)?;
        let snap = self.runtime.published.load();
        let status = if snap.ready && !snap.degraded_baseline_only {
            HealthStatus::Healthy
        } else if snap.ready {
            HealthStatus::Degraded
        } else {
            HealthStatus::Unhealthy
        };
        let mut details = HashMap::new();
        details.insert("ready".to_string(), snap.ready.to_string());
        details.insert(
            "psi_residual".to_string(),
            format!("{:.3e}", snap.psi_residual),
        );
        details.insert(
            "generation".to_string(),
            snap.model.as_ref().map_or(0, |m| m.generation).to_string(),
        );
        if let Some(reason) = &self.unready_reason {
            details.insert("reason".to_string(), reason.clone());
        }
        Ok(Response::new(HealthCheckResponse {
            status: status as i32,
            service_name: tls::QNM_SERVICE.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds: self.started_at.elapsed().as_secs(),
            details,
        }))
    }
}

fn convert_candidate_action(ca: CandidateAction) -> CandidateActionSpec {
    CandidateActionSpec {
        action_id: ca.action_id,
        action_kind: ca.action_kind,
        target_name: ca.target_name,
        arg_embedding: ca.arg_embedding,
        touched_node_ids: ca.touched_node_ids,
        mutates_state: ca.mutates_state,
    }
}

const fn map_gate_decision(dec: CoreGateDecision) -> WireGateDecision {
    match dec {
        CoreGateDecision::Proceed => WireGateDecision::GateProceed,
        CoreGateDecision::EscalateReplicant => WireGateDecision::GateEscalateReplicant,
        CoreGateDecision::PreferAlternative => WireGateDecision::GatePreferAlternative,
        CoreGateDecision::HardHold => WireGateDecision::GateHardHold,
    }
}
