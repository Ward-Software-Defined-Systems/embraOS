//! gRPC service implementation for embra-brain.
//!
//! Bridges Phase 0 Brain + tools + sessions into a gRPC streaming interface.

mod attach;
mod ca;
mod learning_loop;
pub(crate) mod license;
pub(crate) mod login;
mod mirror;
mod native;
mod network;
mod notices;
mod provider_setup;
pub(crate) mod qnm;
mod questions;
mod slash;
mod swarm;
mod turn;
mod turn_gate;
mod theme;
mod font;
mod update;
mod web_token;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod turn_tests;
#[cfg(test)]
mod session_move_tests;

pub(crate) use attach::*;
use learning_loop::*;
pub(crate) use provider_setup::*;
pub(crate) use questions::{is_a_secret, refuse_a_secret, said_back, say_ended};
pub(crate) use slash::{NOT_ONE_WORD, one_word};
use slash::*;
pub(crate) use turn::*;
use mirror::{Moved, MirrorBus, Outlet};
use turn_gate::{Holder, TurnGate, Turns};
pub(crate) use update::SetupCommands;
// The updater as the brain runs it: the operator's commands here, and the
// update check the brain keeps (`update_check`).
pub(crate) use update::{run_updater, update_running, UPDATER};

use crate::activity;

use crate::tool_calls;

use crate::brain::Message;

use crate::config;

use crate::db::WardsonDbClient;

use crate::learning;

use crate::media;

use crate::proactive::Notification;

use crate::provider::anthropic::AnthropicProvider;

use crate::provider::gemini::GeminiProvider;

use crate::provider::ir::{
    ApiMessage, AssistantTurn, Block, EarlyStopReason, StopDetails, TurnOutcome,
};

use crate::provider::{
    LlmProvider, LlmRequestOptions, ProviderKind, StreamEvent, SystemPromptBundle, ToolManifest,
};

use crate::sessions::{SessionManager, SessionMeta, SessionState};

use crate::tools;

use embra_common::proto::brain::brain_service_server::BrainService;

use embra_common::proto::brain::*;

use embra_common::proto::common;

use futures::stream::BoxStream;

use std::pin::Pin;

use std::sync::Arc;

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{mpsc, watch, Mutex, RwLock};

use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};

use tonic::{Request, Response, Status, Streaming};

use tracing::{debug, error, info, warn};

/// Default per-turn tool-iteration cap (Embra_Debug #80). Operators can
/// override via `/iter-cap`, which writes `SystemConfig.max_tool_iterations`;
/// the loop driver reads `loaded_config.max_tool_iterations.unwrap_or(DEFAULT_MAX_TOOL_ITERATIONS)`
/// fresh each turn. Used by both the cap site and the `/iter-cap` handler so
/// the canonical default lives in exactly one place.
const DEFAULT_MAX_TOOL_ITERATIONS: usize = 100;

pub struct BrainGrpcService {
    db: Arc<WardsonDbClient>,
    session_manager: Arc<RwLock<SessionManager>>,
    config_tz: String,
    api_key: String,
    /// The line the consoles' streams stand in for the turns that a
    /// reminder or a job asks for (`notices`).
    triggers: notices::Line,
    start_time: std::time::Instant,
    /// True while a tool-iteration loop is in flight. `/provider`
    /// switches block on this and queue via `pending_provider`. Wired
    /// into the loop driver in Stage 2; idle in this stage.
    in_turn: Arc<AtomicBool>,
    /// The operator's queued provider switch, with the console that asked
    /// for it: applied once nothing runs (`apply_queued_switch`).
    pending_provider: Arc<Mutex<Option<provider_setup::QueuedSwitch>>>,
    /// The questions each console is asked, in its stream's own slots, on
    /// the service's one list (`questions`): a provider's setup steps, a
    /// restore's confirmation, a session's deletion that waits for its
    /// reason. Only the console that was asked answers its question, with
    /// its next message, and only its next command sets it aside.
    asked: questions::Asked,
    /// Operator-stop generation counter (the `onboarding_stage` watch
    /// precedent). The unary `StopTurn` RPC bumps it while `in_turn` is
    /// set; every turn snapshots the value at start and treats "value >
    /// snapshot" as a stop request — so a stop can only ever affect the
    /// turn that was in flight when it was pressed, and no reset is
    /// needed. Out-of-band on purpose: the Converse loop awaits each turn
    /// inline, so anything sent on the stream parks behind the turn.
    stop_generation: Arc<watch::Sender<u64>>,
    /// One turn at a time, across every stream (`turn_gate`): a turn holds
    /// it from its start through its save.
    turn_gate: Arc<TurnGate>,
    /// A turn's frames for the consoles that did not start it (`mirror`).
    mirror: Arc<MirrorBus>,
    /// The swarm's state in this brain (embraOS-Epoch-Swarm, experimental):
    /// the hub the brain's loop to the swarm service keeps, or one of the
    /// service's own, on which the swarm is off, where no loop was started.
    swarm: Arc<crate::swarm::hub::Hub>,
    /// Cross-stream onboarding-stage signal (Setup → Learning →
    /// Operational, carried as `OperatingMode as i32`). Each `converse`
    /// call spawns its own task; while the soul is unsealed every attached
    /// stream independently runs its OWN first-run wizard / learning loop,
    /// blocked on `incoming.next()` with no global re-check. The driver
    /// stream advances this watch when it finishes the wizard (→ Learning)
    /// and when it seals the soul (→ Operational); the other streams' loops
    /// `select!` on it and exit cleanly instead of staying frozen waiting
    /// for input that never comes (the desktop-stuck-on-Learning bug). Mode
    /// is brain-global (soul-sealed status), so no per-session keying is
    /// needed. `send_replace` is used so a send with zero current
    /// subscribers is a no-op rather than an error.
    ///
    /// The watch carries the stage and nothing else. Each stream writes to
    /// its own channel only: there is no registry of senders, and a stream
    /// that sees the stage move announces it to its own client.
    onboarding_stage: Arc<watch::Sender<i32>>,
    /// The conversation whose operator was asked before the soul is sealed,
    /// for a console that comes into Learning Mode meanwhile.
    unanswered: Arc<learning_loop::Unanswered>,
}

impl BrainGrpcService {
    pub fn new(
        db: WardsonDbClient,
        config_tz: String,
        api_key: String,
        proactive_rx: mpsc::Receiver<Notification>,
    ) -> Self {
        let db = Arc::new(db);
        let session_manager = Arc::new(RwLock::new(
            SessionManager::new((*db).clone())
        ));

        // Seeded at Setup; the value only matters to streams blocked in an
        // onboarding loop, which observe CHANGES. A brain that boots
        // already-sealed never enters those loops, so the seed is moot there.
        let (stage_tx, _) = watch::channel(OperatingMode::Setup as i32);

        let mirror = MirrorBus::new();
        let triggers = notices::Line::new();
        let (handed_over, bus, line, says_from) = (Arc::new(Mutex::new(proactive_rx)), mirror.clone(), triggers.clone(), (*db).clone());
        crate::proactive::supervise("notices", move || notices::say(handed_over.clone(), bus.clone(), line.clone(), says_from.clone()));

        Self {
            db,
            session_manager,
            config_tz,
            api_key,
            triggers,
            start_time: std::time::Instant::now(),
            in_turn: Arc::new(AtomicBool::new(false)),
            pending_provider: Arc::new(Mutex::new(None)),
            asked: questions::Asked::default(),
            onboarding_stage: Arc::new(stage_tx),
            unanswered: Arc::default(),
            stop_generation: Arc::new(watch::channel(0u64).0),
            turn_gate: TurnGate::new(),
            mirror,
            swarm: crate::swarm::hub::hub().unwrap_or_else(crate::swarm::hub::Hub::new),
        }
    }

