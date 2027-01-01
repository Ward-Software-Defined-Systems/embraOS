//! The actor and the learner, driven by their own commands, with no port and no trust service.
//!
//! The actor owns the store and the ring of recorded transitions; the learner holds nothing of
//! the actor's and is handed what it needs. These tests hold what follows from that: what makes
//! a transition, what is used of a model that could not be written, how many scored calls are
//! held, and that a learner that is busy piles nothing up.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use burn_ndarray::{NdArray, NdArrayDevice};
use embra_common::proto::qnm::v1::OutcomeRecord;
use embra_qnm::{
    CandidateActionSpec, CouplingConfig, DEFAULT_EMA_TAU, EmaTargetEncoder, GraphPoissonAlgebra,
    QnmWorldModel, RawGraphEdge, RawGraphNode, RawIdentityGraph, TransitionSample,
};
use embra_qnmd::actor::{
    ActorCmd, MAX_PENDING_ACTIONS, PendingActionContext, RuntimeShared, spawn_sealed_actor,
};
use embra_qnmd::ingest::IngestHandle;
use embra_qnmd::learner::{LEARNER_BUSY, spawn_shadow_learner};
use embra_qnmd::storage::QnmStore;
use tokio::sync::{mpsc, oneshot};

type Cpu = NdArray<f32>;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("embra-qnmd-actor-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Six nodes in a row: a soul's graph small enough for a model made in a test.
fn six_in_a_row() -> Arc<GraphPoissonAlgebra> {
    let node = |id: &str, node_type: &str| RawGraphNode { id: id.into(), node_type: node_type.into(), text: id.into() };
    let edge = |src: &str, dst: &str| RawGraphEdge { src: src.into(), dst: dst.into(), relation: "related_to".into(), weight: 1.0 };
    Arc::new(
        GraphPoissonAlgebra::from_graph_unweighted(&RawIdentityGraph {
            name: Some("SixInARow".to_string()),
            format: Some("graph.v1".to_string()),
            nodes: vec![node("n0", "self"), node("n1", "value"), node("n2", "value"), node("n3", "value"), node("n4", "trait"), node("n5", "trait")],
            edges: vec![edge("n0", "n1"), edge("n1", "n2"), edge("n2", "n3"), edge("n3", "n4"), edge("n4", "n5")],
        })
        .expect("an algebra of six nodes in a row"),
    )
}

fn model_of(algebra: &GraphPoissonAlgebra, generation: u64, seed: u64) -> QnmWorldModel<Cpu> {
    let cfg = CouplingConfig::for_algebra_dims(algebra.vertex_dim(), algebra.edge_dim());
    let mut model = QnmWorldModel::<Cpu>::init(cfg, seed, &NdArrayDevice::Cpu);
    model.generation = generation;
    model
}

/// An actor over a store in `dir`, which `shape` may change before it is handed over.
fn actor_in(dir: &std::path::Path, shape: impl FnOnce(QnmStore) -> QnmStore) -> (RuntimeShared, IngestHandle, Arc<GraphPoissonAlgebra>) {
    actor_of_generation(0, dir, shape)
}

/// The same, on a model of a generation: from 1 on it is an admitted one, under which the
/// arena is kept.
fn actor_of_generation(generation: u64, dir: &std::path::Path, shape: impl FnOnce(QnmStore) -> QnmStore) -> (RuntimeShared, IngestHandle, Arc<GraphPoissonAlgebra>) {
    let algebra = six_in_a_row();
    let (store, recorded) = QnmStore::open(dir, 16, Some(algebra.vertex_dim())).expect("a store");
    let (ingest, ingest_rx) = IngestHandle::channel();
    let runtime = spawn_sealed_actor(algebra.clone(), "a".repeat(64), Arc::new(model_of(&algebra, generation, 7)), false, recorded, shape(store), ingest_rx);
    (runtime, ingest, algebra)
}

/// A scored call as the port registers it: the graph's view and the arena as they are now.
fn scored(runtime: &RuntimeShared, action_id: &str) -> PendingActionContext {
    let now = runtime.published.load_full();
    PendingActionContext {
        action_id: action_id.to_string(),
        ego_t: now.ego_subgraph.clone().expect("the graph's view"),
        x_t: now.core_state.clone(),
        action: CandidateActionSpec {
            action_id: action_id.to_string(),
            action_kind: "tool_call".to_string(),
            target_name: "remember".to_string(),
            arg_embedding: vec![0.25; 16],
            touched_node_ids: Vec::new(),
            mutates_state: true,
        },
    }
}

async fn outcome_of(runtime: &RuntimeShared, action_id: &str) -> embra_common::proto::qnm::v1::RecordAck {
    let (reply, answer) = oneshot::channel();
    let record = OutcomeRecord { session_id: "main".into(), action_id: action_id.into(), succeeded: true, guardian_blocked: false, observed_latency_ms: 3.0, resource_delta: 0.0, swarm_budget_delta: 0.0, timestamp_ms: 10 };
    runtime.actor_tx.send(ActorCmd::RecordOutcome { record, reply }).await.expect("the actor takes it");
    answer.await.expect("the actor answers").expect("the outcome is taken")
}

async fn recorded_so_far(runtime: &RuntimeShared) -> Vec<TransitionSample> {
    let (reply, answer) = oneshot::channel();
    runtime.actor_tx.send(ActorCmd::ReplaySnapshot { reply }).await.expect("the actor takes it");
    answer.await.expect("the actor's copy")
}

async fn stopped(runtime: &RuntimeShared) {
    let (ack, done) = oneshot::channel();
    runtime.actor_tx.send(ActorCmd::Shutdown { ack }).await.expect("the actor takes it");
    done.await.expect("the actor wrote and ended");
}

/// A transition is what a scored call came to. The outcome of a call that was never scored
/// makes none: there is no graph and no arena it began from, and the stand-in the prototype
/// made up carried the outcome itself in what the model was to predict it from.
#[tokio::test]
async fn a_transition_is_what_a_scored_call_came_to_and_none_is_made_up_for_another() {
    let dir = scratch_dir("scored");
    let (runtime, _ingest, _) = actor_in(&dir, |store| store);

    let never = outcome_of(&runtime, "never-scored").await;
    assert!(!never.recorded && never.replay_ring_len == 0, "{never:?}");
    assert_eq!(runtime.unscored_outcomes.load(Ordering::Relaxed), 1);
    assert!(recorded_so_far(&runtime).await.is_empty());

    runtime.actor_tx.send(ActorCmd::RegisterPreFlightCandidates { contexts: vec![scored(&runtime, "call-1")] }).await.unwrap();
    let first = outcome_of(&runtime, "call-1").await;
    assert!(first.recorded && first.replay_ring_len == 1, "{first:?}");
    // The call's start was used up by its outcome: told again, it makes nothing.
    let again = outcome_of(&runtime, "call-1").await;
    assert!(!again.recorded && again.replay_ring_len == 1, "{again:?}");

    let kept = recorded_so_far(&runtime).await;
    assert_eq!(kept.len(), 1);
    assert_eq!((kept[0].action.target_name.as_str(), kept[0].action.mutates_state, kept[0].action.arg_embedding.len()), ("remember", true, 16), "the call as it was scored");
    assert_eq!(runtime.replay_entries.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.unscored_outcomes.load(Ordering::Relaxed), 2);

    stopped(&runtime).await;
    // What was recorded is on the disk, and a start reads it back.
    let (_, read_back) = QnmStore::open(&dir, 16, Some(6)).unwrap();
    assert_eq!(read_back.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The actor holds a bounded number of scored calls for their outcomes, the oldest going first.
#[tokio::test]
async fn as_many_scored_calls_are_held_as_the_bound_says_and_the_oldest_goes_first() {
    let dir = scratch_dir("held");
    let (runtime, _ingest, _) = actor_in(&dir, |store| store);
    let contexts: Vec<PendingActionContext> = (0..=MAX_PENDING_ACTIONS).map(|n| scored(&runtime, &format!("call-{n}"))).collect();
    runtime.actor_tx.send(ActorCmd::RegisterPreFlightCandidates { contexts }).await.unwrap();

    let oldest = outcome_of(&runtime, "call-0").await;
    assert!(!oldest.recorded, "one more than the bound was scored: the oldest is let go");
    let second = outcome_of(&runtime, "call-1").await;
    let newest = outcome_of(&runtime, &format!("call-{MAX_PENDING_ACTIONS}")).await;
    assert!(second.recorded && newest.recorded, "{second:?} {newest:?}");
    stopped(&runtime).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A model the learner admitted is written before it is used, and one that could not be
/// written is used by nobody: the service would start again without it, with an arena that
/// a model nobody kept had moved.
#[tokio::test]
async fn a_model_is_written_before_it_is_used_and_one_that_cannot_be_written_is_not_used() {
    let promote = |runtime: &RuntimeShared, algebra: &GraphPoissonAlgebra| {
        let model = model_of(algebra, 1, 11);
        let ema = EmaTargetEncoder::from_online(&model.encoder, DEFAULT_EMA_TAU);
        let checkpoint = Box::new(model.export_checkpoint_dto(Some(&ema)));
        let (ack, answer) = oneshot::channel();
        let sent = runtime.actor_tx.clone();
        async move {
            sent.send(ActorCmd::PromoteModel { model: Arc::new(model), checkpoint, ack }).await.expect("the actor takes it");
            answer.await.expect("the actor answers")
        }
    };
    let generation = |runtime: &RuntimeShared| runtime.published.load().model.as_ref().map(|model| model.generation);

    // A disk with less room than DATA keeps free.
    let full = scratch_dir("full");
    let (runtime, _ingest, algebra) = actor_in(&full, |store| store.with_floor(u64::MAX));
    let refused = promote(&runtime, &algebra).await.expect_err("nothing is written");
    assert!(refused.starts_with("the model could not be written: ") && refused.contains("nothing is written"), "{refused}");
    assert_eq!(generation(&runtime), Some(0), "the model in use is the one before");
    assert!(!full.join("checkpoints/active.cbor").exists());
    stopped(&runtime).await;

    // One with room.
    let room = scratch_dir("room");
    let (runtime, _ingest, algebra) = actor_in(&room, |store| store);
    promote(&runtime, &algebra).await.expect("written");
    assert_eq!(generation(&runtime), Some(1));
    assert!(room.join("checkpoints/active.cbor").exists() && room.join("checkpoints/active.sha256").exists());
    assert!(!runtime.published.load().degraded_baseline_only);
    stopped(&runtime).await;
    for dir in [full, room] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The service shares DATA with the databases, which need room to go on. While less is free
/// than DATA keeps in reserve it writes nothing: a scored call's outcome is answered with the
/// reason and makes no transition, and the arena is not written at the stop. With room, both
/// are.
#[tokio::test]
async fn nothing_is_written_while_data_has_less_than_its_reserve_free() {
    let told = |runtime: &RuntimeShared| {
        let sent = runtime.actor_tx.clone();
        let context = scored(runtime, "call-1");
        async move {
            sent.send(ActorCmd::RegisterPreFlightCandidates { contexts: vec![context] }).await.unwrap();
            let (reply, answer) = oneshot::channel();
            let record = OutcomeRecord { session_id: "main".into(), action_id: "call-1".into(), succeeded: true, guardian_blocked: false, observed_latency_ms: 3.0, resource_delta: 0.0, swarm_budget_delta: 0.0, timestamp_ms: 10 };
            sent.send(ActorCmd::RecordOutcome { record, reply }).await.unwrap();
            answer.await.expect("the actor answers")
        }
    };
    let ring_bytes = |dir: &std::path::Path| std::fs::metadata(dir.join("replay.ring")).map_or(0, |file| file.len());

    let full = scratch_dir("reserve-full");
    let (runtime, _ingest, _) = actor_of_generation(1, &full, |store| store.with_floor(u64::MAX));
    let refused = told(&runtime).await.expect_err("nothing is recorded");
    assert!(refused.starts_with("failed to record transition: ") && refused.contains("nothing is written"), "{refused}");
    assert_eq!(runtime.replay_entries.load(Ordering::Relaxed), 0);
    stopped(&runtime).await;
    assert_eq!(ring_bytes(&full), 0, "no transition reached the disk");
    assert!(!full.join("state.cbor").exists(), "and the arena was not written at the stop");

    let room = scratch_dir("reserve-room");
    let (runtime, _ingest, _) = actor_of_generation(1, &room, |store| store);
    let taken = told(&runtime).await.expect("recorded");
    assert!(taken.recorded && taken.replay_ring_len == 1, "{taken:?}");
    stopped(&runtime).await;
    assert!(ring_bytes(&room) > 0);
    assert!(room.join("state.cbor").exists() && room.join("state.sha256").exists(), "under an admitted model the arena is written at the stop");
    for dir in [full, room] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The learner runs at idle priority, and a machine that is busy leaves it waiting. What it is
/// asked meanwhile does not pile up: one pass waits behind the one that runs, and a further one
/// is told that the learner is busy. It reads the ring by asking the actor for a copy, and with
/// fewer transitions than it needs it learns nothing and says so.
#[tokio::test]
async fn one_pass_waits_behind_the_one_that_runs_and_a_further_one_is_told_the_learner_is_busy() {
    let algebra = six_in_a_row();
    let model = model_of(&algebra, 0, 7);
    let ema = EmaTargetEncoder::from_online(&model.encoder, DEFAULT_EMA_TAU);
    // The test is the actor: it sees what the learner asks and answers when it chooses.
    let (actor_tx, mut asked) = mpsc::channel::<ActorCmd>(4);
    let learner = spawn_shadow_learner(algebra, model.export_checkpoint_dto(Some(&ema)), 16, actor_tx);

    let first = tokio::spawn({
        let learner = learner.clone();
        async move { learner.trigger_consolidation(4, 50).await }
    });
    // The pass that runs has asked for the actor's copy of the ring, and waits for it.
    let Some(ActorCmd::ReplaySnapshot { reply: first_copy }) = asked.recv().await else {
        panic!("the learner asks the actor for what was recorded, and for nothing before it");
    };
    // The second is handed over at its first poll and waits in the learner's queue; it has no
    // answer yet.
    let mut second = Box::pin(learner.trigger_consolidation(4, 50));
    tokio::select! {
        biased;
        early = &mut second => panic!("the second pass was answered while the first runs: {early:?}"),
        () = std::future::ready(()) => {}
    }
    // A third finds the queue full, and is told so at once: at its first poll.
    let mut third = Box::pin(learner.trigger_consolidation(4, 50));
    let busy = tokio::select! {
        biased;
        answered = &mut third => answered.expect_err("the queue holds one"),
        () = std::future::ready(()) => panic!("a third pass was taken into the learner's queue, which holds one"),
    };
    assert_eq!(busy, LEARNER_BUSY);
    assert_eq!(busy, "a learning pass waits already behind the one that runs");

    first_copy.send(Vec::new()).expect("the learner waits for it");
    let nothing_learned = first.await.unwrap().expect("a pass with too little to learn from is no fault");
    assert_eq!((nothing_learned.steps_run, nothing_learned.promoted_new_generation, nothing_learned.active_model_generation), (0, false, 0));
    // The pass that waited runs now, and asks for its own copy.
    let Some(ActorCmd::ReplaySnapshot { reply: second_copy }) = asked.recv().await else {
        panic!("the second pass asks for its copy");
    };
    second_copy.send(Vec::new()).expect("the learner waits for it");
    let waited = second.await.expect("the pass that waited ran");
    assert_eq!((waited.steps_run, waited.promoted_new_generation), (0, false));
    // And with room in its queue again, the learner takes the next.
    let next = tokio::spawn({
        let learner = learner.clone();
        async move { learner.trigger_consolidation(4, 50).await }
    });
    let Some(ActorCmd::ReplaySnapshot { reply }) = asked.recv().await else {
        panic!("the next pass asks for its copy");
    };
    reply.send(Vec::new()).expect("the learner waits for it");
    next.await.unwrap().expect("taken and run");
}
