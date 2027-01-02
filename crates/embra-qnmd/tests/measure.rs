//! Figures of the QNM service at a soul's size, printed by a test that is run by hand:
//!
//! ```text
//! cargo test -p embra-qnmd --release --test measure -- --ignored --nocapture
//! ```
//!
//! It asserts nothing of what it measures: a bound on a measured time fails on a loaded machine
//! for no fault of the code. What it prints, for a made-up soul of each size: how long the
//! algebra takes to build, what a step of the arena costs when the service is told something,
//! what a score costs, how large a recorded transition is and how many the transitions file
//! holds, and what comes of the learner's passes: whether a model is admitted at all.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use burn_ndarray::{NdArray, NdArrayDevice};
use embra_common::proto::qnm::v1::{EdgeDelta, NodeDelta, OutcomeRecord, PushWorldDeltasRequest, Stratum};
use embra_qnm::{
    CandidateActionSpec, CouplingConfig, DEFAULT_EMA_TAU, EmaTargetEncoder, GraphPoissonAlgebra,
    PreFlightPolicy, QnmWorldModel, RawGraphEdge, RawGraphNode, RawIdentityGraph, evaluate_preflight,
};
use embra_qnmd::actor::{ActorCmd, PendingActionContext, RuntimeShared, spawn_sealed_actor};
use embra_qnmd::ingest::IngestHandle;
use embra_qnmd::learner::spawn_shadow_learner;
use embra_qnmd::storage::{MAX_REPLAY_RING_BYTES, QnmStore};
use tokio::sync::oneshot;

type Cpu = NdArray<f32>;

/// A made-up soul of `n` nodes, each linked to three others (its neighbour, the seventh and the
/// thirty-first after it): about the links a node that a shipped identity has.
fn soul_of(n: usize) -> RawIdentityGraph {
    let nodes = (0..n).map(|i| RawGraphNode { id: format!("n{i:03}"), node_type: if i == 0 { "self" } else { "value" }.into(), text: format!("node {i}") }).collect();
    let mut edges = Vec::new();
    for i in 0..n {
        for step in [1, 7, 31] {
            edges.push(RawGraphEdge { src: format!("n{i:03}"), dst: format!("n{:03}", (i + step) % n), relation: "related_to".into(), weight: 1.0 });
        }
    }
    RawIdentityGraph { name: Some(format!("Made{n}")), format: Some("graph.v1".into()), nodes, edges }
}

fn median(mut ms: Vec<f64>) -> f64 {
    ms.sort_by(|a, b| a.total_cmp(b));
    ms[ms.len() / 2]
}

fn told(turn: usize) -> PushWorldDeltasRequest {
    let figures = |seed: usize| (0..16).map(|k| ((seed * 31 + k * 17) % 97) as f32 / 97.0).collect::<Vec<f32>>();
    PushWorldDeltasRequest {
        emitter_service: "embra-brain".into(),
        nodes: vec![
            NodeDelta { node_id: format!("turn:main:{turn}"), stratum: Stratum::Cognitive as i32, node_kind: "SessionTurn".into(), removed: false, feature_vec: figures(turn), attrs: Default::default(), timestamp_ms: 1_000 + turn as u64 * 10 },
            NodeDelta { node_id: format!("memory.semantic:m{turn}"), stratum: Stratum::Cognitive as i32, node_kind: "KgSemantic".into(), removed: false, feature_vec: figures(turn + 500), attrs: Default::default(), timestamp_ms: 1_001 + turn as u64 * 10 },
        ],
        edges: vec![EdgeDelta { src_id: format!("turn:main:{turn}"), dst_id: format!("memory.semantic:m{turn}"), relation: "cites_memory".into(), removed: false, weight: 1.0, timestamp_ms: 1_002 + turn as u64 * 10 }],
    }
}