    /// Starts the brain's two hourly looks, for the life of the brain: at the
    /// record of the tool calls (`sessions::removed`), and for a soul whose
    /// hash is not stored yet (`learning::keep_finishing`).
    pub async fn start_hourly_looks(&self) {
        crate::sessions::removed::keep_looking(self.session_manager.read().await.store());
        learning::keep_finishing(self.db.clone());
    }

    /// Starts the swarm's two tasks, for the life of the brain: the one
    /// that keeps the brain's consoles in the session its epoch has them in
    /// (`swarm::Mover`), and the one that runs the turns nobody typed
    /// (`swarm::Runner`).
    pub fn follow_the_swarm(&self) {
        let mover = swarm::Mover {
            hub: self.swarm.clone(),
            db: self.db.clone(),
            sessions: self.session_manager.clone(),
            gate: self.turn_gate.clone(),
            bus: self.mirror.clone(),
            asked: self.asked.clone(),
            config_tz: self.config_tz.clone(),
            retry: swarm::MOVE_RETRY,
        };
        crate::proactive::supervise("swarm-sessions", {
            let mover = mover.clone();
            move || mover.clone().follow()
        });
        // The runner has a stream of its own on the service, with no
        // console behind it: the service's state, the gate, the stop every
        // console raises, and its own side of the mirror.
        let (in_turn, stop, bus, api_key) = (self.in_turn.clone(), self.stop_generation.clone(), self.mirror.clone(), self.api_key.clone());
        let pending_provider = self.pending_provider.clone();
        crate::proactive::supervise("swarm-turns", move || {
            // Nobody is asked anything on the runner's stream: its slots are
            // on no list. It waits while a console is being asked
            // (`Runner::step`).
            let slots = questions::Slots::default();
            let ctx = ServiceCtx {
                db: mover.db.clone(),
                session_mgr: mover.sessions.clone(),
                in_turn: in_turn.clone(),
                pending_provider: pending_provider.clone(),
                pending_key_setup: slots.key_setup,
                pending_openai_compat_setup: slots.openai_compat_setup,
                pending_session_delete: slots.session_delete,
                pending_backup_restore: slots.backup_restore,
                asked: mover.asked.clone(),
                license: license::Gate::machine(),
                login: Arc::new(login::Flow::machine()),
                turns: Turns { gate: mover.gate.clone(), stop: stop.clone() },
                mirror: Arc::new(bus.outlet()),
                swarm: mover.hub.clone(),
                learning_aside: false,
            };
            swarm::Runner::new(mover.clone(), ctx, api_key.clone(), std::path::PathBuf::from(learning::SOUL_HASH_PATH), crate::swarm::act::Paths::in_force()).run()
        });
    }
}

#[tonic::async_trait]
impl BrainService for BrainGrpcService {
    type ConverseStream = Pin<Box<dyn Stream<Item = Result<ConversationResponse, Status>> + Send>>;

    async fn converse(
        &self,
        request: Request<Streaming<ConversationRequest>>,
    ) -> Result<Response<Self::ConverseStream>, Status> {
        let mut incoming = request.into_inner();

        let (tx, rx) = mpsc::channel::<Result<ConversationResponse, Status>>(100);

        let db = self.db.clone();
        let session_mgr = self.session_manager.clone();
        let config_tz = self.config_tz.clone();
        let api_key = self.api_key.clone();
        let triggers = self.triggers.clone();
        let in_turn = self.in_turn.clone();
        let pending_provider = self.pending_provider.clone();
        // This console's questions: its stream's own slots, on the
        // service's list while the stream lives.
        let asked = self.asked.clone();
        let questions::Slots {
            key_setup: pending_key_setup,
            openai_compat_setup: pending_openai_compat_setup,
            session_delete: pending_session_delete,
            backup_restore: pending_backup_restore,
        } = asked.slots();
        let onboarding_stage = self.onboarding_stage.clone();
        let unanswered = self.unanswered.clone();
        let stop_rx = self.stop_generation.subscribe();
        let turns = Turns { gate: self.turn_gate.clone(), stop: self.stop_generation.clone() };
        let mirror_bus = self.mirror.clone();
        let outlet = Arc::new(self.mirror.outlet());
        let swarm_hub = self.swarm.clone();

        tokio::spawn(async move {
            let mut config_tz = config_tz;
            let mut api_key = api_key;
            let mut ctx = ServiceCtx {
                db: db.clone(),
                session_mgr: session_mgr.clone(),
                in_turn: in_turn.clone(),
                pending_provider: pending_provider.clone(),
                pending_key_setup: pending_key_setup.clone(),
                pending_openai_compat_setup: pending_openai_compat_setup.clone(),
                pending_session_delete: pending_session_delete.clone(),
                pending_backup_restore: pending_backup_restore.clone(),
                asked: asked.clone(),
                license: license::Gate::machine(),
                login: Arc::new(login::Flow::machine()),
                turns,
                mirror: outlet.clone(),
                swarm: swarm_hub,
                learning_aside: false,
            };

            // Before a session (the wizard and Learning Mode below) a
            // command is answered or told to wait, never dropped: `/backup`
            // and `/reboot` work during the first boot's setup, which is
            // where a machine that was installed again is restored.
            let setup_commands = SetupCommands::new(&tx, &pending_backup_restore, &ctx.login, &ctx.mirror);

            // Check for first-run: no config in WardSONDB. A read that
            // failed is no first run: the setup is never run over a
            // configuration that is there, and this console attaches again
            // once the database answers. A stored document this build does
            // not read is set up again, as before.
            let is_first_run = match first_stage(&db).await {
                FirstStage::Configured => false,
                FirstStage::Setup => true,
                FirstStage::NotAttached(notice) => {
                    let _ = tx
                        .send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                                content: notice,
                                msg_type: SystemMessageType::Error as i32,
                            })),
                        }))
                        .await;
                    return;
                }
            };

            // A machine that is installed again is restored from its setup, and
            // a restore that was refused comes back to it: said before the
            // first question, as the first attach says it in a session.
            if is_first_run && let Some(notice) = update::failed_job_for_the_first_attach() {
                send_system(&tx, notice, SystemMessageType::Warning).await;
            }

            if is_first_run {
                info!("First run detected — starting config wizard via gRPC");
                let (wizard_tx, mut wizard_rx) = mpsc::channel::<String>(1);

                // Spawn wizard task
                let wizard_db = db.clone();
                let relay = setup_commands.question().relay();
                let wizard_grpc_tx = relay.sink.clone();
                let mut wizard_handle = tokio::spawn(async move {
                    config::run_config_wizard_grpc(&wizard_grpc_tx, &mut wizard_rx, &wizard_db).await
                });

                // The wizard has a configuration when it ends, or this
                // console has no business in the stages that follow: one
                // that closed its stream is gone, and a wizard that failed
                // left nothing to learn or to talk on.
                let end = drive_wizard(&mut incoming, &mut wizard_handle, &wizard_tx, &setup_commands, &db, &onboarding_stage).await;
                relay.flush().await;
                setup_commands.stage_is_over().await;
                match end {
                    WizardEnd::Configured { api_key: key, timezone } => {
                        api_key = key;
                        config_tz = timezone;
                    }
                    WizardEnd::ConsoleLeft => {
                        wizard_handle.abort();
                        info!("The console left during the first-run setup; its conversation ends there");
                        return;
                    }
                    WizardEnd::Failed(why) => {
                        error!("Config wizard failed: {why}");
                        let _ = tx
                            .send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                                    content: wizard_failed_notice(&why),
                                    msg_type: SystemMessageType::Error as i32,
                                })),
                            }))
                            .await;
                        return;
                    }
                }
            }

            // Stage 2: Learning Mode (if soul not sealed)
            let mut learned = true;
            let mut out_of_learning = false;
            // What its operator is told once the console is in a session.
            let mut told_behind = None;
            let soul_sealed = learning::is_soul_sealed(&db).await.unwrap_or(false);
            if !soul_sealed {
                if !settle_the_license(&mut incoming, &setup_commands, ctx.license.license(), &onboarding_stage).await {
                    info!("The console left at the licence's question; its conversation ends there");
                    return;
                }
                info!("Soul not sealed — entering Learning Mode");
                // Learning Mode runs on the configuration the setup wrote,
                // or not at all (`config::stored_config`).
                let loaded_config = match config::load_config(&db).await {
                    Ok(config) => config,
                    Err(e) => {
                        error!("The stored configuration could not be read ({e}): Learning Mode is not entered");
                        let _ = tx
                            .send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                                    content: configuration_unread_notice(&e.to_string()),
                                    msg_type: SystemMessageType::Error as i32,
                                })),
                            }))
                            .await;
                        return;
                    }
                };
                match run_learning_loop(&mut incoming, &db, &loaded_config, &api_key, &onboarding_stage, TurnStop { gate: &ctx.turns.gate, in_turn: &in_turn, stop_rx: &stop_rx }, &setup_commands, &unanswered).await {
                    // The console closed its stream in the middle of
                    // Learning Mode: no session is made for it, and its
                    // conversation ends.
                    Ok(LearningEnd::ConsoleLeft) => {
                        info!("The console left during Learning Mode; its conversation ends there");
                        return;
                    }
                    Ok(end @ (LearningEnd::Sealed | LearningEnd::SealedElsewhere(_))) => {
                        if let LearningEnd::SealedElsewhere(said) = end {
                            told_behind = Some(said);
                        }
                        info!("Learning Mode complete — transitioning to Operational");
                        setup_commands.stage_is_over().await;
                        // Reload config in case it was updated
                        if let Ok(cfg) = config::load_config(&db).await {
                            api_key = cfg.api_key;
                            config_tz = cfg.timezone;
                        }
                        // The session comes with the attach below, as every
                        // session does: the one another console made or is in
                        // already, or `main`, which it makes on a new machine.
                        out_of_learning = true;
                    }
                    // The provider refuses, as a rule. The commands are
                    // answered here, the one that set it aside first, and
                    // no turn: the next message ends this conversation, and
                    // the console comes back into Learning Mode (`NoSoul`).
                    Ok(LearningEnd::Aside) => {
                        info!("Learning Mode is set aside at this console, for a command");
                        setup_commands.stage_is_left().await;
                        send_system(&tx, learning_aside_notice(learning_loop::goes_on_later(&unanswered)), SystemMessageType::Info).await;
                        learned = false;
                    }
                    // A provider that cannot be built, as a rule: the same.
                    Err(e) => {
                        error!("Learning Mode failed: {}", e);
                        setup_commands.stage_is_left().await;
                        send_system(&tx, learning_failed_notice(&e), SystemMessageType::Error).await;
                        learned = false;
                    }
                }
            }

            // What this console is shown of the turns it does not start
            // (`mirror`): read from here on, before its first request is
            // answered, and for as long as this stream lives.
            let _shown = mirror::Shown::start(outlet, mirror_bus.subscribe(), tx.clone());

            // Without a soul there is no session to attach to.
            ctx.learning_aside = !learned;
            if learned {
                let attach = setup_commands.attach_passed_by().or_else(|| out_of_learning.then(Default::default));
                answer_the_attach(attach, &tx, &ctx, &config_tz, &api_key, &stop_rx).await;
                if let Some(said) = told_behind {
                    send_system(&tx, said.to_string(), SystemMessageType::Warning).await;
                }
            }

            let incoming = tokio_stream::iter(setup_commands.set_aside().map(Ok)).chain(incoming);
            in_a_session(incoming, triggers.place(), &tx, &ctx, &config_tz, &api_key, &stop_rx).await;
        });

        let output_stream = ReceiverStream::new(rx);
        Ok(Response::new(Box::pin(output_stream)))
    }

    type WatchActivityStream = Pin<Box<dyn Stream<Item = Result<ActivityFrame, Status>> + Send>>;

    /// The activity feed (`activity.rs`): a snapshot first, then a tick
    /// every `TICK_INTERVAL` while something happens and a snapshot every
    /// `SNAPSHOT_INTERVAL`. embra-web holds the one production subscription
    /// and fans it out to the browsers.
    async fn watch_activity(
        &self,
        _req: Request<WatchActivityRequest>,
    ) -> Result<Response<Self::WatchActivityStream>, Status> {
        let mut events = activity::subscribe();
        let mut sample_rx = activity::db_sample(&self.db);
        // The first snapshot is worth a short wait for the first sample.
        if sample_rx.borrow().is_none() {
            let _ = tokio::time::timeout(activity::FIRST_SAMPLE_WAIT, sample_rx.changed()).await;
        }

        let (tx, rx) = mpsc::channel::<Result<ActivityFrame, Status>>(64);
        let session_mgr = self.session_manager.clone();
        let in_turn = self.in_turn.clone();
        let stage = self.onboarding_stage.clone();
        let start_time = self.start_time;

        tokio::spawn(async move {
            let first = activity_snapshot_frame(&session_mgr, &in_turn, &stage, start_time, &sample_rx).await;
            if tx.send(Ok(first)).await.is_err() {
                return;
            }
            let mut tick = tokio::time::interval(activity::TICK_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut snapshot = tokio::time::interval(activity::SNAPSHOT_INTERVAL);
            snapshot.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // An interval's first tick is immediate; the snapshot went out above.
            tick.tick().await;
            snapshot.tick().await;
            let mut builder = activity::TickBuilder::default();
            let mut last_frame = std::time::Instant::now();
            loop {
                tokio::select! {
                    ev = events.recv() => match ev {
                        Ok(ev) => builder.fold(ev),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => builder.lagged(n),
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    _ = tick.tick() => {
                        if builder.is_empty() {
                            continue;
                        }
                        let tick = builder.take(last_frame.elapsed(), in_turn.load(Ordering::SeqCst));
                        last_frame = std::time::Instant::now();
                        let frame = ActivityFrame { frame: Some(activity_frame::Frame::Tick(tick)) };
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    _ = snapshot.tick() => {
                        let frame = activity_snapshot_frame(&session_mgr, &in_turn, &stage, start_time, &sample_rx).await;
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type WatchToolCallsStream = Pin<Box<dyn Stream<Item = Result<ToolCallRecord, Status>> + Send>>;

    /// The tool-call feed (`tool_calls.rs`): one record per finished call,
    /// with its input and result cut per side. embra-web holds the one
    /// production subscription and fans it out to the Tools tab.
    async fn watch_tool_calls(
        &self,
        _req: Request<WatchToolCallsRequest>,
    ) -> Result<Response<Self::WatchToolCallsStream>, Status> {
        let rx = tool_calls::subscribe();
        let (tx, out) = mpsc::channel::<Result<ToolCallRecord, Status>>(64);
        tokio::spawn(tool_calls::forward(rx, tx));
        Ok(Response::new(Box::pin(ReceiverStream::new(out))))
    }

    /// The record read back (`tools.turn_trace`), newest first: the Tools
    /// tab's backfill after a restart and its paging.
    async fn list_tool_calls(
        &self,
        req: Request<ListToolCallsRequest>,
    ) -> Result<Response<ListToolCallsResponse>, Status> {
        let req = req.into_inner();
        let limit = if req.limit == 0 {
            tool_calls::LIST_DEFAULT
        } else {
            req.limit.min(tool_calls::LIST_MAX)
        };
        let page = tool_calls::read_page(&self.db, limit, &req.before, &req.session, chrono::Utc::now())
            .await
            .map_err(|e| Status::unavailable(format!("tools.turn_trace: {e}")))?;
        Ok(Response::new(ListToolCallsResponse { records: page.iter().filter_map(tool_calls::record_from_trace).collect() }))
    }

    // --- Session RPCs ---

    async fn list_sessions(&self, _req: Request<ListSessionsRequest>) -> Result<Response<ListSessionsResponse>, Status> {
        let mgr = self.session_manager.read().await;
        let sessions = mgr.list_with_counts().await
            .map_err(|e| Status::internal(format!("Failed to list sessions: {}", e)))?;

        Ok(Response::new(ListSessionsResponse {
            // Soft-deleted sessions are hidden from the RPC (the mobile
            // sheet renders this list as-is); the TUI /sessions arm shows
            // them separately with a restore hint.
            sessions: sessions.into_iter()
                .filter(|s| s.state != SessionState::Deleted)
                .map(|s| SessionInfo {
                    provider: s.recorded_provider().to_string(),
                    name: s.name,
                    state: format!("{:?}", s.state),
                    turn_count: s.turn_count.unwrap_or(0),
                    created_at: Some(common::Timestamp { iso8601: s.created_at.to_rfc3339() }),
                    last_active: Some(common::Timestamp { iso8601: s.last_active.to_rfc3339() }),
                    has_summary: false,
                }).collect(),
        }))
    }

    async fn stop_turn(&self, _request: Request<StopTurnRequest>) -> Result<Response<StopTurnResponse>, Status> {
        let was_in_turn = raise_stop(&self.in_turn, &self.stop_generation);
        Ok(Response::new(StopTurnResponse { was_in_turn }))
    }

    /// The swarm page's controls: `/swarm` in fields (`swarm.rs`).
    async fn swarm_command(&self, request: Request<SwarmCommandRequest>) -> Result<Response<SwarmCommandResponse>, Status> {
        // The question that holds a console's `/swarm` (`license::Gate::hold`)
        // holds the page's: its door asks nobody, and has none to show it on.
        if let Some(waits) = swarm::held_by_the_license(&crate::license::License::machine()) {
            return Ok(Response::new(waits));
        }
        let paths = crate::swarm::act::Paths::in_force();
        let desk = swarm::Desk { hub: &self.swarm, db: &self.db, sessions: &self.session_manager, paths: &paths };
        Ok(Response::new(desk.answer(request.into_inner(), swarm::sealed(&self.db).await).await))
    }

    // --- Media store ---

    async fn put_media(&self, request: Request<PutMediaRequest>) -> Result<Response<PutMediaResponse>, Status> {
        let req = request.into_inner();
        if req.data.len() > media::MEDIA_UPLOAD_MAX {
            return Err(Status::resource_exhausted(format!(
                "the upload is {} bytes; the limit is {} bytes",
                req.data.len(),
                media::MEDIA_UPLOAD_MAX
            )));
        }
        if media::ingest::sniff(&req.data).is_none() {
            // Not an image: a document its reader probes (and refuses with
            // the reason when it is a .doc, a .ppt, protected or damaged)
            // or a text file lands in uploads/ under its name; anything else
            // is refused with the reason.
            let dir = media::text::UploadsDir::default_dir();
            if let Some(kind) = media::documents::container(&req.data) {
                let name = req.name.trim();
                let shown = if name.is_empty() { "the upload" } else { name };
                let probed = media::documents::Readers::system()
                    .probe(shown, media::documents::Input::Bytes(&req.data), kind)
                    .await
                    .map_err(|refusal| Status::invalid_argument(refusal.to_string()))?;
                let upload = dir.store_document(name, &req.data, probed.format).await.map_err(text_status)?;
                info!(
                    target: "media",
                    path = %upload.path.display(),
                    session = %req.session_name,
                    bytes = upload.bytes,
                    format = probed.format.name(),
                    "document upload stored"
                );
                return Ok(Response::new(PutMediaResponse {
                    media: None,
                    file: Some(media::text::file_ref_frame(&upload, "attached", false, "", &probed.caption())),
                }));
            }
            let name = if req.name.trim().is_empty() {
                media::text::FALLBACK_NAME
            } else {
                req.name.as_str()
            };
            let upload = dir.store_text(name, &req.data).await.map_err(text_status)?;
            info!(
                target: "media",
                path = %upload.path.display(),
                session = %req.session_name,
                bytes = upload.bytes,
                media_type = %upload.media_type,
                "text upload stored"
            );
            return Ok(Response::new(PutMediaResponse {
                media: None,
                file: Some(media::text::file_ref_frame(&upload, "attached", false, "", "")),
            }));
        }
        let store = media::MediaStore::default_store();
        let normalized = media::ingest::normalize(req.data)
            .await
            .map_err(|e| media_status(e.into()))?;
        let transformed = normalized.transformed;
        let name = if req.name.trim().is_empty() { "image" } else { req.name.as_str() };
        let meta = store
            .put(media::MediaOrigin::Attached, name, &req.session_name, normalized)
            .await
            .map_err(media_status)?;
        info!(
            target: "media",
            id = %meta.id,
            session = %req.session_name,
            bytes = meta.byte_size,
            width = meta.width,
            height = meta.height,
            media_type = %meta.media_type,
            transformed,
            "media stored"
        );
        Ok(Response::new(PutMediaResponse {
            media: Some(media::media_ref_frame(&meta, store.dir(), false, "", "")),
            file: None,
        }))
    }

    /// A workspace file for download. The resolver is the jail: through
    /// any symlink, regular files only, under `FILE_DOWNLOAD_MAX`.
    async fn get_file(&self, request: Request<GetFileRequest>) -> Result<Response<GetFileResponse>, Status> {
        let path = request.into_inner().path;
        let offered = media::offer::resolve_offer(&path).await.map_err(offer_status)?;
        let data = media::offer::read_offer(&offered).await.map_err(offer_status)?;
        info!(target: "media", path = %offered.path.display(), bytes = data.len(), "file served for download");
        Ok(Response::new(GetFileResponse {
            file: Some(media::offer::file_ref_frame(&offered, false, "", "")),
            data,
        }))
    }

    async fn get_media(&self, request: Request<GetMediaRequest>) -> Result<Response<GetMediaResponse>, Status> {
        let id = request.into_inner().id;
        let store = media::MediaStore::default_store();
        let (meta, data) = store.get(&id).await.map_err(media_status)?;
        Ok(Response::new(GetMediaResponse {
            media: Some(media::media_ref_frame(&meta, store.dir(), false, "", "")),
            data,
        }))
    }

    async fn create_session(&self, request: Request<CreateSessionRequest>) -> Result<Response<CreateSessionResponse>, Status> {
        let name = request.into_inner().name;
        // While this instance works in an epoch its consoles stay in the
        // epoch's session, whichever way a session is asked for.
        if let Some(why) = swarm::held(&self.swarm, "/new", &name) {
            return Err(Status::failed_precondition(why));
        }
        if let Some(why) = no_session_before_the_seal(&self.db).await {
            return Err(Status::failed_precondition(why));
        }
        // The consoles change session together, never under a turn that
        // runs (`turn_gate`).
        let _pass = self.turn_gate.enter(Holder::Switch).await;
        let store = self.session_manager.read().await.store();
        let session = store.create(&name).await
            .map_err(|e| Status::internal(format!("Failed to create session: {}", e)))?;
        // A created session is the active one, as it was when `create`
        // set it itself, and every console goes into it.
        self.session_manager.write().await.active_session = Some(session.name.clone());
        let status = status_line_now(&self.db, &self.config_tz, Some(&session.name)).await;
        let why = format!("A call to the API created session '{}' and switched to it.", session.name);
        self.mirror.moved(Moved { session: Some(session.name.clone()), history: Vec::new(), status, why, told: None });
        self.asked.end_the_deletions(&self.mirror, &questions::moved_to(Some(&session.name))).await;

        Ok(Response::new(CreateSessionResponse {
            session: Some(SessionInfo {
                provider: session.recorded_provider().to_string(),
                name: session.name,
                state: format!("{:?}", session.state),
                turn_count: session.turn_count.unwrap_or(0),
                created_at: Some(common::Timestamp { iso8601: session.created_at.to_rfc3339() }),
                last_active: Some(common::Timestamp { iso8601: session.last_active.to_rfc3339() }),
                has_summary: false,
            }),
        }))
    }

    async fn switch_session(&self, request: Request<SwitchSessionRequest>) -> Result<Response<SwitchSessionResponse>, Status> {
        let name = request.into_inner().name;
        if let Some(why) = swarm::held(&self.swarm, "/switch", &name) {
            return Err(Status::failed_precondition(why));
        }
        if let Some(why) = crate::sessions::only_read(&name) {
            return Err(Status::failed_precondition(why));
        }
        // The round trips run on the store handle, the manager written for
        // a blink (#59).
        let store = self.session_manager.read().await.store();
        let is_there = async || match store.session_exists(&name).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(Status::not_found(format!("Session '{name}' does not exist"))),
            Err(e) => Err(Status::internal(format!("Could not check session '{name}': {e}"))),
        };
        is_there().await?;

        // Cross-provider guard — same rule as SessionAttach. The check
        // runs before any state mutation so a rejected switch leaves
        // the existing active session intact.
        if let Err(why) = check_session_provider(&self.db, &name).await {
            let active_session = self.session_manager.read().await.active_session.clone();
            let told = why.told(&name, active_session.as_deref());
            return Err(match why {
                NotItsProvider::Another { .. } => Status::failed_precondition(told),
                NotItsProvider::Unread(_) => Status::internal(told),
            });
        }

        // The consoles change session together, never under a turn that
        // runs (`turn_gate`).
        let _pass = self.turn_gate.enter(Holder::Switch).await;
        let before = self.session_manager.read().await.active_session.clone();
        // Asked again: the database can have removed a deleted session's
        // documents while the call waited.
        is_there().await?;

        // A soft-deleted session is refused, as on the other three paths
        // that make a session active (`/switch`, `/new`, attach).
        // `reattach` would refuse as well; from there the reason would
        // arrive as an internal error.
        let meta = store.get_meta(&name).await.ok().flatten();
        if let Some(refusal) = meta.as_ref().and_then(|m| crate::sessions::reattach_refusal(&name, m)) {
            return Err(Status::failed_precondition(refusal));
        }

        // The consoles leave their session once the other one is read: a
        // switch that fails changes nothing.
        let history = store.reattach(&name).await
            .map_err(|e| Status::internal(format!("{}", e)))?;
        if let Some(before) = before.filter(|before| *before != name) {
            let _ = store.detach(&before).await;
        }
        self.session_manager.write().await.active_session = Some(name.clone());
        // Every console goes into the session the call switched to.
        let turn_count = history.len() as u32;
        let status = status_line_now(&self.db, &self.config_tz, Some(&name)).await;
        let why = format!("A call to the API switched to session '{name}'.");
        self.mirror.moved(Moved { session: Some(name.clone()), history, status, why, told: None });
        self.asked.end_the_deletions(&self.mirror, &questions::moved_to(Some(&name))).await;

        Ok(Response::new(SwitchSessionResponse {
            session: Some(SessionInfo {
                name: name.clone(),
                state: "Active".to_string(),
                turn_count,
                created_at: None,
                last_active: None,
                has_summary: false,
                provider: meta
                    .as_ref()
                    .map_or(crate::sessions::LEGACY_SESSION_PROVIDER, SessionMeta::recorded_provider)
                    .to_string(),
            }),
            reconnection_briefing: String::new(),
        }))
    }

    async fn close_session(&self, _req: Request<CloseSessionRequest>) -> Result<Response<CloseSessionResponse>, Status> {
        if let Some(why) = swarm::held(&self.swarm, "/close", "") {
            return Err(Status::failed_precondition(why));
        }
        // The consoles change session together, never under a turn that
        // runs (`turn_gate`).
        let _pass = self.turn_gate.enter(Holder::Switch).await;
        let (store, closed) = {
            let mgr = self.session_manager.read().await;
            (mgr.store(), mgr.active_session.clone().unwrap_or_default())
        };
        if !closed.is_empty() {
            let _ = store.close(&closed).await;
            self.session_manager.write().await.clear_active(&closed);
            // Every console is in no session now.
            let status = status_line_now(&self.db, &self.config_tz, None).await;
            let why = format!("A call to the API closed session '{closed}'. No session is attached now: /switch <name> or /new <name>.");
            self.mirror.moved(Moved { session: None, history: Vec::new(), status, why, told: None });
            self.asked.end_the_deletions(&self.mirror, &questions::moved_to(None)).await;
        }
        Ok(Response::new(CloseSessionResponse {
            closed_session: closed,
            switched_to: String::new(),
        }))
    }

    async fn get_session_meta(&self, _request: Request<GetSessionMetaRequest>) -> Result<Response<GetSessionMetaResponse>, Status> {
        Err(Status::unimplemented("GetSessionMeta not yet implemented"))
    }

    async fn get_system_status(&self, _req: Request<GetSystemStatusRequest>) -> Result<Response<GetSystemStatusResponse>, Status> {
        // The service rows apid's REST /status proxies and the web console
        // renders as pills (no proto change): the active LLM provider's
        // last endpoint probe as two entries, the open session's context
        // as three (`context.tokens`, `context.window`, `context.detail`),
        // and the provider gateway as configured (`on` or `off` with its
        // URL, nothing while none is stored). A configuration that cannot
        // be read adds no row.
        let mut services = std::collections::HashMap::new();
        if let Some(p) = crate::provider::health::latest() {
            services.insert("llm-provider".to_string(), p.state().to_string());
            services.insert("llm-provider.detail".to_string(), p.summary_line());
            // How full the open session's context window is: its last
            // request, as the model server counted it, beside the window
            // the probe read for the same model (`provider::context`). No
            // row before that model has read a request of the session.
            let open = self.session_manager.read().await.active_session.clone();
            services.extend(crate::provider::context::status_rows(open.as_deref(), &p));
        }
        if let Ok(cfg) = config::load_config(&self.db).await {
            services.extend(crate::provider::gateway::status_rows(&cfg));
        }
        // The A/B slot as embrad published it (absent on a slotless boot).
        if let Some(b) = embra_boot::BootStatus::read() {
            services.insert("slot".to_string(), b.slot.map(|s| s.to_string()).unwrap_or_else(|| "-".into()));
            services.insert("slot.detail".to_string(), b.summary());
        }
        Ok(Response::new(GetSystemStatusResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds: self.start_time.elapsed().as_secs(),
            soul: None,
            wardsondb_status: if self.db.health().await.unwrap_or(false) { "healthy" } else { "unhealthy" }.to_string(),
            services,
        }))
    }

    async fn get_soul_document(&self, _req: Request<GetSoulDocumentRequest>) -> Result<Response<GetSoulDocumentResponse>, Status> {
        match learning::load_soul(&self.db).await {
            Ok(Some(soul)) => {
                // A hash that cannot be computed is an error, never an empty
                // digest shown as a seal (#13); `sealed` is the seal as verified
                // now against the STATE hash, not the presence of a document (#15).
                let hash = learning::compute_soul_hash(&soul)
                    .map_err(|e| Status::internal(format!("Failed to hash the soul: {e}")))?;
                let sealed = learning::seal_of(&soul, std::path::Path::new(learning::SOUL_HASH_PATH))
                    == learning::SealState::Sealed;
                Ok(Response::new(GetSoulDocumentResponse {
                    soul_json: serde_json::to_string_pretty(&soul).unwrap_or_default(),
                    sha256: hash,
                    sealed,
                }))
            }
            Ok(None) => Ok(Response::new(GetSoulDocumentResponse {
                soul_json: String::new(),
                sha256: String::new(),
                sealed: false,
            })),
            Err(e) => Err(Status::internal(format!("Failed to load soul: {}", e))),
        }
    }

    async fn get_identity(&self, _req: Request<GetIdentityRequest>) -> Result<Response<GetIdentityResponse>, Status> {
        match self.db.read("memory.identity", "identity").await {
            Ok(doc) => Ok(Response::new(GetIdentityResponse {
                identity_json: serde_json::to_string_pretty(&doc).unwrap_or_default(),
            })),
            Err(e) if crate::db::error::is_not_found(&e) => Ok(Response::new(GetIdentityResponse {
                identity_json: String::new(),
            })),
            Err(e) => Err(Status::internal(format!("Failed to load the identity: {e}"))),
        }
    }

    async fn get_expression(&self, _req: Request<GetExpressionRequest>) -> Result<Response<ExpressionState>, Status> {
        match self.db.read("ui", "expression").await {
            Ok(doc) => Ok(Response::new(ExpressionState {
                content: doc.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                version: doc.get("version").and_then(|v| v.as_u64()).unwrap_or(0),
                updated_at: doc.get("updated_at").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            })),
            Err(_) => Ok(Response::new(ExpressionState {
                content: String::new(),
                version: 0,
                updated_at: String::new(),
            })),
        }
    }

    async fn get_mode(&self, _req: Request<GetModeRequest>) -> Result<Response<GetModeResponse>, Status> {
        let is_sealed = learning::is_soul_sealed(&self.db).await.unwrap_or(false);
        let mode = if is_sealed {
            OperatingMode::Operational
        } else {
            OperatingMode::Learning
        };
        // #15: the mode follows the document, as before; the word re-verifies
        // the seal against the stored hash.
        let soul_status = learning::seal_state(&self.db).await.status_word().to_string();
        Ok(Response::new(GetModeResponse {
            mode: mode as i32,
            soul_status,
        }))
    }

    async fn health_check(&self, _req: Request<common::HealthCheckRequest>) -> Result<Response<common::HealthCheckResponse>, Status> {
        Ok(Response::new(common::HealthCheckResponse {
            status: common::HealthStatus::Healthy as i32,
            service_name: "embra-brain".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds: self.start_time.elapsed().as_secs(),
            details: std::collections::HashMap::new(),
        }))
    }
}

/// The long-lived handles of one Converse stream, taken from the service
/// once and passed by reference (#38): the handlers took them one by one,
/// twelve arguments each, re-listed at every dispatch. The timezone and
/// the key stay arguments: the stream changes them after the wizard.
struct ServiceCtx {
    db: Arc<WardsonDbClient>,
    session_mgr: Arc<RwLock<SessionManager>>,
    in_turn: Arc<AtomicBool>,
    pending_provider: Arc<Mutex<Option<provider_setup::QueuedSwitch>>>,
    pending_key_setup: Arc<Mutex<Option<KeySetupStep>>>,
    pending_openai_compat_setup: Arc<Mutex<Option<OpenAiCompatSetupState>>>,
    pending_session_delete: Arc<Mutex<Option<PendingSessionDelete>>>,
    pending_backup_restore: Arc<Mutex<Option<update::PendingBackupRestore>>>,
    /// Every console's questions (`questions`): the four slots above are
    /// this stream's own, on that list.
    asked: questions::Asked,
    /// The licence's question on this console (`license::Gate`).
    license: license::Gate,
    /// The console login's question on this console (`login::Flow`): the
    /// door before a session holds the same one.
    login: Arc<login::Flow>,
    /// The gate every turn goes through and the operator's stop: the
    /// service's own, the same on every stream.
    turns: Turns,
    /// This stream's side of the mirror: the tee of the turns it starts,
    /// and whether it asked to be shown the others'.
    mirror: Arc<Outlet>,
    /// Where the swarm stands on this instance (embraOS-Epoch-Swarm): the
    /// brain's one hub, the same on every stream.
    swarm: Arc<crate::swarm::hub::Hub>,
    /// Learning Mode was set aside at this console, for a command: its next
    /// message is Learning Mode's, and no session's.
    learning_aside: bool,
}

/// A console in a session, until it closes its side: its requests one after
/// the other, and between them the turns that a reminder or a job asked for,
/// while this stream is the one that runs them (`notices`).
async fn in_a_session(
    mut incoming: impl Stream<Item = Result<ConversationRequest, Status>> + Unpin,
    mut triggers: notices::Place,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) {
    loop {
        tokio::select! {
            request = incoming.next() => match request {
                Some(Ok(request)) => {
                    if console_request(request, tx, ctx, config_tz, api_key, stop_rx).await.is_break() {
                        info!("The message was not for a session: the console's conversation ends, and its next one goes on where the machine stands");
                        return;
                    }
                    // An attach says it itself, ahead of the briefing it
                    // may bring; one that was refused, or a client that
                    // sends none, is said here.
                    ctx.mirror.set_attached();
                }
                Some(Err(e)) => {
                    warn!("Stream error: {}", e);
                    return;
                }
                None => {
                    // The client closed its side (the console exiting, a
                    // browser tab gone); on record at info since Embra #21.
                    info!("Client stream ended: the client closed its side of the conversation");
                    return;
                }
            },
            act = triggers.next(&ctx.turns.gate), if ctx.mirror.is_attached() => triggers.run(act, tx, ctx, config_tz, api_key, stop_rx).await,
        }
    }
}

/// One request a console sent, in the operational loop.
///
/// The licence comes first: while the text this release carries is not
/// accepted on the machine, a console's input waits for the answer
/// (`license::Gate::hold`), and the question follows an attach. Then the
/// console login's question, while one is open on this console: a message
/// is its answer and goes no further (`login::Flow::take`), and on a machine
/// with no record the question follows the boot's first attach once the
/// licence is settled. Then the epoch this instance is a member of, while
/// its work goes on: a message is not sent on to the intelligence, whose
/// turns are the swarm's (`swarm::hold`). It comes after the other two: a
/// passphrase and an answer to the licence's question are never refused as
/// a message. Only what a console sends comes this way. A trigger's turn,
/// and the turn `/continue` hands over, are the brain's own and go to
/// `handle_request` as they did.
///
/// `Break` where the console's conversation ends with this request: it asked
/// for a turn on a machine without a soul ([`NoSoul`]), or its message was
/// Learning Mode's, which another console has ended since
/// ([`SealedMeanwhile`]).
async fn console_request(
    req: ConversationRequest,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> std::ops::ControlFlow<()> {
    use std::ops::ControlFlow::{Break, Continue};
    let attach = matches!(req.request_type, Some(conversation_request::RequestType::SessionAttach(_)));
    // `/backup restore` is answered while the licence is open, and what it
    // asks is asked of this console last: the message that answers it is no
    // answer to the licence's question. It reaches no model, whatever it says
    // (`update::handle_restore_answer`).
    let answers_a_restore = matches!(req.request_type, Some(conversation_request::RequestType::UserMessage(_))) && ctx.pending_backup_restore.lock().await.is_some();
    let req = if answers_a_restore {
        req
    } else {
        let Some(req) = ctx.license.hold(req, tx).await else { return Continue(()) };
        req
    };
    if ctx.login.take(&req, tx).await {
        return Continue(());
    }
    let Some(req) = swarm::hold(req, tx, ctx).await else { return Continue(()) };
    if let Err(e) = handle_request(req, tx, ctx, config_tz, api_key, stop_rx).await {
        if e.is::<NoSoul>() || e.is::<SealedMeanwhile>() {
            send_system(tx, e.to_string(), SystemMessageType::Warning).await;
            return Break(());
        }
        error!("Error handling request: {}", e);
        let _ = tx
            .send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                    content: format!("Error: {}", e),
                    msg_type: SystemMessageType::Error as i32,
                })),
            }))
            .await;
    }
    if attach {
        ctx.license.after_attach(tx).await;
        ctx.login.after_attach(tx, ctx.license.open()).await;
    }
    Continue(())
}

/// A turn was asked for on a machine whose soul is not sealed. No model is
/// asked: a turn there would have every tool and no constitution. The
/// console's conversation ends, and the one it begins next, by itself, goes
/// on in Learning Mode.
#[derive(Debug, thiserror::Error)]
#[error("No soul is sealed on this machine yet, so this message was sent to no model. Learning Mode goes on.")]
struct NoSoul;

/// The next message of a console that had set Learning Mode aside, on a
/// machine whose soul another console has sealed since. It was to go on with
/// Learning Mode, and is no turn of the session. The console's conversation
/// ends, and the one it begins next, by itself, is in the session.
#[derive(Debug, thiserror::Error)]
#[error("The soul was sealed at another console meanwhile, and Learning Mode is over. This message was sent to no model: this console goes on in the session.")]
struct SealedMeanwhile;

/// What a console is told when the operator set Learning Mode aside.
/// `goes_on`: in the conversation about the soul, which waits for its next
/// message (`learning_loop::Unanswered`).
fn learning_aside_notice(goes_on: bool) -> String {
    let from = if goes_on { "where the conversation about the soul stands" } else { "from the beginning of the phase it was in" };
    format!("Learning Mode is set aside at this console, and commands are answered: /provider, /model and /local-ai-gateway change which model it speaks to. No message is sent to a model meanwhile. Send any message, and Learning Mode goes on, {from}.")
}

/// What a console is told when Learning Mode ended with an error.
fn learning_failed_notice(why: &anyhow::Error) -> String {
    format!(
        "Learning Mode could not go on: {why}. No soul is sealed yet, so no message is sent to a model here. \
         If the provider is the cause, `/provider --setup` names one that works. Then send any message, and Learning Mode goes on."
    )
}

/// The attach a console sent while the setup or Learning Mode ran, answered
/// when its stream reaches the session, as at any attach: a console that did
/// not finish the first boot's setup (another console did) shows the session
/// and its status line, and no question of the setup is left that its next
/// message would answer. A console that comes out of Learning Mode and sent
/// none is given one: it goes on in a session.
///
/// Every console that was in Learning Mode when the soul was sealed comes
/// here in the same moment (the web console's and the display console's are
/// two on any machine with a display). The attach that makes `main` holds
/// the gate, and the next one finds the consoles in it.
async fn answer_the_attach(
    attach: Option<SessionAttach>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) {
    if let Some(attach) = attach {
        let attach = ConversationRequest { request_type: Some(conversation_request::RequestType::SessionAttach(attach)) };
        let _ = console_request(attach, tx, ctx, config_tz, api_key, stop_rx).await;
    }
}

/// The status line of a console after its model changed. The mode goes by the
/// seal: a command is answered before it too, at a console that set Learning
/// Mode aside. A look that failed is no "not sealed".
async fn status_after_a_change(db: &WardsonDbClient, name: &str, session: Option<&str>, tz: &str, model: &str) -> ConversationResponse {
    let (mode, message) = match learning::is_soul_sealed(db).await {
        Ok(false) => (OperatingMode::Learning, format!("Learning Mode — Name: {name} — TZ: {tz} — Brain: {model}")),
        _ => (OperatingMode::Operational, operational_status_line(name, session.unwrap_or("<none>"), tz, model)),
    };
    let change = ModeTransition { from_mode: mode as i32, to_mode: mode as i32, message };
    ConversationResponse { response_type: Some(conversation_response::ResponseType::ModeChange(change)) }
}

/// The Operational status line the console's status bar parses
/// (`embra-console/src/terminal/mod.rs`): one literal for the sites
/// that build it (#38). The model is passed explicitly, because the
/// provider-switch site renders the provider being switched to.
fn operational_status_line(name: &str, session: &str, tz: &str, model: &str) -> String {
    format!("Operational — Name: {} — Session: {} — TZ: {} — Brain: {}", name, session, tz, model)
}

/// The same line from the configuration that was read for it. Without one the
/// line has neither a name nor a model, and a console goes on showing what it
/// shows of both: another instance's name and another provider's model are no
/// stand-in for a read that failed.
fn operational_status(cfg: Option<&config::SystemConfig>, session: &str, config_tz: &str) -> String {
    match cfg {
        Some(cfg) => operational_status_line(&cfg.name, session, &cfg.timezone, &display_model_for(&cfg.api_provider, cfg)),
        None => format!("Operational — Session: {session} — TZ: {config_tz}"),
    }
}

/// The stored configuration for a command that works on it, or why there is
/// none, as its console is told. One that could not be read is no machine
/// that was never set up.
async fn config_for(command: &str, db: &WardsonDbClient) -> Result<config::SystemConfig, String> {
    match config::config_if_set_up(db).await {
        Ok(Some(cfg)) => Ok(cfg),
        Ok(None) => Err(format!("Not run: {command}. No configuration is stored yet: the first-run setup writes it.")),
        Err(e) => Err(format!("Not run: {command}. The stored configuration could not be read ({e}). Nothing was changed; try again.")),
    }
}

/// The status line an attach sends for `session` (`<none>` while the
/// consoles are in none), from the stored configuration as it is now;
/// `config_tz` where it cannot be read.
async fn status_line_now(db: &WardsonDbClient, config_tz: &str, session: Option<&str>) -> String {
    let cfg = config::load_config(db).await.ok();
    operational_status(cfg.as_ref(), session.unwrap_or("<none>"), config_tz)
}

/// The brain has one active session, and every console shows it: the
/// consoles but this stream's go into `session` (into none for `None`),
/// replayed `history`, with the status line and `why`. This stream's
/// command changed the session and answered it on its own stream.
async fn move_the_other_consoles(ctx: &ServiceCtx, config_tz: &str, session: Option<&str>, history: Vec<Message>, why: String) {
    let status = status_line_now(&ctx.db, config_tz, session).await;
    ctx.mirror.moved_the_others(Moved { session: session.map(str::to_string), history, status, why, told: None });
    // A deletion that waits at another console (this one's own was set
    // aside by its command) would run its turn in the session they are in.
    ctx.asked.end_the_deletions(ctx.mirror.bus(), &questions::moved_to(session)).await;
}

/// The gate, for a change of the session every console is in (`/switch`,
/// `/new`, `/close`): the consoles change session together, never under a
/// turn that runs. A console whose change waits is told what it waits for.
async fn enter_for_a_session_change(turns: &Turns, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) -> turn_gate::TurnPass {
    if let Some(holder) = turns.gate.held_by() {
        send_system(tx, holder.told_to_a_session_change_that_waits().to_string(), SystemMessageType::Info).await;
    }
    turns.gate.enter(Holder::Switch).await
}

/// One system frame to the client, of the given kind: the operator is told
/// what did not happen (#59), in the stream's own vocabulary.
async fn send_system(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    content: String,
    kind: SystemMessageType,
) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                content,
                msg_type: kind as i32,
            })),
        }))
        .await;
}