async fn measured(n: usize) {
    let dir: PathBuf = std::env::temp_dir().join(format!("embra-qnmd-measure-{n}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let began = Instant::now();
    let algebra = Arc::new(GraphPoissonAlgebra::from_graph_unweighted(&soul_of(n)).expect("an algebra"));
    println!("\n== a soul of {n} nodes: {} arena coordinates, {} charges; the algebra built in {:.0} ms", algebra.vertex_dim(), algebra.edge_dim(), began.elapsed().as_secs_f64() * 1000.0);

    let cfg = CouplingConfig::for_algebra_dims(algebra.vertex_dim(), algebra.edge_dim());
    let device = NdArrayDevice::Cpu;
    let model = QnmWorldModel::<Cpu>::init(cfg.clone(), 0x514e_4d31, &device);
    let ema = EmaTargetEncoder::from_online(&model.encoder, DEFAULT_EMA_TAU);
    let first = model.export_checkpoint_dto(Some(&ema));
    let (store, recorded) = QnmStore::open(&dir, 64, Some(algebra.vertex_dim())).expect("a store");
    let (ingest, ingest_rx) = IngestHandle::channel();
    let runtime: RuntimeShared = spawn_sealed_actor(algebra.clone(), "a".repeat(64), Arc::new(model), false, recorded, store, ingest_rx);
    let learner = spawn_shadow_learner(algebra.clone(), first, 64, runtime.actor_tx.clone());

    // What a step costs: the service is told of a turn and a memory, and answers once it stepped.
    let mut steps = Vec::new();
    for turn in 0..24 {
        let began = Instant::now();
        ingest.submit(told(turn)).await.expect("a step");
        steps.push(began.elapsed().as_secs_f64() * 1000.0);
    }
    println!("   a step of the arena, with what it is told: median {:.1} ms (first {:.1} ms, slowest {:.1} ms)", median(steps.clone()), steps[0], steps.iter().cloned().fold(0.0, f64::max));

    // What a score costs, and how large a transition is.
    let policy = PreFlightPolicy::default();
    let mut scores = Vec::new();
    let transitions = 24;
    let mut lengths = Vec::new();
    for call in 0..transitions {
        ingest.submit(told(100 + call)).await.expect("a step");
        let now = runtime.published.load_full();
        let (ego, x_t, model) = (now.ego_subgraph.clone().unwrap(), now.core_state.clone(), now.model.clone().unwrap());
        let spec = CandidateActionSpec { action_id: format!("call-{call}"), action_kind: "tool_call".into(), target_name: "remember".into(), arg_embedding: (0..16).map(|k| ((call * 13 + k) % 89) as f32 / 89.0).collect(), touched_node_ids: Vec::new(), mutates_state: true };
        let began = Instant::now();
        let out = evaluate_preflight(&algebra, &model, &ego, &x_t, std::slice::from_ref(&spec), &policy, &device).expect("a score");
        scores.push(began.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(out.evaluations.len(), 1);
        runtime.actor_tx.send(ActorCmd::RegisterPreFlightCandidates { contexts: vec![PendingActionContext { action_id: spec.action_id.clone(), ego_t: ego, x_t, action: spec }] }).await.unwrap();
        ingest.submit(told(200 + call)).await.expect("a step");
        let (reply, answer) = oneshot::channel();
        let record = OutcomeRecord { session_id: "main".into(), action_id: format!("call-{call}"), succeeded: call % 5 != 0, guardian_blocked: false, observed_latency_ms: 20.0 + call as f32, resource_delta: 0.01, swarm_budget_delta: 0.0, timestamp_ms: 5_000 + call as u64 };
        runtime.actor_tx.send(ActorCmd::RecordOutcome { record, reply }).await.unwrap();
        let ack = answer.await.unwrap().expect("recorded");
        assert!(ack.recorded);
        lengths.push(std::fs::metadata(dir.join("replay.ring")).map_or(0, |file| file.len()));
    }
    // A transition's size is what the file grew by when one was appended. Where the file shrank, the
    // store had cut it back to what fits three quarters of its size: the file's length over the
    // number recorded is then the size of no transition (this test once printed that).
    let each = lengths.windows(2).filter(|pair| pair[1] > pair[0]).map(|pair| pair[1] - pair[0]).max().unwrap_or(lengths[0]).max(1);
    let cuts = lengths.windows(2).filter(|pair| pair[1] < pair[0]).count();
    let (holds, after_a_cut) = (MAX_REPLAY_RING_BYTES / each, (MAX_REPLAY_RING_BYTES * 3 / 4 / each).max(4));
    println!("   a score of one call, the computing alone: median {:.1} ms (slowest {:.1} ms); the brain waits 250 ms for the whole request", median(scores.clone()), scores.iter().cloned().fold(0.0, f64::max));
    println!(
        "   a transition: {} KiB; the file's {} MiB hold {holds} of them and {after_a_cut} once the store has cut it back, which it did {cuts} times in these {transitions}; the service keeps 64 at most",
        each / 1024,
        MAX_REPLAY_RING_BYTES / (1024 * 1024)
    );

    // The learner's passes, as the brain asks for them while every session is idle.
    for pass in 1..=6 {
        let began = Instant::now();
        match learner.trigger_consolidation(16, 1500).await {
            Ok(came) => println!(
                "   learning pass {pass}: {} steps in {:.1} s; admitted {}; generation {}; the candidate's loss on held-out calls {:.4}; its drift {:e}",
                came.steps_run,
                began.elapsed().as_secs_f64(),
                came.promoted_new_generation,
                came.active_model_generation,
                came.validation_jepa_loss,
                came.validation_max_psi_residual
            ),
            Err(why) => println!("   learning pass {pass}: {why} (after {:.1} s)", began.elapsed().as_secs_f64()),
        }
    }
    let now = runtime.published.load_full();
    println!("   the model in use after them: generation {}", now.model.as_ref().map_or(0, |model| model.generation));

    let (ack, done) = oneshot::channel();
    runtime.actor_tx.send(ActorCmd::Shutdown { ack }).await.unwrap();
    let _ = done.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand"]
async fn the_services_figures_at_a_hundred_and_at_four_hundred_and_eighty_nodes_are_printed() {
    for n in [100, 480] {
        measured(n).await;
    }
}