// Bearer helpers live with the provider now (the health probe needs them
// too); imported here for the setup flows and their tests.
/// How the first-run wizard's stage ended for one console.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WizardEnd {
    /// A configuration is stored: by this console's wizard, or by another
    /// console's while this one waited at a question.
    Configured { api_key: String, timezone: String },
    /// The console closed its stream, or the stream failed.
    ConsoleLeft,
    /// The wizard ended without a configuration.
    Failed(String),
}

/// What a console's attach begins with, by what the database holds of the
/// configuration.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FirstStage {
    /// A configuration is stored: the setup is not run.
    Configured,
    /// None is stored, or one this build does not read: the first-run
    /// setup writes it.
    Setup,
    /// The read failed: the console is told so and is not attached. The
    /// setup is never run over a configuration that is there.
    NotAttached(String),
}

pub(super) async fn first_stage(db: &WardsonDbClient) -> FirstStage {
    match config::stored_config(db).await {
        Ok(config::Stored::Config(_)) => FirstStage::Configured,
        Ok(config::Stored::Absent) => FirstStage::Setup,
        Ok(config::Stored::Unread(why)) => {
            warn!("The stored configuration does not read ({why}): the first-run setup writes it again");
            FirstStage::Setup
        }
        Err(e) => {
            error!("The stored configuration could not be read ({e}): this console is not attached");
            FirstStage::NotAttached(configuration_unread_notice(&e.to_string()))
        }
    }
}

/// What a console is told when the stored configuration could not be read
/// as it attached: it is neither set up again nor attached, and the console
/// attaches again by itself.
pub(super) fn configuration_unread_notice(why: &str) -> String {
    format!("The stored configuration could not be read ({why}). Nothing was changed, and this console is not attached: reconnect once the database answers.")
}

/// What a console is told when its wizard ended without a configuration.
pub(super) fn wizard_failed_notice(why: &str) -> String {
    format!("The setup could not be completed: {why}. Nothing was configured. Reconnect to start it again.")
}

/// Feed the console's answers to the first-run wizard until the stage ends.
///
/// The stage used to end one way whatever had happened, and the caller went
/// on into Learning Mode: a console that closed its stream at a question
/// (a browser tab closed, a display console restarted) got Learning Mode
/// with the built-in configuration, a model call for nobody, and session
/// `main` made before any seal. How it ended is now the answer.
///
/// The console's stream is asked first: when a console has left, nothing
/// its wizard did in the same moment matters.
pub(super) async fn drive_wizard<S>(
    incoming: &mut S,
    wizard: &mut tokio::task::JoinHandle<anyhow::Result<config::SystemConfig>>,
    wizard_tx: &mpsc::Sender<String>,
    setup_commands: &SetupCommands,
    db: &Arc<WardsonDbClient>,
    onboarding_stage: &Arc<watch::Sender<i32>>,
) -> WizardEnd
where
    S: Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    // Another console can finish the wizard first (each console that meets
    // a first run starts its own). This one's wizard would wait for an
    // answer that never comes: the stage signal lets it adopt the stored
    // configuration and move on.
    let mut stage_rx = onboarding_stage.subscribe();
    loop {
        tokio::select! {
            biased;
            msg = incoming.next() => {
                match msg {
                    Some(Ok(req)) => {
                        // The operator's message is the wizard's answer; a
                        // command is the door's. A wizard that has closed
                        // its receiver has ended: its result is read below.
                        if let Some(answer) = setup_commands.take(req).await {
                            let _ = wizard_tx.send(answer).await;
                        }
                    }
                    Some(Err(e)) => {
                        warn!("Stream error during wizard: {}", e);
                        return WizardEnd::ConsoleLeft;
                    }
                    None => {
                        debug!("Client disconnected during wizard");
                        return WizardEnd::ConsoleLeft;
                    }
                }
            }
            result = &mut *wizard => {
                return match result {
                    Ok(Ok(new_config)) => {
                        info!("Config wizard completed: name={}", new_config.name);
                        // This console is the driver: the configuration is
                        // stored. Wake any other console waiting in its own
                        // wizard so that it adopts it.
                        let _ = onboarding_stage.send_replace(OperatingMode::Learning as i32);
                        WizardEnd::Configured { api_key: new_config.api_key, timezone: new_config.timezone }
                    }
                    Ok(Err(e)) => WizardEnd::Failed(e.to_string()),
                    Err(e) => WizardEnd::Failed(format!("the setup stopped ({e})")),
                };
            }
            _ = stage_rx.changed() => {
                if let Ok(cfg) = config::load_config(db).await {
                    wizard.abort();
                    return WizardEnd::Configured { api_key: cfg.api_key, timezone: cfg.timezone };
                }
            }
        }
    }
}

/// The licence before Learning Mode. A machine that is set up and has no
/// soul yet can carry another text than the one that was accepted on it: an
/// update brought it between the two. No model is asked there before the
/// operator answered. (A first boot's wizard asks as its first question, and
/// a console of a sealed machine is asked behind its attach.) The question is
/// the stage's, as the wizard's are: one of a command's takes its place and
/// it is asked again after that. `false` where the console left.
pub(super) async fn settle_the_license<S>(incoming: &mut S, setup_commands: &SetupCommands, the_license: &crate::license::License, onboarding_stage: &Arc<watch::Sender<i32>>) -> bool
where
    S: Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    use license::{Surface, Taken};
    if !the_license.open() {
        return true;
    }
    let relay = setup_commands.question().relay();
    let mut settled = !license::ask(&relay.sink, the_license).await;
    // Another console can settle it first, and go through Learning Mode.
    let mut stage_rx = onboarding_stage.subscribe();
    while !settled {
        let said = tokio::select! {
            said = incoming.next() => said,
            _ = stage_rx.changed() => {
                settled = !the_license.open();
                continue;
            }
        };
        let Some(Ok(req)) = said else { return false };
        let secret = is_a_secret(&req);
        let Some(answer) = setup_commands.take(req).await else { continue };
        if secret {
            refuse_a_secret(setup_commands.stream()).await;
            continue;
        }
        settled = license::take_answer(&answer, &relay.sink, the_license, Surface::BeforeLearning).await == Taken::Accepted;
    }
    relay.flush().await;
    setup_commands.stage_is_left().await;
    true
}

use crate::provider::openai_compat::bearer_state_path;
