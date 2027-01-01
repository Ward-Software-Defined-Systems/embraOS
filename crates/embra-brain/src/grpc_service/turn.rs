//! The turn: `handle_request`, the operator's message through the tool loop to the persisted turn, the attach, the trigger and the delete flow it dispatches.

use super::*;

/// Handle a single incoming conversation request.
///
/// A caller that dispatches a message of its own making (the resume
/// briefing, the delete flow) sets `active_session` first or attaches a
/// session: a user message without one is answered with the no-session
/// notice, and the model is not called.
pub(super) async fn handle_request(
    req: ConversationRequest,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> anyhow::Result<()> {
    handle_turn(req, Handed::Nothing, tx, ctx, config_tz, api_key, stop_rx).await
}

/// Why a message was not sent on, said to the console that sent it: the
/// stored configuration could not be read (`failed`: the read's own
/// words), or the database holds none this build reads.
pub(super) fn no_configuration_notice(failed: Option<&str>) -> String {
    match failed {
        Some(why) => format!("This message was not sent on: the stored configuration could not be read ({why}). Nothing was asked of a model. Send it again."),
        None => "This message was not sent on: this instance holds no configuration this build reads. Nothing was asked of a model.".to_string(),
    }
}

/// What a turn is handed with its request, when it is more than a message
/// a console sent. It reaches the turn in-band, never by a marker a
/// console's next message would take.
pub(super) enum Handed<'a> {
    Nothing,
    /// `/continue`: the last call of the turn a failed model call cut is
    /// sent again. Which turn that is, the turn finds when it runs.
    Continue,
    /// A swarm turn (embraOS-Epoch-Swarm, experimental): nobody typed it.
    /// The runner started it under the turn gate, which it holds.
    Swarm(&'a super::swarm::Job),
    /// A resume briefing (an attach after an absence, `/switch`): the
    /// absence it tells of. It rides its own turn, so that a message
    /// another console sent meanwhile, which can get the gate first, is
    /// never taken for it.
    Briefing(crate::sessions::ResumeBriefing),
    /// The turn a reminder or a job asked for (`act: true`), the same way.
    Trigger(crate::sessions::TriggerTurn),
    /// A command's own words to the model (`/feedback-loop`): the operator's
    /// turn, in all but what `/attach` staged. That waits for the message the
    /// operator writes.
    Command,
    /// `/sessions delete`'s first turn, a command's as well: it asks the
    /// operator for the reason, and at its end that question waits for its
    /// answer.
    DeletionAsks(super::attach::DeletionAsks),
}

/// A swarm turn, saved under `row`: the brain's own, like the turn
/// `/continue` hands over. `ctx` is the runner's, with a sink nobody
/// reads; every console is shown the turn through the mirror. The turn
/// says how it ended in the job's report once it is saved.
pub(super) async fn swarm_turn(
    job: &super::swarm::Job,
    row: String,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> anyhow::Result<()> {
    let request = ConversationRequest {
        request_type: Some(conversation_request::RequestType::UserMessage(UserMessage { content: row, ..Default::default() })),
    };
    handle_turn(request, Handed::Swarm(job), tx, ctx, config_tz, api_key, stop_rx).await
}

/// A resume briefing's turn: the row `[Session resumed]`, the absence
/// `briefing` tells of.
pub(super) async fn briefing_turn(
    briefing: crate::sessions::ResumeBriefing,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> anyhow::Result<()> {
    handle_turn(synthetic_message(BRIEFING_ROW.to_string()), Handed::Briefing(briefing), tx, ctx, config_tz, api_key, stop_rx).await
}

/// The turn a reminder or a job asked for, saved under `row`.
pub(super) async fn trigger_turn(
    trigger: crate::sessions::TriggerTurn,
    row: String,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> anyhow::Result<()> {
    handle_turn(synthetic_message(row), Handed::Trigger(trigger), tx, ctx, config_tz, api_key, stop_rx).await
}

/// The row a resume briefing is saved under.
pub(super) const BRIEFING_ROW: &str = "[Session resumed]";

/// A message of the brain's own making, as a console's would arrive.
fn synthetic_message(content: String) -> ConversationRequest {
    ConversationRequest {
        request_type: Some(conversation_request::RequestType::UserMessage(UserMessage { content, ..Default::default() })),
    }
}

/// `handle_request`, with what the turn is handed. With `/continue` the
/// user message is the row the turn is saved under and the model is sent
/// the cut call's messages as they were: nothing is built from the
/// history. With a swarm turn the message is the row, and the model reads
/// the job's block. Neither takes what waits for the operator's next
/// message (a setup step, a briefing, a trigger).
async fn handle_turn(
    req: ConversationRequest,
    handed: Handed<'_>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
) -> anyhow::Result<()> {
    // The request's future is the largest of the brain's (a turn's whole
    // state, some 33 KB): on the heap, it is no part of the futures of the
    // callers that await a turn (a console's stream, the swarm's runner, a
    // briefing, a trigger), each of which a debug build copies on its stack
    // as it starts. Inline, a swarm turn's test needed the whole of a test
    // thread's 2 MiB and overflowed it now and then.
    let mut entered = Entered::default();
    let result = Box::pin(run_request(req, handed, tx, ctx, config_tz, api_key, stop_rx, &mut entered)).await;
    // A turn that other consoles were shown went through a tee (`mirror`),
    // which ended with the turn's arm: its last frame is in this stream's
    // sink before the caller sends the next one, on every way out. Waited
    // for while the gate is still held: the next turn may be another
    // console's, and it opens a tee of its own once this one has ended on
    // the bus (`MirrorBus::live` is one turn's).
    ctx.mirror.drain().await;
    // A console whose turn waited for the gate was shown as busy. A turn
    // that goes ahead ends with a `Done`, which takes that away; one that is
    // refused after the wait has none. Said while the gate is still held:
    // the next turn may be another console's, and shows this one as busy
    // again.
    if entered.shown_waiting {
        let not_busy = ThinkingState { is_thinking: false, name: String::new(), current_tool: String::new() };
        let _ = tx.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::Thinking(not_busy)) })).await;
    }
    drop(entered);
    // A /provider switch that was queued while something ran with no
    // session attached is applied once nothing runs: here, on every way
    // out of a request, whether a turn ran to its end or left early, and
    // after a command that held the mark itself (a Guardian check). A
    // request that ends while another console's turn still runs leaves
    // the queue to that turn's way out.
    if !ctx.in_turn.load(Ordering::SeqCst) {
        apply_queued_switch(&ctx.pending_provider, &ctx.db, &ctx.session_mgr).await;
    }
    result
}

/// What a request's turn holds and has shown, for [`handle_turn`] to give
/// back on every way out of it.
#[derive(Default)]
struct Entered {
    /// The gate, from the end of the wait to the end of the request.
    pass: Option<super::turn_gate::TurnPass>,
    /// Its console was shown as busy while the turn waited, and the turn has
    /// not shown itself yet.
    shown_waiting: bool,
}

/// A document that the system prompt is built from beside the soul; `Null`
/// where there is none. One that could not be read is asked for once more,
/// and the operator is told when the turn goes without it: the prompt then
/// lacks a part, and the model does not know that it does.
async fn part_of_the_prompt(db: &WardsonDbClient, collection: &str, id: &str, what: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) -> serde_json::Value {
    let mut read = db.read(collection, id).await;
    if read.as_ref().is_err_and(|e| !crate::db::error::is_not_found(e)) {
        read = db.read(collection, id).await;
    }
    match read {
        Ok(doc) => doc,
        Err(e) if crate::db::error::is_not_found(&e) => serde_json::Value::Null,
        Err(e) => {
            warn!("{collection}/{id} could not be read for the system prompt: {e}");
            send_system(tx, format!("{what} could not be read ({e}): this turn goes without it."), SystemMessageType::Warning).await;
            serde_json::Value::Null
        }
    }
}

/// An attachment that cannot be read is staged no more, and its console is
/// told how to go on; empty for one that the message itself named.
async fn staged_no_more(session_mgr: &RwLock<SessionManager>, session: &str, which: &str) -> &'static str {
    if session_mgr.write().await.unstage_unread(session, which) {
        " It is staged no more: send the message again to go on without it."
    } else {
        ""
    }
}

/// Where an attach lands.
struct Landing {
    /// The session every console is in before it.
    before: Option<String>,
    session: String,
    /// The epoch this instance works in: its consoles are in its session.
    seat: Option<crate::swarm::hub::Seat>,
    /// The session the attach was for, when it lands in the epoch's.
    turned_from: Option<String>,
}

impl Landing {
    /// An attach that names `asked`: an explicit name, then the session the
    /// consoles are in, then the one used last, then `main`. While this
    /// instance works in an epoch every attach lands in the epoch's session,
    /// and one that was for another is told so under the replay.
    ///
    /// An error, in words for the console, where which one was used last
    /// could not be read: `main` in its place would be another session.
    async fn of(asked: &str, session_mgr: &RwLock<SessionManager>, swarm: &crate::swarm::hub::Hub) -> Result<Landing, String> {
        let (store, before) = {
            let mgr = session_mgr.read().await;
            (mgr.store(), mgr.active_session.clone())
        };
        let session = match &before {
            _ if !asked.is_empty() => asked.to_string(),
            Some(active) => active.clone(),
            None => match store.get_most_recent_active().await {
                Ok(recent) => recent.map_or_else(|| "main".to_string(), |recent| recent.name),
                Err(e) => return Err(format!("Which session was used last could not be read ({e}), and none is attached. /sessions names them, and /switch <name> goes into one.")),
            },
        };
        let seat = swarm.seat();
        let (session, turned_from) = match &seat {
            Some(seat) if seat.session != session => (seat.session.clone(), Some(session)),
            _ => (session, None),
        };
        Ok(Landing { before, session, seat, turned_from })
    }

    fn changes_the_session(&self) -> bool {
        self.before.as_deref() != Some(self.session.as_str())
    }

    /// Whether the session is yet to be made, or why the attach is refused,
    /// as its console is told.
    async fn is_new(&self, store: &crate::sessions::SessionStore, db: &Arc<WardsonDbClient>) -> Result<bool, String> {
        let session = &self.session;
        if let Some(why) = crate::sessions::only_read(session) {
            return Err(why.to_string());
        }
        // A probe that failed is not an absent session: "new" would skip
        // the two looks below and attach the wrong thing (#59).
        let unseen = |e: anyhow::Error| format!("Could not check session '{session}': {e}. Nothing was attached; try again.");
        if !store.session_exists(session).await.map_err(unseen)? {
            return store.may_create(session).await.map(|()| true).map_err(|e| not_created(session, &e));
        }
        // Soft-deleted sessions are unattachable during their grace period
        // (the sheet filters them out, but a stale client or an explicit
        // name can still ask). Restore is the sanctioned path.
        if store.get_meta(session).await.map_err(unseen)?.is_some_and(|meta| meta.state == SessionState::Deleted) {
            return Err(format!("Session '{session}' is deleted (grace period) — /sessions restore {session} to recover it, or /new a different session."));
        }
        // Cross-provider session-resume hard-block (locked decision #3): a
        // session whose record names another provider than the active one is
        // refused rather than corrupted on its first turn.
        if let Err(why) = check_session_provider(db, session).await {
            return Err(why.told(session, self.before.as_deref()));
        }
        Ok(false)
    }
}

/// What a console is told when the session its attach was to make is not made.
fn not_created(session: &str, e: &anyhow::Error) -> String {
    format!("Could not create session '{session}': {e}")
}

/// The request itself: [`handle_turn`] is its one caller, and takes back
/// what is `entered`.
#[expect(clippy::too_many_arguments, reason = "the request's seven inputs, passed on, and what its caller takes back afterwards")]
async fn run_request(
    req: ConversationRequest,
    handed: Handed<'_>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    ctx: &ServiceCtx,
    config_tz: &str,
    api_key: &str,
    stop_rx: &watch::Receiver<u64>,
    entered: &mut Entered,
) -> anyhow::Result<()> {
    let ServiceCtx {
        db,
        session_mgr,
        in_turn,
        // The queued provider switch is `handle_turn`'s: applied on every way out.
        pending_provider: _,
        pending_key_setup,
        pending_openai_compat_setup,
        pending_session_delete,
        pending_backup_restore,
        asked,
        license: the_license,
        login: _,
        turns,
        mirror,
        swarm,
        learning_aside,
    } = ctx;
    let self_in_turn = in_turn.clone();
    match req.request_type {
        Some(conversation_request::RequestType::UserMessage(msg)) => {
            // A turn of `/continue`'s: its message is the brain's own row,
            // never an answer to a setup step, a restore's confirmation or
            // a delete flow's reason.
            let commanded = matches!(handed, Handed::Command | Handed::DeletionAsks(_));
            let typed = commanded || matches!(handed, Handed::Nothing);
            let (continuing, job, briefing, trigger, deletion_asks) = match handed {
                Handed::Nothing | Handed::Command => (false, None, None, None, None),
                Handed::Continue => (true, None, None, None, None),
                Handed::Swarm(job) => (false, Some(job), None, None, None),
                Handed::Briefing(briefing) => (false, None, Some(briefing), None, None),
                Handed::Trigger(trigger) => (false, None, None, Some(trigger), None),
                Handed::DeletionAsks(asks) => (false, None, None, None, Some(asks)),
            };
            // And so is a swarm turn's row: a row the brain wrote is no
            // answer to anything a console was asked, and takes no marker
            // that waits for the operator's next message.
            let own = continuing || job.is_some();
            // D2: intercept the user message as a candidate API key
            // when /provider --setup queued a target. Validates,
            // persists per-provider key + STATE file, clears flag.
            // On invalid: keeps flag set so the operator can retry
            // with the next message.
            // Sprint 5 follow-up: intercept user messages while the
            // OpenAI-compat reconfigure state machine is active.
            // Each message advances one step; on completion or error
            // the state is cleared.
            {
                let mut state_opt =
                    if own { None } else { pending_openai_compat_setup.lock().await.take() };
                if let Some(mut state) = state_opt.take() {
                    let outcome = handle_pending_openai_compat_step(
                        &mut state,
                        &msg.content,
                        tx,
                        db,
                        pending_openai_compat_setup,
                    )
                    .await;
                    if matches!(outcome, SetupStepOutcome::Advance) {
                        *pending_openai_compat_setup.lock().await = Some(state);
                    } else if matches!(outcome, SetupStepOutcome::Complete)
                        && state.model_only
                        && let Ok(cfg) = config::load_config(db).await
                    {
                        let brain = display_model_for(&cfg.api_provider, &cfg);
                        send_brain_status(tx, db, &cfg, session_mgr, &brain).await;
                    }
                    // Complete and Error already cleared the Mutex
                    // (or didn't reinstate it). Either way the flow ends
                    // here without invoking the regular conversation path.
                    return Ok(());
                }
            }

            // A pending `/backup restore`: this message is the answer, the
            // exact confirmation or anything else; it never reaches the model.
            if !own && let Some(pending) = pending_backup_restore.lock().await.take() {
                super::update::handle_restore_answer(&pending, &msg.content, tx).await;
                return Ok(());
            }

            let pending_step = if own { None } else { *pending_key_setup.lock().await };
            match pending_step {
                Some(KeySetupStep::Key(target)) => {
                    let candidate = msg.content.trim().to_string();
                    handle_pending_key_setup(target, candidate, tx, db, pending_key_setup).await;
                    return Ok(());
                }
                Some(KeySetupStep::Model(target)) => {
                    handle_setup_model_pick(target, &msg.content, tx, db, session_mgr, pending_key_setup).await;
                    return Ok(());
                }
                None => {}
            }

            // What was typed under a mask is no message to the model, and
            // every question that could have taken it is behind us: the one
            // it was typed for ended (a command, a stream that was new).
            if !own && msg.secret_answer {
                super::questions::refuse_a_secret(tx).await;
                return Ok(());
            }

            // One turn at a time (`turn_gate`): the gate is held from here
            // to the end of the request, through the save and a delete's
            // execution, on every way out. An answer to a setup step or to
            // a restore's confirmation, above, is no turn and waits for
            // none. The stop observer is taken after the wait
            // (`begin_turn`, below), so a stop that ended the turn before
            // this one does not end this one.
            //
            // A swarm turn's runner entered the gate before it started the
            // turn, and holds it until the turn's answer is sent.
            entered.pass = match job {
                Some(_) => None,
                None => {
                    if let Some(holder) = turns.gate.held_by() {
                        send_system(tx, holder.told_to_one_who_waits().to_string(), SystemMessageType::Info).await;
                        // Shown as busy while it waits: a console sends its stop
                        // (Esc, the phone's button) only while it is told that
                        // something runs, and the stop is for the turn that does.
                        // The name is left out; a console keeps the one it has.
                        entered.shown_waiting = true;
                        let _ = tx
                            .send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::Thinking(ThinkingState {
                                    is_thinking: true,
                                    name: String::new(),
                                    current_tool: String::new(),
                                })),
                            }))
                            .await;
                    }
                    Some(turns.gate.enter(Holder::Turn).await)
                }
            };

            // Guided /sessions delete flow: this console was asked for the
            // reason, and this message is it — take the state; the
            // enrichment step below swaps in the memorize prompt and the
            // post-persistence step executes the deletion on the model's
            // READY marker. Not an early-return intercept: the reason must
            // reach the model. A row the brain wrote is no answer, a
            // briefing's and a command's among them (the command took the
            // question away before it). A turn that ends before its first
            // model call gives the question back: its console was told to
            // send the message again.
            let answers = typed && !commanded;
            let mut reason = TakenReason { slot: pending_session_delete, taken: if answers { pending_session_delete.lock().await.take() } else { None } };
            let delete_exec = reason.taken.clone();

            // No-session guard (session-ux-fixes). The historical fallback
            // ran the turn against a literal "default" session: normally
            // nonexistent, so the model answered with empty history and
            // both append_message calls silently no-opped — a ghost turn.
            // Blocking here (after the sessionless setup intercepts above,
            // which legitimately consume messages post-/close) also closes
            // the cross-provider hole: this path never runs
            // check_session_provider, so a real "default" session pinned
            // to another provider would have been silently contaminated.
            // The message of a console that had set Learning Mode aside is
            // Learning Mode's: with a soul that was sealed elsewhere since it
            // is no turn (`SealedMeanwhile`). A turn that a reminder asked
            // for is one, whichever console's stream it runs on.
            if typed && *learning_aside && matches!(learning::is_soul_sealed(db).await, Ok(true)) {
                return Err(SealedMeanwhile.into());
            }
            let session_name = {
                let mgr = session_mgr.read().await;
                match mgr.active_session.clone() {
                    Some(name) => name,
                    // A machine without a soul has no session to name: its
                    // console goes back into Learning Mode.
                    None if matches!(learning::is_soul_sealed(db).await, Ok(false)) => return Err(NoSoul.into()),
                    None => {
                        let most_recent = mgr
                            .get_most_recent_active()
                            .await
                            .ok()
                            .flatten()
                            .map(|m| m.name);
                        drop(mgr);
                        let _ = tx.send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(
                                SystemMessage {
                                    content: no_session_block_message(most_recent.as_deref()),
                                    msg_type: SystemMessageType::Error as i32,
                                }
                            )),
                        })).await;
                        return Ok(());
                    }
                }
            };

            // A deletion's question is asked in the session the command was
            // given in. Another console moved them all while it waited for
            // the gate: the deletion ends, as one that waits for its reason
            // does (`end_the_deletions`).
            if let Some(asks) = deletion_asks.as_ref().filter(|asks| asks.asked_in != session_name) {
                send_system(tx, format!("Session delete flow for '{}' cancelled: {}", asks.name, super::questions::moved_to(Some(&session_name))), SystemMessageType::Info).await;
                return Ok(());
            }

            // The turn's sink from here on: this stream's own, or a tee
            // while another console asked to be shown every turn
            // (`mirror`). The tee ends with this arm, on every way out, and
            // `handle_turn` waits for its last frame.
            //
            // Nobody started a swarm turn, and every console is shown it.
            let tee = match job {
                Some(_) => mirror.open_for_all(tx, &msg.content),
                None => mirror.open(tx, &msg.content),
            };
            let (own_sink, tx) = (tx, tee.sender());

            // Load config — api_key is the boot key embrad handed the brain (EMBRA_API_KEY) or a development host's env, not WardSONDB.
            // A turn runs on the stored configuration or not at all: the
            // boot's defaults in its place name Anthropic whatever provider
            // that key is of, and know no gateway, no tool policy and no
            // stored secret (`config::stored_config`).
            let loaded_config = match config::stored_config(db).await {
                Ok(config::Stored::Config(stored)) => *stored,
                other => {
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                            content: no_configuration_notice(other.err().map(|e| e.to_string()).as_deref()),
                            msg_type: SystemMessageType::Error as i32,
                        })),
                    })).await;
                    return Ok(());
                }
            };
            let config_name = loaded_config.name.clone();

            // Provider-aware credential precheck. For Anthropic/Gemini,
            // require a key (either the boot key or the resolved
            // per-provider field). For OpenAI-compat presets, no api_key
            // is expected — endpoint+model presence is the relevant
            // configuration check, handled per-call in
            // build_openai_compat_provider.
            let active_kind = ProviderKind::from_str(&loaded_config.api_provider)
                .unwrap_or(ProviderKind::Anthropic);
            // The environment variable that carries the key, for a provider
            // that takes one.
            let key_env_var = match active_kind.wire() {
                crate::provider::Wire::Anthropic => Some("ANTHROPIC_API_KEY"),
                crate::provider::Wire::Gemini => Some("GEMINI_API_KEY"),
                crate::provider::Wire::OpenAi => Some("OPENAI_API_KEY"),
                crate::provider::Wire::OpenAiCompat(_) => None,
            };
            if let Some(env_var) = key_env_var
                && api_key.is_empty()
                && loaded_config.key_for(active_kind).is_none()
            {
                let provider_label = active_kind.label();
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content: format!(
                                "No {provider_label} API key configured. Set {env_var}, run /provider --setup {}, or re-run the wizard.",
                                active_kind.as_str()
                            ),
                            msg_type: SystemMessageType::Error as i32,
                        }
                    )),
                })).await;
                return Ok(());
            }

            // Build system prompt: from a soul that was read, or the turn is
            // refused (`learning::soul_for_turn`, Embra #11). A machine that
            // has none sealed yet runs no turn either: its console goes back
            // into Learning Mode (`NoSoul`). The seal is read once; the load
            // probes the collection no second time (#38).
            let soul = match learning::soul_for_turn(db).await {
                learning::SoulForTurn::Refused(text) => {
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage {
                                content: text,
                                msg_type: SystemMessageType::Error as i32,
                            }
                        )),
                    })).await;
                    return Ok(());
                }
                learning::SoulForTurn::Unsealed => return Err(NoSoul.into()),
                learning::SoulForTurn::Sealed(soul) => soul,
            };
            let system_prompt = {
                // Operational mode — build full system prompt
                // Pass the soul as a Value — operational_mode renders it
                // into the embraOS constitution via brain::render_constitution.
                // The stored doc is read-only here; never re-serialized into
                // storage, so the SHA-256 seal and trustd verification are
                // untouched.
                // Pass the profile as a Value — operational_mode renders
                // it via brain::render_user_profile. Read-only; the profile
                // is not sealed, so no hash/trustd interaction.
                let user_profile = part_of_the_prompt(db, "memory.user", "user", "The operator's profile", tx).await;
                // Part of the system prompt, which is the same on every
                // turn of a session: what goes in here is fixed for the
                // session. A clock, a turn count or anything else that
                // moves per turn belongs in the user message
                // (`knowledge::enrichment::build_turn_context`).
                let session_context = format!("Session: {}, Timezone: {}", session_name, config_tz);
                if crate::identity_graph::is_graph_soul(&soul) {
                    // Graph mode (kg-native-identity): identity lives IN
                    // the sealed graph — no memory.identity read (imported
                    // instances never write one). Renders from the sealed
                    // doc → byte-stable per seal, cache-warm.
                    crate::brain::operational_mode_graph(
                        &config_name, &soul, &user_profile, &session_context,
                    )
                } else {
                    // Legacy flat-soul path — byte-for-byte unchanged
                    // (legacy_prompt_golden_tests). Pass identity as a
                    // Value — operational_mode renders it into the embraOS
                    // character portrait via brain::render_identity.
                    // Read-only; identity is not sealed, so there is no
                    // hash/trustd interaction.
                    let identity = part_of_the_prompt(db, "memory.identity", "identity", "The identity document", tx).await;
                    crate::brain::operational_mode(
                        &config_name, &soul, &identity, &user_profile, &session_context,
                    )
                }
            };

            // Construct the right provider per-turn based on the
            // persisted config. Stage 8's /provider switch updates
            // config.system.api_provider AND mirrors the target's
            // per-provider key into loaded_config.api_key — so we
            // resolve the active key from the persisted config
            // rather than the brain-startup parameter (which holds
            // whatever key was on STATE at boot, NOT the post-swap
            // key). key_for falls back to legacy api_key when the
            // active provider matches, which is the post-swap case.
            // Provider construction is shared with the guardian replicant
            // check via `build_provider_from_config`. The per-turn loop
            // keeps the per-turn "gemini turn starting" diagnostic; an
            // unconfigured OpenAI-compat preset surfaces as a
            // SystemMessage as before.
            let provider_kind = ProviderKind::from_str(&loaded_config.api_provider)
                .unwrap_or(ProviderKind::Anthropic);
            // A model whose chat template writes the reasoning of earlier
            // turns into its prompt gets it back with them, and a turn it
            // leads is stored with its reasoning: a native model by its
            // family's dialect, a local server's by its name
            // (`openai_compat::keeps_reasoning`). Anthropic, Gemini and
            // OpenAI carry their thinking in blocks of their own within a
            // turn and are sent none between turns.
            let keeps_reasoning = match provider_kind.wire() {
                crate::provider::Wire::OpenAiCompat(preset) => {
                    crate::provider::openai_compat::keeps_reasoning(preset, loaded_config.openai_compat.fields(preset).1)
                }
                crate::provider::Wire::Anthropic | crate::provider::Wire::Gemini | crate::provider::Wire::OpenAi => false,
            };
            if provider_kind == ProviderKind::Gemini {
                let model_id = resolve_gemini_model_id(&loaded_config);
                info!(
                    target: "gemini::diag",
                    model = %model_id,
                    session = %session_name,
                    "gemini turn starting"
                );
            }
            let provider: Arc<dyn LlmProvider> =
                match build_provider_from_config(&loaded_config, api_key) {
                    Ok(p) => p,
                    Err(msg) => {
                        let _ = tx
                            .send(Ok(ConversationResponse {
                                response_type: Some(
                                    conversation_response::ResponseType::System(SystemMessage {
                                        content: msg,
                                        msg_type: SystemMessageType::Error as i32,
                                    }),
                                ),
                            }))
                            .await;
                        return Ok(());
                    }
                };
            // The static registry and nothing else. A dynamic Guardian tool
            // is reached through the `guardian_*` meta-tools and is never
            // added to this list: what the model is shown stays the same
            // from turn to turn and from instance to instance.
            let descriptors: Vec<&'static tools::registry::ToolDescriptor> =
                tools::registry::all_descriptors().collect();
            let tool_manifest: ToolManifest = provider.build_tool_manifest(&descriptors);

            // Set the in-flight flag so /provider commands queue
            // instead of swapping mid-turn. Cleared in a drop guard so
            // the flag never sticks if this future is cancelled.
            // Per-turn operator-stop observer: snapshots the generation
            // now, so only a StopTurn fired DURING this turn trips it.
            let (in_turn_guard, mut stop_check) = begin_turn(&self_in_turn, stop_rx, &session_name);
            // The swarm's hub hears of every turn on this instance: its
            // peers are told what its intelligence does, and what a turn
            // read of the epoch's messages is taken once the turn is saved.
            let on_the_hub = super::swarm::TurnOnTheHub::begin(swarm);

            // Load session history. A history that cannot be read is not an
            // empty one: the turn would run without its context and its
            // appends would graft onto the real document (#59).
            let history = {
                let mgr = session_mgr.read().await;
                match mgr.load_history(&session_name).await {
                    Ok(h) => h,
                    Err(e) => {
                        drop(mgr);
                        send_system(
                            tx,
                            format!(
                                "Could not load the history of session '{}': {}. Nothing was sent to the model; try again.",
                                session_name, e
                            ),
                            SystemMessageType::Error,
                        )
                        .await;
                        return Ok(());
                    }
                }
            };

            // `/continue` looked at what it goes on with before it waited
            // for the gate, and the turn that ran meanwhile can have left
            // another session or another model, or ended the cut turn. So
            // it is decided here, on the configuration this turn runs on,
            // and only now is the cut turn taken out: a continued turn that
            // ended further up leaves it kept.
            let resumed = if continuing {
                let mut sessions = session_mgr.write().await;
                let model = display_model_for(&loaded_config.api_provider, &loaded_config);
                if let Some(why) = continue_refusal(&what_continues(&sessions, &loaded_config.api_provider, &model)) {
                    drop(sessions);
                    send_system(tx, why, SystemMessageType::Info).await;
                    return Ok(());
                }
                sessions.take_cut_turn(&session_name)
            } else {
                None
            };
            let (resumed_messages, resumed_system, resumed_iter, resumed_started) = match resumed {
                Some(cut) => (Some(cut.messages), Some(cut.system), cut.tool_iter, Some(cut.turn_started)),
                None => (None, None, 0, None),
            };
            let system_bundle = SystemPromptBundle {
                // `/continue`: the call that failed goes back under the
                // system prompt it had, not the one built above. The soul
                // was read for that one all the same, or the turn refused.
                text: resumed_system.unwrap_or(system_prompt),
                session_name: session_name.clone(),
            };

            // Resume-briefing branch: an attach or `/switch` hands its
            // briefing to this turn (existing session with prior history,
            // Operational mode), in-band: a message another console sent
            // meanwhile may get the gate first, and is no briefing. The
            // `<session_resumption>` wrapper is substituted for the
            // brain-facing call. Raw `msg.content` (`[Session resumed]`) is
            // what the persistence step at the end of this handler writes
            // to history, mirroring the auto-enrichment pattern below.
            let pending_briefing = briefing;
            // A trigger turn (a reminder or job with act=true fired) is
            // handed the same way: synthetic for the attachments, an
            // operator turn for the events block.
            let pending_trigger = trigger;
            let of_reminder = pending_trigger.as_ref().and_then(|trigger| trigger.reminder.clone());
            // A briefing or a trigger's turn is decided on before the gate,
            // and the brain may have taken its seat in an epoch while this
            // one waited: the consoles are in the epoch's session now, and
            // its turns are the swarm's. Neither is run there. The
            // briefing's attach showed the session it was for; the
            // trigger's notice was shown.
            if (pending_briefing.is_some() || pending_trigger.is_some()) && swarm.seat().is_some_and(|seat| seat.session == session_name) {
                info!(
                    target: "sessions",
                    session = %session_name,
                    what = if pending_briefing.is_some() { "resume briefing" } else { "trigger turn" },
                    "not run: the session is an epoch's, and its work goes on"
                );
                return Ok(());
            }
            // The turn a reminder or a job asked for runs. Its notice can
            // stand far above by now (`notices`), and its reply needs the
            // row on this console too; nothing went through the tee yet.
            if pending_trigger.is_some() {
                mirror.own_row(own_sink, &msg.content).await;
            }
            // A message of the operator's own goes on from where the session
            // is: a turn that was cut before it is no longer the one to
            // continue (this turn is told what was cut). A briefing, a
            // trigger and a swarm turn are turns of the brain's own making
            // and leave it kept.
            if !own && pending_briefing.is_none() && pending_trigger.is_none() {
                session_mgr.write().await.drop_cut_turn(&session_name);
            }
            // Where the next events block starts: this turn's start, stamped
            // on the session once the turn is saved (`sessions::events`). A
            // continued turn keeps the start of the turn it continues: it
            // is shown nothing that happened since.
            let turn_started = resumed_started.unwrap_or_else(chrono::Utc::now);
            // When this run began: what a model counts of the session from
            // here on is this turn's. The cut turn it may go on with has
            // counts of its own, and another turn can have come between.
            let run_began = chrono::Utc::now();

            // Auto-KG-enrichment: wrap the user message in a <retrieved_context>
            // block when the knowledge graph has relevant prior knowledge. The
            // system prompt is left untouched so Anthropic prompt caching stays
            // warm. The turn is saved with `msg.content` (what the consoles and
            // the session tools read) and with what the model was sent
            // (`Message::sent`), which every later turn reads it as: the
            // history the model is shown only grows, and a model server's
            // cache of the conversation holds across turns.
            // Media on this turn: the client's explicit `attachment_ids` ∪
            // whatever `/attach` staged for the session. Synthetic turns
            // (resume briefing, a command's own words, the delete flow's two)
            // never consume the staging. An unknown id aborts the turn with an Error frame
            // and persists nothing; the staging is drained only on success.
            let media_store = media::MediaStore::default_store();
            let synthetic_turn =
                pending_briefing.is_some() || delete_exec.is_some() || pending_trigger.is_some() || own || commanded;
            // A briefing is a turn of the brain's own making: cut by a
            // failed call it saves nothing (the attach's cooldown counts on
            // a failed briefing leaving the session as it was).
            let is_briefing = pending_briefing.is_some();
            // The briefing carries <while_away>, and the delete flow and a
            // swarm turn nothing: every other turn, a trigger turn
            // included, carries the events. What happened on this instance
            // is its operator's, and a swarm turn's answer leaves it.
            let carries_events = pending_briefing.is_none() && delete_exec.is_none() && !own;
            let mut turn_media: Vec<media::MediaMeta> = Vec::new();
            // Text files on this turn, each with its text: the paths the
            // client named (jailed to the workspace) ∪ those `/attach
            // <path>` staged, read now and gated as text. One that cannot
            // be read aborts the turn like an unknown image id.
            let mut turn_files: Vec<(media::text::TextUpload, String)> = Vec::new();
            if !synthetic_turn {
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                for id in &msg.attachment_ids {
                    match media_store.meta(id).await {
                        Ok(meta) => {
                            if seen.insert(meta.id.clone()) {
                                turn_media.push(meta);
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::System(
                                    SystemMessage {
                                        content: format!("Attachment '{}' is not available: {}. Nothing was sent.", id, e),
                                        msg_type: SystemMessageType::Error as i32,
                                    }
                                )),
                            })).await;
                            return Ok(());
                        }
                    }
                }
                let staged = session_mgr.read().await.staged_media(&session_name).to_vec();
                for meta in staged {
                    if seen.insert(meta.id.clone()) {
                        turn_media.push(meta);
                    }
                }
                let mut seen_paths: std::collections::HashSet<std::path::PathBuf> =
                    std::collections::HashSet::new();
                let staged_files = session_mgr.read().await.staged_files(&session_name).to_vec();
                let named: Vec<(String, Result<std::path::PathBuf, String>)> = msg
                    .file_paths
                    .iter()
                    .map(|p| (p.clone(), media::text::wire_upload_path(p)))
                    .chain(staged_files.into_iter().map(|u| (u.path.display().to_string(), Ok(u.path))))
                    .collect();
                for (shown, resolved) in named {
                    let outcome = match resolved {
                        Ok(path) => {
                            if !seen_paths.insert(path.clone()) {
                                continue;
                            }
                            media::text::read_attached(&path).await
                        }
                        Err(e) => Err(e),
                    };
                    match outcome {
                        Ok(read) => turn_files.push(read),
                        Err(e) => {
                            let then = staged_no_more(session_mgr, &session_name, &shown).await;
                            send_system(tx, format!("Attached file '{shown}' is not available: {e}. Nothing was sent.{then}"), SystemMessageType::Error).await;
                            return Ok(());
                        }
                    }
                }
                // One limit for everything the message carries: images and
                // text files, named on the message or staged with `/attach`.
                if turn_media.len() + turn_files.len() > media::MEDIA_MAX_PER_MESSAGE {
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage {
                                content: format!(
                                    "{} attachments on one message; the limit is {}. Use `/attach clear` and send fewer. Nothing was sent.",
                                    turn_media.len() + turn_files.len(),
                                    media::MEDIA_MAX_PER_MESSAGE
                                ),
                                msg_type: SystemMessageType::Error as i32,
                            }
                        )),
                    })).await;
                    return Ok(());
                }
            }
            let mut turn_images: Vec<crate::provider::ir::ImageData> = Vec::with_capacity(turn_media.len());
            let mut turn_refs: Vec<crate::brain::AttachmentRef> = Vec::with_capacity(turn_media.len());
            for meta in &turn_media {
                match media_store.get_for_a_model(&meta.id).await {
                    Ok((m, copy)) => {
                        turn_images.push(media::store::to_image_data(&m, &copy));
                        turn_refs.push(media::store::to_attachment_ref(&m, media_store.dir()));
                    }
                    Err(e) => {
                        let then = staged_no_more(session_mgr, &session_name, &meta.id).await;
                        send_system(tx, format!("Attachment '{}' could not be read: {e}. Nothing was sent.{then}", meta.id), SystemMessageType::Error).await;
                        return Ok(());
                    }
                }
            }
            // Every attachment is read: from here on nothing refuses the
            // message for one, and what it carries is staged no more.
            if !turn_media.is_empty() || !turn_files.is_empty() {
                session_mgr.write().await.unstage(&session_name, &turn_media, &turn_files);
            }
            if !turn_images.is_empty() {
                let dims: Vec<String> = turn_images
                    .iter()
                    .map(|i| format!("{}×{}", i.width, i.height))
                    .collect();
                info!(
                    target: "media",
                    session = %session_name,
                    images = turn_images.len(),
                    bytes = turn_refs.iter().map(|r| r.bytes).sum::<u64>(),
                    dims = %dims.join(","),
                    "attachments on user turn"
                );
            }
            for (u, _) in &turn_files {
                turn_refs.push(media::text::to_attachment_ref(u));
            }
            // The consoles shown this turn get the cards of what the
            // operator attached under its row, live (the image is opened
            // where a console shows images): the turn's own console showed
            // them when they were sent.
            mirror.show_beside_the_row(attachment_frames("user", &turn_refs, false));
            if !turn_files.is_empty() {
                // A text file rides the turn as its text (to TEXT_INLINE_MAX),
                // a document as a block that names it: counted apart, the
                // text by what the turn carries, a document by its file.
                let (documents, texts): (Vec<_>, Vec<_>) = turn_files.iter().partition(|(u, _)| media::text::is_document(u));
                info!(
                    target: "media",
                    session = %session_name,
                    texts = texts.len(),
                    inlined_bytes = texts.iter().map(|(_, t)| t.len().min(media::text::TEXT_INLINE_MAX)).sum::<usize>(),
                    documents = documents.len(),
                    document_file_bytes = documents.iter().map(|(u, _)| u.bytes).sum::<u64>(),
                    "files attached on user turn"
                );
            }

            let mut qnm_epoch_crossed = false;
            // A message with text that the operator typed as a turn: what the parts of
            // embraOS-QNM act on (experimental).
            let mut own_message = false;
            let qnm_counters_before = crate::qnm::current().map(|c| c.counters_snapshot());
            let enriched = if continuing {
                // Never sent: the model gets the cut call's messages.
                msg.content.clone()
            } else if let Some(job) = job {
                // A swarm turn: the block of the work, which carries what
                // the turn needs, and before it what this instance's memory
                // holds of the work's own text, as an operator's turn has
                // of its message, unless the operator switched that off
                // (`/swarm enrich off`). Nothing of it leaves the instance
                // but what the intelligence writes in a message.
                let recalled = match super::swarm::recall_key(job, &loaded_config) {
                    Some(key) => crate::knowledge::enrichment::retrieved_block(db.as_ref(), key, &session_name, &history, &loaded_config).await,
                    None => None,
                };
                super::swarm::with_recalled(recalled, &job.model_text)
            } else if let Some(ref del) = delete_exec {
                // Delete-flow reason turn: the brain-facing message is the
                // memorize prompt; the raw persisted content stays the
                // operator's reason (same swap contract as the briefing).
                build_delete_memorize_prompt(&del.name, &msg.content)
            } else if let Some(briefing) = pending_briefing {
                // What happened while the operator was away, when the
                // absence is known and anything happened in it.
                let away = match briefing.away_since {
                    Some(since) => {
                        let metas = session_mgr.read().await.list().await;
                        let digest = crate::sessions::away::gather(
                            db.as_ref(),
                            metas,
                            since,
                            chrono::Utc::now(),
                            &session_name,
                        )
                        .await;
                        crate::sessions::away::render(&digest, since, &loaded_config.timezone)
                    }
                    None => None,
                };
                crate::knowledge::enrichment::build_resumption_context(away.as_deref())
            } else if let Some(trigger) = pending_trigger {
                // A trigger turn: the fire, wrapped with what to do with it.
                crate::knowledge::enrichment::build_trigger_context(trigger.kind, &trigger.headline, &trigger.body)
            } else if msg.content.trim().is_empty() && !turn_images.is_empty() {
                // Image-only message: every provider path assumes a text
                // block exists (cache breakpoints, parts arrays), and the
                // enrichment gate would skip an empty message anyway.
                media::replay::IMAGE_ONLY_PLACEHOLDER.to_string()
            } else if msg.content.trim().is_empty() && !turn_files.is_empty() {
                // File-only message, for the same reasons.
                media::text::FILE_ONLY_PLACEHOLDER.to_string()
            } else {
                let (ctx_text, crossed) = crate::knowledge::enrichment::build_turn_context_with_qnm(
                    db.as_ref(),
                    &msg.content,
                    &session_name,
                    &history,
                    &loaded_config,
                )
                .await;
                qnm_epoch_crossed = crossed;
                own_message = true;
                ctx_text
            };

            // Build neutral-IR message history. Persistence is role+String
            // (+ optional attachment refs): text maps to `Block::Text`,
            // user-turn attachments reload from the MEDIA store under the
            // inline-replay ceiling (`media::replay`), and a turn that ran
            // tools reads back as its steps (`sessions::steps`). Thinking
            // signatures were never persisted so cross-turn replay is out
            // of scope.
            // Within a single turn, the loop pushes the assistant turn's
            // full content (including any ProviderOpaque thinking blocks)
            // verbatim between iterations — the API requires this.
            // The image budget is the turn's provider's: Gemini caps a
            // request at 20 MB, Anthropic at 32 MB.
            let mut api_messages: Vec<ApiMessage> = media::replay::history_to_api(
                &media_store,
                &history,
                media::history_image_bytes_for(provider_kind),
            )
            .await;
            if keeps_reasoning {
                media::replay::put_back_reasoning(&mut api_messages, &history);
            }
            // Attached files ride the model-facing text ahead of the
            // operator's words, inside the turn's one text block. They are
            // saved as their refs, and read again from them between the two
            // parts of what the turn was sent (`Message::sent`).
            let files_block = media::text::render_attached_files(&turn_files);
            // What happened since this session's last turn — fired
            // reminders, cron runs — ahead of the files and the words,
            // rendered once: the turn is read as it was sent at every later
            // turn (`Message::sent`), and the next one is told only what
            // came since. A briefing carries
            // <while_away> instead, and the delete flow carries nothing.
            // The turn before this one was cut by a failed model call: the
            // model is told so, and which of that turn's tool calls are on
            // record, ahead of everything else (`sessions::interrupted`).
            // A briefing and a trigger turn carry it too: it is said by the
            // first turn after the cut one, whichever that is. The delete
            // flow's turns carry nothing.
            let cut = if delete_exec.is_none() && !continuing {
                crate::sessions::interrupted::cut_of(&history)
            } else {
                None
            };
            // The session's watermark: where the events block starts, and
            // the earliest a call of the cut turn can have started (the
            // turn's own start, once its first call had completed).
            let (cutoff, unread) = if carries_events || cut.is_some() {
                match session_mgr.read().await.get_meta(&session_name).await {
                    Ok(meta) => (meta.map(|m| crate::sessions::events::cutoff(&m)), false),
                    Err(e) => {
                        warn!(target: "sessions", session = %session_name, "the session's record could not be read for the turn's events: {e}");
                        (None, true)
                    }
                }
            } else {
                (None, false)
            };
            let interrupted_block = match (cut, cutoff) {
                (Some(cut), Some(since)) => {
                    let cut_turn_index = (history.len() / 2).saturating_sub(1);
                    let found = crate::sessions::interrupted::gather(db.as_ref(), &session_name, cut_turn_index, since).await;
                    Some(crate::sessions::interrupted::render(cut, found.as_ref().map(|(calls, more)| (calls.as_slice(), *more))))
                }
                // Without the session's meta there is no telling whose the
                // calls on record are: the cut is said without them.
                (Some(cut), None) => Some(crate::sessions::interrupted::render(cut, None)),
                (None, _) => None,
            };
            let events_block = match cutoff {
                Some(since) if carries_events => {
                    let digest = crate::sessions::events::gather(db.as_ref(), since).await;
                    crate::sessions::events::render(&digest, since, &loaded_config.timezone)
                }
                // The next turn's block starts after this turn.
                None if carries_events && unread => Some(crate::sessions::events::not_known()),
                _ => None,
            };
            // What stands before the files, the files, and what stands after
            // them: the turn is saved with the two parts as it is sent
            // (`Message::sent`), and its files are read again from their
            // references, between them (`media::replay::model_text`).
            let mut before: Vec<String> = Vec::new();
            if let Some(interrupted) = interrupted_block {
                before.push(interrupted);
            }
            if let Some(events) = events_block {
                before.push(events);
            }
            let mut after: Vec<String> = Vec::new();
            // The operator's own turn on the leader, in the session of the
            // epoch it leads: where the epoch stands, and where the turns
            // before this session are (`Hub::leader_header`).
            if job.is_none()
                && swarm.seat().is_some_and(|seat| seat.session == session_name)
                && let Some(header) = swarm.leader_header()
            {
                after.push(header);
            }
            after.push(enriched);
            let sent = crate::brain::Sent { before: before.join("\n"), after: after.join("\n") };
            let model_text = media::replay::model_text(&sent.before, &files_block, &sent.after);
            // A continued turn sends the cut call's messages again, and no
            // message of its own.
            let sent = (!continuing).then_some(sent);
            api_messages.push(if turn_images.is_empty() {
                ApiMessage::user_text(&model_text)
            } else {
                // Images first, then the files and the (possibly enriched) text.
                ApiMessage::user_with_images(turn_images, &model_text)
            });
            // A turn the operator stopped before any text is persisted as
            // a marker. The model reads it as a note inside the operator's
            // next message, never as a reply of its own
            // (`sessions::model_view`).
            let mut api_messages = match resumed_messages {
                // `/continue`: the call that failed, as it was sent. What was
                // just assembled from the history is not used.
                Some(messages) => messages,
                None => crate::sessions::model_view::fold_stopped_turns(api_messages),
            };
            // Where this turn's own messages begin: every model call and
            // every tool answer pushed from here on is the turn's, and what
            // it is saved with when it ran tools (`sessions::steps`).
            let turn_begins = api_messages.len();
            // A swarm turn's text is held against the calls it may cite
            // before it leaves for the epoch (`swarm::cited`). What a call
            // id looks like is learned from the calls the session made:
            // the history shows them, but for a turn saved before a turn's
            // steps were kept, so the session's newest records stand in. A
            // session with none (a roll has just opened it) takes the
            // instance's newest of the last days: without a call to learn
            // from, no word is an id, and its first report would be held
            // against nothing.
            let mut made_earlier: Vec<String> = Vec::new();
            if job.is_some() {
                let read = crate::swarm::cited::RECORDS_READ;
                for body in [tool_calls::list_query_body(read, "", &session_name), tool_calls::lately_query_body(read, chrono::Utc::now())] {
                    let newest = db.query("tools.turn_trace", &body).await.unwrap_or_else(|e| {
                        warn!(session = %session_name, "the calls a swarm turn may cite could not be read, and its text is held against none of them: {e}");
                        Vec::new()
                    });
                    made_earlier = newest.iter().filter_map(|doc| doc.get("tool_use_id")?.as_str().map(str::to_string)).collect();
                    if !made_earlier.is_empty() {
                        break;
                    }
                }
            }

            // The turn goes on record before its first model call: the
            // operator's message, on the session's meta document
            // (`sessions::open_turn`). A turn's message and reply are
            // written when it ends, and a process that ends first (a reboot,
            // the power) left nothing: the record is what the next boot
            // writes into the session. A briefing saves nothing when it is
            // cut and leaves no record. An attached file's text is in the
            // record as it is in the saved turn: a file of a turn the next
            // boot saves reads back as the turn showed it, whatever stands at
            // its path then.
            let store = session_mgr.read().await.store();
            let saved_refs = media::text::refs_to_save(&turn_refs, &turn_files);
            let open_turn = if is_briefing {
                None
            } else {
                let message = Message::user_with_attachments(&msg.content, saved_refs.clone());
                store.open_turn(&session_name, &message, history.len()).await
            };
            // From here on a brain that ends in the middle of the turn a
            // reminder asked for finds it on record as cut. Without the
            // record it is settled when the turn is over (`notices`).
            if let Some(id) = of_reminder.filter(|_| open_turn.is_some()) {
                crate::tools::settle_reminder(db, id);
            }

            // Nothing before the model's answer ends the turn from here on:
            // the reason of a deletion is given.
            reason.taken = None;

            // Send thinking indicator. The turn shows itself from here on,
            // and ends with a `Done`.
            entered.shown_waiting = false;
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::Thinking(
                    ThinkingState { is_thinking: true, name: config_name.clone(), current_tool: String::new() }
                )),
            })).await;

            // Native tool-use loop driven by TurnOutcome. Cap default sized
            // for multi-file code-review traversals (Embra_Debug #80) — at
            // 10 the model regularly truncated mid-loop on real review
            // sessions. Operators can override per-install via `/iter-cap`
            // (persisted in SystemConfig). Clamp(1, 1000) is defense-in-
            // depth against hand-edited bogus values.
            let max_tool_iterations: usize = loaded_config
                .max_tool_iterations
                .unwrap_or(DEFAULT_MAX_TOOL_ITERATIONS)
                .clamp(1, 1000);
            // A continued turn goes on counting where the cut turn stood.
            let mut tool_iter: usize = resumed_iter;
            // The earliest moment of this turn, its tool calls' among them: a
            // clock that is set back on the way gives a call an earlier time
            // than the turn's start, and the turn after a cut one looks for
            // the cut one's calls from the moment kept here
            // (`sessions::interrupted`).
            let mut earliest = turn_started;
            // Assigned from the first response below, before any read.
            // The text of the LAST iteration only, and kept apart from the
            // accumulator below on purpose: the operator-stop `Done` frame,
            // the Gemini telemetry and `delete_flow_verdict` read it, and a
            // `[SESSION_DELETE_READY]` the model wrote in an earlier
            // iteration must never delete a session.
            let mut last_response_text: String;
            // The model's own text of this turn, taken at the moment the OS
            // wrote the turn's last words itself (a silent end, said to the
            // consoles in the OS's words): a swarm turn's answer is the
            // intelligence's, and never those words.
            let mut the_models_own: Option<String> = None;
            // How the summary ended that the model is asked for at the tool
            // iteration cap, and the provider's word for it: that call is
            // the turn's last, and nothing was cut ([`ended_as`]).
            let mut summary: Option<(TurnOutcome, Option<String>)> = None;
            // Transcript accumulator — every iteration's operator-visible
            // text, not just the last (multi-tool turns previously
            // persisted only the final segment; narration the operator
            // watched live never reached history).
            let mut persisted_segments = TranscriptSegments::default();
            // What each model call of the turn reasoned, in order: stored
            // beside the turn's text for a model that keeps the reasoning of
            // earlier turns (`keeps_reasoning`), and dropped otherwise. Never
            // part of the transcript's text.
            let mut reasoning_segments = TranscriptSegments::default();
            // Text the operator saw stream in as tokens that no `Done` closed:
            // the partial of a stop that cut the stream, or a synthetic token
            // (the silent-end diagnostic, the cap fallbacks). The turn's
            // closing `Done` carries it, so the clients turn their live line
            // into a row. `None` after every `Complete`, whose `Done` already
            // went out — that text is never sent twice. Assigned from the
            // first response below, like `last_response_text`.
            let mut undelivered: Option<String>;
            // Embra_Debug #70: collect tool names dispatched across the
            // full user-turn loop (deduped, first-seen order). Used to
            // synthesize a placeholder when the assistant's last
            // iteration has no Text blocks — `(no response)` is the
            // historical fallback and is misleading when real work fired.
            let mut tool_names_in_turn: Vec<String> = Vec::new();
            // Images the turn's tools produced/viewed — persisted on the
            // assistant message for transcript + history-replay display
            // (never replayed to the model: assistant turns can't carry
            // image blocks).
            let mut turn_assistant_refs: Vec<crate::brain::AttachmentRef> = Vec::new();

            // Per-request turn trace. Interior mutability via Arc<Mutex>
            // avoids &mut propagation through the `fn` ToolDescriptor
            // handler signature. `turn_index` is the *logical* turn number
            // (history is per-role-message; one user + one assistant = one
            // turn, so `len() / 2` names the turn the model is now starting).
            // The `turn_trace` tool's read path computes `target = ctx.turn_index
            // - back` and matches `back=1` to the immediately prior turn's
            // persisted entries — that arithmetic only holds under logical
            // (not message-count) units.
            let trace_handle: embra_tools_core::TurnTraceHandle =
                embra_tools_core::new_turn_trace_handle();
            let turn_index: usize = history.len() / 2;

            let request_options = LlmRequestOptions {
                include_reasoning: loaded_config.show_reasoning(),
            };
            // Every model call of the turn goes through `call`, and comes
            // back as a turn whatever happened: the provider's, a stop's, or
            // a failed call's (`CallFailed`). Nothing below leaves this
            // function before the turn is closed and saved.
            let call = ModelCall {
                provider: provider.as_ref(),
                system: &system_bundle,
                tools: &tool_manifest,
                options: request_options,
                tx,
                config_name: &config_name,
            };
            let mut current_turn = call.run(&api_messages, &mut stop_check).await;
            // A first call that failed showed the model nothing: what
            // happened since the last turn is shown again next time.
            let first_call_completed = !is_cut(&current_turn);
            // Track text from the most recent turn for persistence fallback.
            last_response_text = turn_text(&current_turn);
            persisted_segments.push(&last_response_text);
            reasoning_segments.push(&turn_reasoning(&current_turn));
            undelivered = undelivered_after(&current_turn);
            // A cut turn's partial is not part of the conversation: the
            // messages stay the request as it was sent.
            if !is_cut(&current_turn) {
                api_messages.push(ApiMessage::assistant_blocks(current_turn.content.clone()));
            }
            // The turn goes on (tools, or a resumed pause): its record takes
            // the reply so far. A turn that ends here is saved next.
            if let Some(id) = open_turn.as_deref().filter(|_| goes_on(&current_turn)) {
                store.progress_open_turn(&session_name, id, &persisted_segments.joined()).await;
            }

            loop {
                // Operator stop observed between round-trips (after a
                // collect, or re-entering via `continue` after tool
                // dispatches): override the outcome so the terminal arm
                // runs and no further provider request is made.
                if stop_check.stopped()
                    && !matches!(
                        current_turn.outcome,
                        TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop)
                    )
                {
                    current_turn.outcome = TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop);
                }
                match current_turn.outcome {
                    TurnOutcome::EndTurn
                    | TurnOutcome::MaxTokens
                    | TurnOutcome::EarlyStop(_) => {
                        // #32 defense: detect empty-text terminal turns
                        // after side-effectful work and emit a diagnostic
                        // token so the user/model don't desync. The model
                        // legitimately ends turn silently on pure-read
                        // flows, so the guard requires at least one
                        // side-effectful success.
                        let ended_by_the_model = !matches!(
                            current_turn.outcome,
                            TurnOutcome::EarlyStop(
                                EarlyStopReason::CallFailed | EarlyStopReason::StreamEnded | EarlyStopReason::ReasoningSpilled | EarlyStopReason::OperatorStop
                            )
                        );
                        if ended_by_the_model && !current_turn.has_text() && !current_turn.has_tool_call() {
                            let side_effectful_count = trace_handle
                                .lock()
                                .map(|g| {
                                    g.iter()
                                        .filter(|e| !e.is_error)
                                        .filter(|e| {
                                            tools::registry::REGISTRY
                                                .get(e.tool_name.as_str())
                                                .map(|d| d.is_side_effectful)
                                                .unwrap_or(false)
                                        })
                                        .count()
                                })
                                .unwrap_or(0);
                            if side_effectful_count > 0 {
                                let diagnostic = format!(
                                    "(model ended turn silently after {} side-effectful tool call{}; see `turn_trace` for details)",
                                    side_effectful_count,
                                    if side_effectful_count == 1 { "" } else { "s" },
                                );
                                let _ = tx
                                    .send(Ok(ConversationResponse {
                                        response_type: Some(
                                            conversation_response::ResponseType::Token(
                                                StreamToken {
                                                    text: diagnostic.clone(),
                                                },
                                            ),
                                        ),
                                    }))
                                    .await;
                                undelivered = Some(diagnostic.clone());
                                the_models_own = Some(persisted_segments.joined());
                                last_response_text = diagnostic;
                                persisted_segments.push(&last_response_text);
                                warn!(
                                    target: "dispatch",
                                    session = %session_name,
                                    side_effectful_count,
                                    "empty-text terminal turn after side-effectful tools"
                                );
                            }
                        }
                        break;
                    }

                    TurnOutcome::Pause => {
                        warn!(
                            target: "dispatch",
                            session = %session_name,
                            "stop_reason=pause_turn; resuming conversation"
                        );
                        current_turn = call.run(&api_messages, &mut stop_check).await;
                        if is_cut(&current_turn) {
                            error!(
                                target: "dispatch",
                                session = %session_name,
                                "Brain pause-resume failed"
                            );
                        }
                        last_response_text = turn_text(&current_turn);
                        persisted_segments.push(&last_response_text);
                        reasoning_segments.push(&turn_reasoning(&current_turn));
                        undelivered = undelivered_after(&current_turn);
                        if !is_cut(&current_turn) {
                            api_messages.push(ApiMessage::assistant_blocks(
                                current_turn.content.clone(),
                            ));
                        }
                        if let Some(id) = open_turn.as_deref().filter(|_| goes_on(&current_turn)) {
                            store.progress_open_turn(&session_name, id, &persisted_segments.joined()).await;
                        }
                        continue;
                    }

                    TurnOutcome::ToolUse => {
                        if tool_iter >= max_tool_iterations {
                            // Embra_Debug #80: graceful cap termination.
                            // Silent break here used to leave undispatched
                            // ToolCall blocks dangling in `api_messages` and
                            // gave the model no chance to wrap up — the UI
                            // surfaced `(no response)` or the tool-name
                            // placeholder. Now we (1) surface a Warning
                            // frame, (2) synthesize is_error=true ToolResults
                            // for every undispatched call so the next request
                            // is wire-valid, (3) make one final stream_turn
                            // letting the model summarize, then break
                            // unconditionally regardless of outcome.
                            warn!(
                                target: "dispatch",
                                session = %session_name,
                                "tool iteration cap hit ({max_tool_iterations})"
                            );
                            let _ = tx
                                .send(Ok(ConversationResponse {
                                    response_type: Some(
                                        conversation_response::ResponseType::System(
                                            SystemMessage {
                                                content: format!(
                                                    "Tool iteration cap of {max_tool_iterations} reached — asking the model to summarize and stop."
                                                ),
                                                msg_type: SystemMessageType::Warning as i32,
                                            },
                                        ),
                                    ),
                                }))
                                .await;
                            let cap_msg = format!(
                                "System: tool iteration cap of {max_tool_iterations} reached. \
                                 No further tool calls will be dispatched in this turn. \
                                 Summarize your findings to the user now, or ask the operator for guidance."
                            );
                            let synthetic =
                                synthesize_cap_results(&current_turn.content, &cap_msg);
                            if !synthetic.is_empty() {
                                api_messages
                                    .push(ApiMessage::user_tool_results(synthetic));
                            }
                            let final_turn = call.run(&api_messages, &mut stop_check).await;
                            if is_cut(&final_turn) {
                                // The summary call failed: the turn is cut
                                // here, like a cut at any other call. The
                                // messages stay the request as it was sent,
                                // the cap's answers to the model included.
                                warn!(
                                    target: "dispatch",
                                    session = %session_name,
                                    "final summary call failed after iteration cap"
                                );
                                current_turn = final_turn;
                                last_response_text = turn_text(&current_turn);
                                persisted_segments.push(&last_response_text);
                                undelivered = undelivered_after(&current_turn);
                                break;
                            }
                            let final_text = turn_text(&final_turn);
                            summary = Some((final_turn.outcome, final_turn.stop_details.as_ref().and_then(|details| details.category.clone())));
                            // The summary is the turn's reply, and its end
                            // the turn's: refused, blocked or at its length
                            // it is said and saved as what it is. One that
                            // ended, or that asks for tools again, leaves the
                            // turn ended at the cap.
                            if matches!(final_turn.outcome, TurnOutcome::MaxTokens | TurnOutcome::EarlyStop(_)) {
                                current_turn.outcome = final_turn.outcome;
                                current_turn.stop_details = final_turn.stop_details.clone();
                            }
                            let stopped_in_stream = final_turn.outcome
                                == TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop);
                            reasoning_segments.push(&turn_reasoning(&final_turn));
                            api_messages.push(ApiMessage::assistant_blocks(final_turn.content));
                            persisted_segments.push(&final_text);
                            if !final_text.is_empty() {
                                undelivered = stopped_in_stream.then(|| final_text.clone());
                                last_response_text = final_text;
                            } else if !stopped_in_stream {
                                // Model produced no text on the final
                                // summary turn (another ToolUse, or pure
                                // thinking). Stream a synthetic token so the
                                // UI doesn't go silent after the Warning
                                // frame. A stop says what happened itself.
                                let fallback = format!(
                                    "(tool iteration cap of {max_tool_iterations} reached; model did not produce a final summary)"
                                );
                                let _ = tx
                                    .send(Ok(ConversationResponse {
                                        response_type: Some(
                                            conversation_response::ResponseType::Token(
                                                StreamToken {
                                                    text: fallback.clone(),
                                                },
                                            ),
                                        ),
                                    }))
                                    .await;
                                the_models_own = Some(persisted_segments.joined());
                                persisted_segments.push(&fallback);
                                undelivered = Some(fallback.clone());
                                last_response_text = fallback;
                            }
                            break;
                        }
                        tool_iter += 1;

                        // A message the intelligence sends in a swarm turn
                        // is held against the calls the turn may cite: they
                        // are counted here, before the round's tools run.
                        if job.is_some() && current_turn.content.iter().any(|block| matches!(block, Block::ToolCall { name, .. } if name == "swarm_send")) {
                            let (before, own) = api_messages.split_at(turn_begins.min(api_messages.len()));
                            swarm.turn_cites(crate::swarm::cited::Calls::of(before, own, &made_earlier, &swarm.made_up()));
                        }

                        let mut result_blocks: Vec<Block> = Vec::new();
                        // The writes of this batch's trace documents, which
                        // run beside the tools and are waited for before
                        // the next model call (below).
                        let mut trace_writes: Vec<tokio::task::JoinHandle<()>> = Vec::new();
                        for block in &current_turn.content {
                            let Block::ToolCall { id, name, args, .. } = block else {
                                continue;
                            };
                            // Operator stop: skip the remaining dispatches.
                            // Safe to leave tool_use blocks unanswered —
                            // the stop path below never sends a
                            // continuation request, and persistence is
                            // text-only.
                            if stop_check.stopped() {
                                break;
                            }
                            // Embra_Debug #70: dedupe-first-seen tool
                            // name accumulator for the (no response)
                            // placeholder. Pushed before dispatch so a
                            // failing tool still appears in the
                            // transcript signal.
                            if !tool_names_in_turn.iter().any(|n| n == name) {
                                tool_names_in_turn.push(name.clone());
                            }
                            let seq = tool_calls::next_seq();
                            let started = std::time::Instant::now();
                            let started_at = chrono::Utc::now();
                            earliest = earliest.min(started_at);
                            let started_at_rfc = started_at.to_rfc3339();
                            info!(
                                target: "dispatch",
                                session = %session_name,
                                tool = %name,
                                tool_use_id = %id,
                                "dispatch:start"
                            );
                            let ctx = tools::registry::DispatchContext {
                                db,
                                config: &loaded_config,
                                session_name: &session_name,
                                config_tz: &loaded_config.timezone,
                                trace: &trace_handle,
                                turn_index,
                                // The memorize turn of a guided delete: what
                                // it saves comes from the session it deletes.
                                deleting_session: delete_exec.as_ref().map(|d| d.name.as_str()),
                                swarm_turn: job.map(|job| job.policy),
                                swarm: Some(swarm.as_ref()),
                            };
                            // Operator-facing tool-execution indicator — rides
                            // on the existing Thinking signal via `current_tool`.
                            // Cleared after dispatch regardless of outcome so
                            // the indicator never lingers on a finished tool.
                            let _ = tx.send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::Thinking(
                                    ThinkingState {
                                        is_thinking: true,
                                        name: loaded_config.name.clone(),
                                        current_tool: name.to_string(),
                                    }
                                )),
                            })).await;
                            // Mid-tool operator stop: abandon the dispatch
                            // future (drops it — same subprocess-leak
                            // caveat as the 600s timeout) and skip out.
                            // `input_json` is the input as every record
                            // carries it: credential headers masked, a
                            // stored secret by its kind (`input_for_record`).
                            let (outcome, input_json) = tokio::select! {
                                dispatched = tools::registry::dispatch_recorded(
                                    name,
                                    args.clone(),
                                    ctx,
                                ) => dispatched,
                                _ = stop_check.triggered() => {
                                    info!(
                                        target: "dispatch",
                                        session = %session_name,
                                        tool = %name,
                                        "dispatch abandoned by operator stop"
                                    );
                                    // The call's record, for the Tools tab
                                    // and `turn_trace`: a stopped call used
                                    // to leave no trace at all.
                                    let elapsed_ms = started.elapsed().as_millis() as u64;
                                    let input_json = tool_calls::input_for_record(
                                        args,
                                        &crate::secrets::collect(Some(&loaded_config)),
                                    );
                                    if tool_calls::has_watchers() {
                                        tool_calls::emit(tool_calls::stopped_record(tool_calls::Call {
                                            seq,
                                            tool_use_id: id,
                                            name,
                                            session: &session_name,
                                            job_id: "",
                                            started_at,
                                            elapsed_ms,
                                            is_error: true,
                                            input_json: &input_json,
                                            result: tool_calls::STOPPED_RESULT,
                                        }));
                                    }
                                    let stopped_doc = serde_json::json!({
                                        "session": session_name.to_string(),
                                        "turn_index": turn_index,
                                        "seq": seq,
                                        "tool_use_id": id.clone(),
                                        "tool_name": name.clone(),
                                        "input_preview": preview_str(&input_json, TURN_TRACE_PREVIEW_MAX),
                                        "started_at": started_at_rfc.clone(),
                                        "elapsed_ms": elapsed_ms,
                                        "is_error": true,
                                        "stopped": true,
                                        "result_preview": tool_calls::STOPPED_RESULT,
                                    });
                                    let db_clone = db.clone();
                                    trace_writes.push(tokio::spawn(async move {
                                        let _ = db_clone.write("tools.turn_trace", &stopped_doc).await;
                                    }));
                                    break;
                                }
                            };
                            let _ = tx.send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::Thinking(
                                    ThinkingState {
                                        is_thinking: true,
                                        name: loaded_config.name.clone(),
                                        current_tool: String::new(),
                                    }
                                )),
                            })).await;
                            let elapsed_ms = started.elapsed().as_millis() as u64;
                            let (content, tool_images, tool_media_refs, tool_files, is_error) = match outcome {
                                Ok(out) => (out.text, out.images, out.media_refs, out.files, false),
                                Err(err) => {
                                    let msg = match err {
                                        embra_tools_core::DispatchError::Unknown(n) => format!(
                                            "Unknown tool: '{}'. Check the tool manifest for the correct name.",
                                            n
                                        ),
                                        embra_tools_core::DispatchError::BadInput { tool, source } => format!(
                                            "Input schema mismatch for '{}': {}",
                                            tool, source
                                        ),
                                        embra_tools_core::DispatchError::Handler(msg) => msg,
                                        embra_tools_core::DispatchError::Timeout { tool, limit_secs } => format!(
                                            "Tool '{}' exceeded the {}s global execution timeout. \
                                             The command may still be running on the remote/host but \
                                             its result will not be visible to you. Consider breaking \
                                             the work into smaller chunks or backgrounding it.",
                                            tool, limit_secs
                                        ),
                                    };
                                    // Every dispatch error is answered as a
                                    // tool result with `is_error`, a timeout
                                    // included: a tool call left without a
                                    // result is a 400 on the next request.
                                    (msg, Vec::new(), Vec::new(), Vec::new(), true)
                                }
                            };
                            // `bytes` is what the model receives: the text
                            // after the dispatcher's cap. A continuation
                            // that overflows the context names its
                            // results below; this line is the per-call
                            // record (Embra#13, finding 3).
                            info!(
                                target: "dispatch",
                                session = %session_name,
                                tool = %name,
                                tool_use_id = %id,
                                elapsed_ms,
                                is_error,
                                bytes = content.len(),
                                images = tool_images.len(),
                                "dispatch:end"
                            );

                            // Record in the in-memory turn trace and persist
                            // asynchronously to tools.turn_trace so cross-turn
                            // introspection is available to the model.
                            let input_preview = preview_str(&input_json, TURN_TRACE_PREVIEW_MAX);
                            let result_preview = preview_str(&content, TURN_TRACE_PREVIEW_MAX);
                            let entry = embra_tools_core::TraceEntry {
                                tool_name: name.clone(),
                                tool_use_id: id.clone(),
                                input_preview: input_preview.clone(),
                                started_at: started_at_rfc.clone(),
                                elapsed_ms,
                                is_error,
                                result_preview: result_preview.clone(),
                            };
                            if let Ok(mut guard) = trace_handle.lock() {
                                guard.push_back(entry);
                            }
                            let persist_doc = serde_json::json!({
                                "session": session_name.to_string(),
                                "turn_index": turn_index,
                                "seq": seq,
                                "tool_use_id": id.clone(),
                                "tool_name": name.clone(),
                                "input_preview": input_preview,
                                "started_at": started_at_rfc,
                                "elapsed_ms": elapsed_ms,
                                "is_error": is_error,
                                "result_preview": result_preview,
                            });
                            let db_clone = db.clone();
                            trace_writes.push(tokio::spawn(async move {
                                let _ = db_clone.write("tools.turn_trace", &persist_doc).await;
                            }));

                            // The live record for the Tools tab
                            // (`tool_calls`); the cuts and copies run only
                            // with a watcher.
                            if tool_calls::has_watchers() {
                                tool_calls::emit(tool_calls::record(tool_calls::Call {
                                    seq,
                                    tool_use_id: id,
                                    name,
                                    session: &session_name,
                                    job_id: "",
                                    started_at,
                                    elapsed_ms,
                                    is_error,
                                    input_json: &input_json,
                                    result: &content,
                                }));
                            }

                            let _ = tx.send(Ok(ConversationResponse {
                                response_type: Some(conversation_response::ResponseType::Tool(
                                    ToolExecution {
                                        tool_use_id: id.clone(),
                                        tool_name: name.clone(),
                                        input_json,
                                        result: content.clone(),
                                        is_error,
                                        seq,
                                    }
                                )),
                            })).await;

                            // set_name persisted a new display name — re-emit
                            // an Operational ModeChange so the console prefix
                            // and status bar refresh mid-turn. Tools carry no
                            // tx; this is the loop-side companion, mirroring
                            // the /model handler's refresh recipe. Reload
                            // fresh: `loaded_config` still holds the old name.
                            if name == "set_name"
                                && !is_error
                                && let Ok(fresh) = config::load_config(db).await
                            {
                                let model_display =
                                    display_model_for(&fresh.api_provider, &fresh);
                                let _ = tx.send(Ok(ConversationResponse {
                                    response_type: Some(
                                        conversation_response::ResponseType::ModeChange(
                                            ModeTransition {
                                                from_mode: OperatingMode::Operational as i32,
                                                to_mode: OperatingMode::Operational as i32,
                                                message: operational_status_line(&fresh.name, &session_name, &fresh.timezone, &model_display),
                                            },
                                        ),
                                    ),
                                })).await;
                            }

                            // Operator-facing frames for images the tool put
                            // in the MEDIA store (tools carry no tx — this is
                            // the loop-side companion, like set_name's
                            // ModeChange). Emitted after the ToolExecution
                            // frame so clients render the card under it.
                            let announce = tool_images
                                .iter()
                                .filter_map(|img| img.media_ref.as_ref())
                                .chain(tool_media_refs.iter());
                            for m in announce {
                                let _ = tx.send(Ok(ConversationResponse {
                                    response_type: Some(conversation_response::ResponseType::Media(
                                        media::media_ref_from_tool(m, id),
                                    )),
                                })).await;
                                turn_assistant_refs.push(media::attachment_ref_from_tool(m));
                            }
                            // The same for files the tool offered for
                            // download (`file_offer`): a card for the
                            // operator, a ref on the assistant turn so the
                            // offer replays on attach.
                            for f in &tool_files {
                                let _ = tx.send(Ok(ConversationResponse {
                                    response_type: Some(conversation_response::ResponseType::File(
                                        media::offer::file_ref_from_tool(f, id),
                                    )),
                                })).await;
                                turn_assistant_refs.push(media::offer::attachment_ref_from_tool(f));
                            }
                            // Images ride the structured ToolResult (never the
                            // text — the byte cap would cut base64 silently);
                            // each provider's conv places them on its wire.
                            result_blocks.push(Block::ToolResult {
                                call_id: id.clone(),
                                content,
                                is_error,
                                images: media::tool_images_to_ir(tool_images),
                            });
                        }

                        // What this batch's tools did is on record before
                        // the model is asked again, and on the disk: the
                        // next call can take minutes on a local model, and a
                        // turn that the power cuts in that time tells the
                        // one after it which tool calls had finished
                        // (`sessions::interrupted`). A briefing leaves no
                        // record and is not waited on.
                        for write in trace_writes {
                            let _ = write.await;
                        }
                        if open_turn.is_some() {
                            crate::durable::sync_data().await;
                        }

                        // Operator stop during the dispatch pass (mid-tool
                        // select or the per-tool skip): re-enter the loop
                        // top, which overrides the outcome to OperatorStop
                        // and breaks through the terminal arm — the
                        // continuation request below must NOT be sent.
                        if stop_check.stopped() {
                            continue;
                        }

                        if result_blocks.is_empty() {
                            // outcome claimed ToolUse but no ToolCall blocks
                            // were present — treat as a terminal state and exit.
                            break;
                        }

                        api_messages.push(ApiMessage::user_tool_results(result_blocks));
                        let next = call.run(&api_messages, &mut stop_check).await;
                        if is_cut(&next) {
                            // The request was refused or lost, or its stream
                            // ended without a result (LM Studio answers a
                            // prompt over its context length inside the
                            // stream). A prompt too long for the model is the
                            // usual cause: the results that were just
                            // appended are named with their sizes, so the
                            // culprit is in the log (Embra#13). The operator
                            // was shown the error where it happened.
                            let sizes = tool_result_sizes(
                                &current_turn.content,
                                api_messages.last().map(ApiMessage::content).unwrap_or(&[]),
                            );
                            error!(
                                target: "dispatch",
                                session = %session_name,
                                "Brain continuation failed (iter {tool_iter}; tool results this iteration: {sizes})"
                            );
                        }
                        current_turn = next;
                        last_response_text = turn_text(&current_turn);
                        persisted_segments.push(&last_response_text);
                        reasoning_segments.push(&turn_reasoning(&current_turn));
                        undelivered = undelivered_after(&current_turn);
                        if !is_cut(&current_turn) {
                            api_messages.push(ApiMessage::assistant_blocks(
                                current_turn.content.clone(),
                            ));
                        }
                        if let Some(id) = open_turn.as_deref().filter(|_| goes_on(&current_turn)) {
                            store.progress_open_turn(&session_name, id, &persisted_segments.joined()).await;
                        }
                    }
                }
            }

            // A stop that landed on a path that `break`s past the loop top
            // (the iteration cap's final call) is still a stop: the same
            // override the loop top applies, so the notice and the
            // persisted marker say so.
            if stop_check.stopped() {
                current_turn.outcome = TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop);
            }
            // Surface refusal / truncation terminal outcomes as operator-
            // facing frames — a refusal must never end a turn silently (and
            // is never silently retried on a fallback model; rationale in
            // `terminal_outcome_notice`). Single post-loop site so every
            // exit path from the tool loop is covered; normal outcomes and
            // the stale-turn abort paths (`ToolUse`/`Pause`) yield no frame.
            let cut = is_cut(&current_turn);
            // A cut turn is kept for `/continue`: the call that failed, as
            // it was sent, with the tool results and the model's earlier
            // steps that no history keeps. After the stop's override above,
            // so a stop wins. Not a briefing (it saves nothing, and the next
            // attach makes another), not a turn of the delete flow, whose
            // state is spent, and not a swarm turn, which its runner runs
            // once more.
            let kept_for_continue = cut && !is_briefing && delete_exec.is_none() && deletion_asks.is_none() && job.is_none();
            if kept_for_continue {
                session_mgr.write().await.keep_cut_turn(crate::sessions::CutTurn {
                    session: session_name.clone(),
                    messages: std::mem::take(&mut api_messages),
                    system: system_bundle.text.clone(),
                    provider: loaded_config.api_provider.clone(),
                    model: display_model_for(&loaded_config.api_provider, &loaded_config),
                    tool_iter,
                    turn_started,
                });
            }
            // A cut briefing saves nothing, and its notice says so.
            let notice = if cut && is_briefing {
                Some((
                    SystemMessageType::Warning,
                    format!(
                        "The session briefing was cut {}. Nothing was saved; your next message starts a turn as usual.",
                        how_cut(current_turn.outcome)
                    ),
                ))
            } else if kept_for_continue {
                Some((SystemMessageType::Warning, format!("{} {CONTINUE_HINT}", cut_notice(current_turn.outcome))))
            } else if let Some(said) = job.and_then(|job| super::swarm::end_notice(job, current_turn.outcome, provider_kind)) {
                // A swarm turn's own words where the operator's would name
                // what a console cannot do for it.
                Some((SystemMessageType::Warning, said))
            } else {
                terminal_outcome_notice(current_turn.outcome, current_turn.stop_details.as_ref(), provider_kind)
            };
            if current_turn.outcome == TurnOutcome::EarlyStop(EarlyStopReason::Refusal) {
                warn!(
                    target: "dispatch",
                    session = %session_name,
                    category = current_turn
                        .stop_details
                        .as_ref()
                        .and_then(|d| d.category.as_deref())
                        .unwrap_or("unspecified"),
                    "turn ended with provider refusal"
                );
            }
            // The turn closes with one `Done` first — the text the operator
            // saw stream in without its `Done`, or an empty one after a stop
            // or a failed call so the clients end their live state — and
            // the notice after it, under the text it talks about. Text that
            // a `Complete` already closed is never sent again: both clients
            // add a row per non-empty `Done`. `closing_frames` decides.
            let stopped =
                current_turn.outcome == TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop);
            // A failed call sent no `Done` and is owed one. A stream that
            // ended came back as a `Complete`, whose `Done` is out.
            let owed_a_done = current_turn.outcome == TurnOutcome::EarlyStop(EarlyStopReason::CallFailed);
            for frame in closing_frames(stopped, owed_a_done, undelivered.take(), notice) {
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(frame),
                    }))
                    .await;
            }

            // Per-turn telemetry — surfaces the customtools-needed
            // pattern (spec D8). Operators can grep journalctl for
            // turns where Gemini emitted text but zero tool calls
            // and consider swapping to gemini-3.1-pro-preview-customtools.
            if provider_kind == ProviderKind::Gemini {
                let tool_call_count = trace_handle
                    .lock()
                    .map(|g| g.len())
                    .unwrap_or(0);
                info!(
                    target: "gemini::diag",
                    session = %session_name,
                    text_chars = last_response_text.len(),
                    tool_calls = tool_call_count,
                    iters = tool_iter,
                    "gemini turn complete"
                );
            }

            drop(in_turn_guard);

            // Save conversation to session history.
            //
            // Persistence uses the Message { role, content } shape, with the
            // fields added since: the operator's message as the consoles read
            // it, with what the model was sent in its place (`Message::sent`:
            // the context around the words, a wrapper, a swarm turn's block),
            // which every later turn reads it as; the concatenated text of
            // the reply, which every reader but the model reads; and, for a
            // turn that ran tools, its steps as they were sent
            // (`Message::steps`), which the model reads it as. A provider's
            // own state of a call (a thinking block, a signature) is not
            // persisted.
            if cut && is_briefing {
                info!(
                    target: "sessions",
                    session = %session_name,
                    "the resume briefing was cut by a failed model call; nothing was saved"
                );
            } else {
                let final_text = final_assistant_text(
                    &persisted_segments.joined(),
                    &tool_names_in_turn,
                    current_turn.outcome,
                );
                // One write for the turn (#59): the operator's message and
                // the reply land together or not at all, and the events
                // watermark rides the meta write that follows the history
                // write, so what happened during the turn is shown next
                // time only once the turn is on record. A turn whose first
                // call failed showed the model nothing of it: the watermark
                // stays, and the next turn carries the same events.
                // A turn that ran tools is saved with its steps, as its
                // requests carried them: each model call, each tool answer,
                // each call's reasoning with it for a model that is sent
                // reasoning back. Only a turn that ran to its end: one the
                // operator stopped or a failed call cut is saved as its
                // text and its marker, as before, and tells the next turn
                // of its tool calls in the note it carries
                // (`sessions::interrupted`). The last call's text, where
                // the model wrote none, is what the OS said in its place,
                // or the names of the tools.
                let steps = ran_to_its_end(&current_turn)
                    .then(|| api_messages.get(turn_begins..))
                    .flatten()
                    .and_then(|own| {
                        let closing = if the_models_own.is_some() { last_response_text.clone() } else { render_tool_only_placeholder(&tool_names_in_turn) };
                        // A call's arguments as every record of a call
                        // carries them: no credential the model passed and
                        // no stored secret is saved with the turn.
                        let secrets = crate::secrets::collect(Some(&loaded_config));
                        crate::sessions::steps::of_turn(own, keeps_reasoning, &closing, &|args| crate::tool_calls::arguments_for_record(args, &secrets))
                    });
                let turn = [
                    Message::user_with_attachments(&msg.content, saved_refs.clone()).with_sent(sent.clone()),
                    Message::assistant_with_attachments(&final_text, turn_assistant_refs.clone())
                        .with_reasoning(kept_reasoning(keeps_reasoning, &current_turn, &reasoning_segments))
                        .with_steps(steps),
                ];
                // A swarm turn was shown no events, and moves no watermark:
                // the operator's next turn in this session carries them.
                let events_seen_at = if job.is_some() { None } else { first_call_completed.then_some(earliest) };
                // The meta write that follows the history write removes the
                // turn's record. Where that write fails the turn is both, and
                // the next turn's save removes the record.
                // The same write keeps the last request the turn's model
                // read in it, which the next one's window is measured by.
                let leads = leading_model_id(&loaded_config);
                let led_by = leads.as_deref().map(|model| (model, run_began));
                // On the store's own handle: the manager's lock is not held
                // over the write and DATA's sync, which every other console
                // would wait for.
                match store.append_turn(&session_name, &turn, events_seen_at, open_turn.as_deref(), led_by).await {
                    // The consoles shown the turn hold the history with it
                    // now: a page that reconnects later is replayed only
                    // the rows past this count (`send_history_length`).
                    Ok(len) => {
                        on_the_hub.saved();
                        // What the block of a swarm turn showed is in the
                        // model's view from now on: the next block shows
                        // the frame whole only where it moved, and lists
                        // what no block listed (`Hub::note_shown`).
                        if let Some(shows) = job.and_then(|job| job.shows.as_ref()).filter(|shows| shows.session == session_name) {
                            swarm.note_shown(shows);
                        }
                        send_history_length(tx, &session_name, len).await;
                        if let (Some(before), Some(after)) = (
                            qnm_counters_before,
                            crate::qnm::current().map(|c| c.counters_snapshot()),
                        ) {
                            let d_proceed =
                                after.preflight_proceed.saturating_sub(before.preflight_proceed);
                            let d_unadmitted = after
                                .preflight_unadmitted_observe
                                .saturating_sub(before.preflight_unadmitted_observe);
                            let d_escalate =
                                after.preflight_escalate.saturating_sub(before.preflight_escalate);
                            let d_hold = after
                                .preflight_hard_hold
                                .saturating_sub(before.preflight_hard_hold);
                            let d_prefer = after
                                .preflight_prefer_alternative
                                .saturating_sub(before.preflight_prefer_alternative);
                            let d_unavail = after
                                .preflight_unavailable
                                .saturating_sub(before.preflight_unavailable);
                            if d_proceed + d_unadmitted + d_escalate + d_hold + d_prefer + d_unavail
                                > 0
                            {
                                info!(
                                    target: "qnm::preflight",
                                    session = %session_name,
                                    proceed = d_proceed,
                                    unadmitted_observe = d_unadmitted,
                                    escalate = d_escalate,
                                    hard_hold = d_hold,
                                    prefer_alternative = d_prefer,
                                    unavailable = d_unavail,
                                    "QNM turn pre-flight summary"
                                );
                            }
                        }
                        // The upkeep of memories (embraOS-QNM, experimental): only
                        // where the operator switched it on and a learned model is in
                        // use, which is what `epoch_closed` and the frame's own word
                        // (`build_turn_context_with_qnm`) go by.
                        // What the service said of a stretch's end is taken in every turn,
                        // so that it is not kept for a later one, and acted on behind a turn
                        // on the operator's own message alone (`upkeep_runs_behind`).
                        let closed = crate::qnm::epoch_closed();
                        if upkeep_runs_behind(own_message, ran_to_its_end(&current_turn), qnm_epoch_crossed || closed) {
                            crate::qnm::spawn_quiescent_epoch_hygiene(
                                db.clone(),
                                session_name.clone(),
                                loaded_config.clone(),
                            );
                        }
                    }
                    Err(crate::sessions::SessionError::LegacyReadOnly(sess)) => {
                        if let Some(id) = open_turn.as_deref() {
                            store.close_open_turn(&session_name, id).await;
                        }
                        warn!(
                            target: "sessions",
                            session = %sess,
                            "legacy session rejected append; surfacing to client"
                        );
                        let _ = tx.send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(
                                SystemMessage {
                                    content: format!(
                                        "Session '{}' is legacy (pre-native-tools) and is read-only. Create a new session to continue.",
                                        sess
                                    ),
                                    msg_type: SystemMessageType::Error as i32,
                                }
                            )),
                        })).await;
                    }
                    Err(e) => {
                        // A failed write is said, never swallowed (#59): the
                        // reply went out, so the operator is told the history
                        // does not carry this turn.
                        warn!(target: "sessions", session = %session_name, "the turn was not saved: {e}");
                        // The operator is told below. A record left here
                        // would be written into the session at the next
                        // boot as a turn a restart cut, which this was not.
                        if let Some(id) = open_turn.as_deref() {
                            store.close_open_turn(&session_name, id).await;
                        }
                        send_system(tx, not_saved(&session_name, &e), SystemMessageType::Warning).await;
                    }
                }
            }

            // A deletion is asked and decided by a turn that ended whole, in
            // the model's last words and never in the brain's. Where the model
            // had nothing to add behind a tool call it asked in a question
            // ahead of it; what else stands there says what it was about to do.
            let whole = answered_whole(ended_as(current_turn.outcome, summary.as_ref().map(|(outcome, _)| *outcome)));
            let in_its_own_words = whole && the_models_own.is_none();
            let the_model_asked = if in_its_own_words && !last_response_text.trim().is_empty() {
                true
            } else {
                whole && the_models_own.as_deref().unwrap_or(&persisted_segments.joined()).contains(['?', '？', '؟'])
            };

            // A swarm turn says how it ended to the runner that started it:
            // what its answer is, and what the intelligence sent itself.
            if let Some(job) = job {
                let answer = match the_models_own {
                    Some(own) => own,
                    None if last_response_text.trim().is_empty() => persisted_segments.joined(),
                    None => last_response_text.clone(),
                };
                // The call ids the answer cites that no call has
                // (`swarm::cited`): its first line says so where it is sent.
                let unknown_ids = {
                    let (before, own) = api_messages.split_at(turn_begins.min(api_messages.len()));
                    crate::swarm::cited::Calls::of(before, own, &made_earlier, &swarm.made_up()).unknown_in(&answer)
                };
                swarm.are_made_up(&unknown_ids);
                job.ended(super::swarm::Report {
                    outcome: ended_as(current_turn.outcome, summary.as_ref().map(|(outcome, _)| *outcome)),
                    category: match summary {
                        Some((_, category)) => category,
                        None => current_turn.stop_details.as_ref().and_then(|details| details.category.clone()),
                    },
                    answer,
                    tools: tool_names_in_turn.clone(),
                    saved: on_the_hub.was_saved(),
                    sent: swarm.sent_in_turn(),
                    unknown_ids,
                });
            }

            // The reason is waited for once the operator was asked for it:
            // the next message at this console is the answer from here on.
            // Where the turn was not saved it was asked all the same, and a
            // session that is full can be left by a deletion.
            if let Some(asks) = deletion_asks
                && the_model_asked
            {
                *pending_session_delete.lock().await = Some(PendingSessionDelete { name: asks.name });
            }

            // Guided-delete execution — AFTER persistence, deliberately:
            // soft_delete stamps `deleted_at` onto the history doc, and
            // append_turn above rewrites that doc from the typed
            // SessionHistory struct (which has no deleted_at field), so a
            // pre-persistence stamp would be silently dropped. Fail-closed:
            // only the READY marker deletes; ABORT / no marker / a failed
            // turn all leave the session untouched (the flow state was
            // already consumed, so a retry is a fresh /sessions delete).
            if let Some(del) = delete_exec {
                let was_active = session_name == del.name;
                // A reply that is not whole decides nothing, one that was
                // cut, stopped, refused or ended by its length alike: a
                // marker in it was not the model's last word.
                let verdict = if in_its_own_words { delete_flow_verdict(&last_response_text) } else { DeleteVerdict::NoMarker };
                // Begun while the swarm's service did not answer, it may be a
                // deletion in the epoch this instance is in by now.
                let held = super::swarm::held_as_its_own(swarm, &del.name);
                let (kind, note) = match verdict {
                    DeleteVerdict::Ready if held.is_some() => (SystemMessageType::Warning, held.unwrap_or_default()),
                    DeleteVerdict::Ready => {
                        let store = session_mgr.read().await.store();
                        let result = store.soft_delete(&del.name, msg.content.trim()).await;
                        if result.is_ok() {
                            session_mgr.write().await.forget(&del.name);
                            // Every console is in no session now, this one
                            // too: each is sent the status line, and reads
                            // why in the turn's note below.
                            if was_active {
                                let status = status_line_now(db, &loaded_config.timezone, None).await;
                                mirror.moved_every_console(Moved { session: None, history: Vec::new(), status, why: String::new(), told: None });
                                asked.end_the_deletions(mirror.bus(), &super::questions::moved_to(None)).await;
                            }
                        }
                        match result {
                            Ok(()) => {
                                // The brain records the deletion, never the
                                // model: only a deletion that happened gets
                                // a record, with the operator's own words,
                                // linked to what the memorize turn kept.
                                let when = format_local_timestamp(chrono::Utc::now(), &loaded_config.timezone);
                                let record = crate::sessions::delete_record::record_deletion(
                                    db,
                                    &del.name,
                                    msg.content.trim(),
                                    turn_started,
                                    &when,
                                    &loaded_config,
                                )
                                .await;
                                let (record_sentence, record_warns) =
                                    crate::sessions::delete_record::record_sentence(&record);
                                // The summary is stamped and reaped with the
                                // history (`soft_delete`), the tool calls are
                                // removed after it (`sessions::removed`); the
                                // memories stay.
                                let mut note = format!(
                                    "Session '{}' deleted ({}-day grace period — `/sessions restore {}` to undo). The extracted memories stay in the knowledge graph; the summary and the record of the tool calls go with the session. {}",
                                    del.name,
                                    crate::sessions::SESSION_DELETE_RETENTION_DAYS,
                                    del.name,
                                    record_sentence,
                                );
                                if was_active {
                                    note.push_str(
                                        " No session is now attached — /switch <name> or /new <name>.",
                                    );
                                }
                                let kind = if record_warns { SystemMessageType::Warning } else { SystemMessageType::Info };
                                (kind, note)
                            }
                            Err(e) => (
                                SystemMessageType::Error,
                                format!("Session delete of '{}' failed: {}", del.name, e),
                            ),
                        }
                    }
                    DeleteVerdict::Abort => (
                        SystemMessageType::Info,
                        format!("Session deletion of '{}' not executed (aborted).", del.name),
                    ),
                    DeleteVerdict::NoMarker => (
                        SystemMessageType::Warning,
                        format!(
                            "Session deletion of '{}' not executed — the memory turn ended without a completion marker. Re-run `/sessions delete {}` to retry.",
                            del.name, del.name,
                        ),
                    ),
                };
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage { content: note, msg_type: kind as i32 },
                        )),
                    }))
                    .await;
            }

            Ok(())
        }

        Some(conversation_request::RequestType::SlashCommand(cmd)) => {
            // Sprint 5 follow-up: cancel any in-flight OpenAI-compat
            // reconfigure when a slash command arrives, one that begins
            // another setup among them, and say so.
            {
                let cancelled = pending_openai_compat_setup.lock().await.take();
                if let Some(cancelled) = cancelled {
                    super::questions::say_ended(tx).await;
                    // Said before another setup begins as well: that one may
                    // be refused (a name mistyped), and the question that is
                    // over would be the last on the screen.
                    send_system(tx, setup_cancelled_words(&cancelled.step), SystemMessageType::Info).await;
                }
            }
            // A slash command ends the key setup: its model step at any
            // command, its key step at any command but `/provider`
            // (`key_setup_after_slash`). It is said, as above.
            {
                let mut guard = pending_key_setup.lock().await;
                let (kept, ended) = key_setup_after_slash(*guard, &cmd.command);
                *guard = kept;
                drop(guard);
                if ended.is_some() {
                    super::questions::say_ended(tx).await;
                }
                let said = match ended {
                    Some(KeySetupStep::Model(target)) => Some(format!("Model choice cancelled; the {} model is unchanged.", cloud_provider_name(target))),
                    Some(KeySetupStep::Key(target)) => Some(format!("The {} key setup is cancelled: no key was stored.", cloud_provider_name(target))),
                    _ => None,
                };
                if let Some(content) = said {
                    let _ = tx
                        .send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: SystemMessageType::Info as i32 })),
                        }))
                        .await;
                }
            }
            // Any slash command also cancels an in-flight guided session
            // deletion (always announced — even a /sessions delete re-entry
            // replaces the old flow, and saying so is honest).
            {
                let cancelled = pending_session_delete.lock().await.take();
                if let Some(state) = cancelled {
                    let _ = tx
                        .send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(
                                SystemMessage {
                                    content: format!(
                                        "Session delete flow for '{}' cancelled.",
                                        state.name
                                    ),
                                    msg_type: SystemMessageType::Info as i32,
                                },
                            )),
                        }))
                        .await;
                }
            }
            // A slash command cancels a pending backup restore as well: the
            // confirmation is a plain message, and a command is not it.
            super::update::cancel_pending_restore(pending_backup_restore, tx).await;
            if let Some(SlashTurn { content, handed }) = handle_slash_command(
                &cmd.command, &cmd.args, tx, ctx, config_tz, api_key, stop_rx
            ).await {
                // Slash command requested a synthetic user turn — feed it
                // through the Brain. `/continue` says with it that it is
                // its own, and `/switch` hands over its briefing.
                let deletion = match &handed {
                    Handed::DeletionAsks(asks) => Some(asks.clone()),
                    _ => None,
                };
                Box::pin(handle_turn(synthetic_message(content), handed, tx, ctx, config_tz, api_key, stop_rx)).await?;
                // However that turn ended without its question asked, a
                // refusal before its first call among them: the operator is
                // told that nothing waits for a reason. Where the consoles
                // moved, that was said.
                if let Some(asks) = deletion
                    && pending_session_delete.lock().await.is_none()
                    && session_mgr.read().await.active_session.as_deref() == Some(asks.asked_in.as_str())
                {
                    send_system(tx, deletion_not_begun(&asks.name), SystemMessageType::Info).await;
                }
            }
            Ok(())
        }

        Some(conversation_request::RequestType::SessionAttach(attach)) => {
            // The round trips of an attach run on the store handle with no
            // lock on the manager held (#59): the manager's lock is
            // write-preferring, and a writer parked on a round trip held
            // every reader, the per-turn history load and the activity
            // feed among them. The manager is written for a blink, below.
            let store = session_mgr.read().await.store();
            // An attach that changes the session every console is in moves
            // the others with it, and never under a turn that runs: like
            // `/switch` it waits for that one. Where it lands, and whether
            // it may, is looked at before the wait, so that a refusal comes
            // at once, and again after it. The turn it is given is held
            // until its own console has the session, as `/switch` holds it:
            // a web console that takes nothing is let go within a minute. An
            // attach to the session they are in changes nothing and waits
            // for nothing; it looks again when another console moved them
            // all while it looked.
            let mut pass = None;
            let (landing, new_session, mut whole, made) = loop {
                let landing = match Landing::of(&attach.session_name, session_mgr, swarm).await {
                    Ok(landing) => landing,
                    Err(why) => {
                        send_system(tx, why, SystemMessageType::Error).await;
                        return Ok(());
                    }
                };
                let new_session = match landing.is_new(&store, db).await {
                    Ok(new_session) => new_session,
                    Err(why) => {
                        send_system(tx, why, SystemMessageType::Error).await;
                        return Ok(());
                    }
                };
                if pass.is_none() && landing.changes_the_session() {
                    pass = Some(enter_for_a_session_change(turns, tx).await);
                    continue;
                }
                let (whole, made) = mirror.screen().await;
                if pass.is_some() || session_mgr.read().await.active_session == landing.before {
                    break (landing, new_session, whole, made);
                }
            };
            let changes = landing.changes_the_session();
            let Landing { before: _, session: session_name, seat, turned_from } = landing;

            if new_session {
                // A console that attaches on a machine without a soul is one
                // whose Learning Mode could not go on
                // (`learning_failed_notice`): it has the commands.
                if no_session_before_the_seal(db).await.is_some() {
                    return Ok(());
                }
                if let Err(e) = store.create(&session_name).await {
                    send_system(tx, not_created(&session_name, &e), SystemMessageType::Error).await;
                    return Ok(());
                }
            }

            // The attach stands: its console is sent this session, and none
            // that the consoles were in before.
            *whole = made;
            // Mark active only after the cross-provider check passes, and
            // only where it changes: an attach that waited for nothing
            // writes nothing another console may have changed since.
            if changes {
                session_mgr.write().await.active_session = Some(session_name.clone());
            }
            // What this console is shown from here on: every turn, or its
            // own alone (`mirror`). An attach that was refused above leaves
            // it as it was.
            mirror.set_all(attach.mirror);
            activity::emit(activity::Event::SessionAttached { name: session_name.clone() });

            // Load and send session history so console displays prior
            // conversation. Capture `history.len()` here so the
            // "restored" message and the resume-briefing gate further
            // down don't need a second load_history round-trip. A history
            // that cannot be read is said as such (#59), never reported as
            // "0 messages restored".
            let (history, unread) = match store.load_history(&session_name).await {
                Ok(history) => {
                    replay_history(tx, &session_name, &history).await;
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage {
                                content: format!("Session '{}' attached ({} messages restored)", session_name, history.len()),
                                msg_type: SystemMessageType::Reconnection as i32,
                            }
                        )),
                    })).await;
                    (history, "")
                }
                Err(e) => {
                    send_system(
                        tx,
                        format!(
                            "Session '{}' attached, but its history could not be loaded: {}. Nothing was replayed; the next turn reads it again.",
                            session_name, e
                        ),
                        SystemMessageType::Error,
                    )
                    .await;
                    (Vec::new(), ", whose history could not be loaded")
                }
            };
            let history_len = history.len();
            // The brain has one active session: an attach that changed it
            // (one that names another session, one after a `/close`) takes
            // the other consoles along. The gate is let go then: the resume
            // briefing below is a turn, and enters it for itself.
            if changes {
                super::move_the_other_consoles(ctx, config_tz, Some(&session_name), history, format!("Another console attached session '{session_name}'{unread}.")).await;
            }
            drop(pass);

            // Send ModeTransition so console knows the correct mode, timezone, and name
            let is_sealed = learning::is_soul_sealed(db).await.unwrap_or(false);
            let mode = if is_sealed { OperatingMode::Operational } else { OperatingMode::Learning };
            let cfg = config::load_config(db).await.ok();
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::ModeChange(
                    ModeTransition {
                        from_mode: OperatingMode::Unspecified as i32,
                        to_mode: mode as i32,
                        message: match &cfg {
                            Some(cfg) if !is_sealed => {
                                format!("Learning Mode — Name: {} — TZ: {} — Brain: {}", cfg.name, cfg.timezone, display_model_for(&cfg.api_provider, cfg))
                            }
                            None if !is_sealed => format!("Learning Mode — TZ: {config_tz}"),
                            cfg => operational_status(cfg.as_ref(), &session_name, config_tz),
                        },
                    }
                )),
            })).await;
            drop(whole);
            mirror.set_attached();

            if let (Some(asked), Some(seat)) = (&turned_from, &seat) {
                send_system(
                    tx,
                    crate::swarm::texts::held(&format!("the attach of session '{asked}'"), &seat.epoch, &seat.session),
                    SystemMessageType::Info,
                )
                .await;
            }

            // A snapshot this boot was to take and could not, or a restore
            // that did not run: the first console to attach is told, here,
            // after its history, where the line stays on its screen.
            if let Some(notice) = super::update::failed_job_for_the_first_attach() {
                send_system(tx, notice, SystemMessageType::Warning).await;
            }

            // A turn may be running in this session. It is another console's
            // (a stream handles its requests one at a time, so this one is
            // running none), and that console may be gone: a phone that lost
            // its connection, a tab that was reloaded. The one that attaches
            // saw neither the turn nor, later, its end. It is told what
            // runs (the open turn's record), shown as busy, so that its stop
            // reaches the turn, and sent the reply when the turn ends.
            //
            // The bus is listened to before the record is read: a turn that
            // ends between the read and the task's first run is heard.
            let turn_events = activity::subscribe();
            let running = if in_turn.load(Ordering::SeqCst) {
                store.get_meta(&session_name).await.ok().flatten().and_then(|meta| meta.open_turns.into_iter().next_back())
            } else {
                None
            };
            if let Some(open) = &running {
                send_system(
                    tx,
                    crate::sessions::open_turn::running_notice(open, chrono::Utc::now()),
                    SystemMessageType::Info,
                )
                .await;
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::Thinking(ThinkingState {
                            is_thinking: true,
                            name: cfg.as_ref().map(|cfg| cfg.name.clone()).unwrap_or_default(),
                            current_tool: String::new(),
                        })),
                    }))
                    .await;
                // A console that is shown the running turn (`mirror`) gets
                // the turn's end as the turn sends it, once.
                if !mirror.is_shown_the_running_turn() {
                    tokio::spawn(tell_when_the_turn_ends(
                        turn_events,
                        tx.clone(),
                        store.clone(),
                        session_name.clone(),
                        open.id.clone(),
                        open.base_len,
                    ));
                }
            }

            // Resume-briefing trigger: existing session, prior history,
            // Operational mode only. Mirrors the slash-command synthetic-turn
            // precedent above (`handle_slash_command` → `Box::pin(handle_request(...))`).
            // The UserMessage handler reads the flag we set here, swaps in
            // the `<session_resumption>` wrapper for the brain-facing call,
            // and persists `[Session resumed]` (raw) to history. No wrapper
            // leak into subsequent turns.
            //
            // Gated twice (session-ux-fixes): the idle gate keeps transport
            // flaps from costing a recap turn each (mobile browsers drop and
            // reopen the chat WS on every background/lock, and each reopen
            // re-attaches), and the attempt cooldown keeps an aborted
            // mid-recap briefing from restarting on every re-attach. A
            // missing/unreadable meta fires — preserves pre-gate behavior
            // on broken-meta paths (history already loaded fine).
            //
            // Not beside a running turn: a briefing is a turn, and a turn
            // that has waited half an hour for a local model made the
            // session look idle to the gate below.
            //
            // Not while the licence waits for its answer: the question
            // follows this attach (`console_request`), and it is what the
            // console is shown first. No attempt is recorded, so the attach
            // after the answer briefs as it would have.
            //
            // Not in the session of an epoch whose work goes on here: its
            // turns are the swarm's.
            let works_in_it = seat.as_ref().is_some_and(|seat| seat.session == session_name);
            if !new_session && is_sealed && history_len > 0 && running.is_none() && !the_license.open() && !works_in_it {
                let meta = store.get_meta(&session_name).await;
                let (idle_ok, idle_secs) = match &meta {
                    Ok(Some(m)) => resume_briefing_idle_ok(m.last_active, chrono::Utc::now()),
                    Ok(None) => (true, i64::MAX),
                    // How long it was idle is not known: no briefing in the
                    // middle of a conversation.
                    Err(_) => (false, 0),
                };
                let fire = idle_ok && {
                    let mut mgr = session_mgr.write().await;
                    if mgr.briefing_attempt_recent(
                        &session_name,
                        std::time::Duration::from_secs(RESUME_BRIEFING_ATTEMPT_COOLDOWN_SECS),
                    ) {
                        false
                    } else {
                        mgr.record_briefing_attempt(&session_name);
                        true
                    }
                };
                if fire {
                    // Attach does not touch `last_active`, so the meta read
                    // for the idle gate still holds the start of the
                    // absence.
                    let briefing = crate::sessions::ResumeBriefing { away_since: meta.ok().flatten().map(|m| m.last_active) };
                    Box::pin(briefing_turn(briefing, tx, ctx, config_tz, api_key, stop_rx)).await?;
                } else {
                    info!(
                        target: "sessions",
                        session = %session_name,
                        idle_secs,
                        min_idle_secs = RESUME_BRIEFING_MIN_IDLE_SECS,
                        suppressed_by = if idle_ok { "attempt-cooldown" } else { "idle-gate" },
                        "resume briefing suppressed on attach"
                    );
                }
            }

            Ok(())
        }

        None => Ok(()),
    }
}

/// Drop guard that clears the per-service `in_turn` flag when the
/// future scope ends — including cancellation paths. Without this, a
/// dropped client connection mid-loop would leave `/provider` queued
/// forever.
pub(super) struct InTurnGuard(Arc<AtomicBool>);

/// Mark a turn as running and take its stop observer.
///
/// `StopTurn` raises the stop counter only while a turn is marked as
/// running, and a turn sees only a stop that was raised after it took its
/// observer. Both belong to the start of a turn, in the operational loop
/// and in the learning loop alike: a loop that takes the observer and does
/// not set the mark cannot be stopped. The guard clears the mark when it is
/// dropped, also when the turn's future is cancelled. The activity feed
/// hears the turn start here and its end from the guard.
pub(super) fn begin_turn(
    in_turn: &Arc<AtomicBool>,
    stop_rx: &watch::Receiver<u64>,
    session: &str,
) -> (InTurnGuard, StopCheck) {
    in_turn.store(true, Ordering::SeqCst);
    activity::emit(activity::Event::TurnStarted { session: session.to_string() });
    (InTurnGuard(in_turn.clone()), StopCheck::new(stop_rx.clone()))
}

impl Drop for InTurnGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
        activity::emit(activity::Event::TurnEnded);
    }
}

/// The operator's stop, from wherever it comes: the `StopTurn` call a
/// console sends on Esc and the phone's button, and a `/stop` typed at a
/// console whose own stream is idle while another stream's turn runs.
///
/// The counter moves only while a turn is marked as running, and the answer
/// says whether one was: an idle press must not arm a stop for the next
/// turn (a turn takes the counter's value at its start, so it would not see
/// one either), and the reply stays honest.
pub(super) fn raise_stop(in_turn: &AtomicBool, stop: &watch::Sender<u64>) -> bool {
    let was_in_turn = in_turn.load(Ordering::SeqCst);
    if was_in_turn {
        stop.send_modify(|v| *v += 1);
        info!(target: "dispatch", "operator stop requested — signalling in-flight turn");
    }
    was_in_turn
}

/// Whether the upkeep of memories runs behind a turn (embraOS-QNM, experimental): a turn on a
/// message with text that the operator typed, which the model ended itself, and by whose end
/// the QNM service said that a stretch of the conversation ended. So not behind a briefing, a
/// reminder's or a job's turn, `/continue`, the turn of a deletion or a swarm turn, and not
/// behind one the operator stopped, a failed call cut or the provider ended early.
pub(super) fn upkeep_runs_behind(own_message: bool, ran_to_its_end: bool, stretch_ended: bool) -> bool {
    own_message && ran_to_its_end && stretch_ended
}

/// What a loop that starts turns of its own is handed: the gate every turn
/// goes through, and the two halves of the operator stop, the mark that a
/// turn is running and the stop counter.
#[derive(Clone, Copy)]
pub(super) struct TurnStop<'a> {
    pub(super) gate: &'a Arc<super::turn_gate::TurnGate>,
    pub(super) in_turn: &'a Arc<AtomicBool>,
    pub(super) stop_rx: &'a watch::Receiver<u64>,
}

impl TurnStop<'_> {
    /// [`begin_turn`] with both halves, for a turn of `session`, once no
    /// other turn runs: a console that is past Learning Mode can have one
    /// while this one is still in it.
    pub(super) async fn begin(self, session: &str) -> (super::turn_gate::TurnPass, InTurnGuard, StopCheck) {
        let pass = self.gate.enter(super::turn_gate::Holder::Turn).await;
        let (guard, check) = begin_turn(self.in_turn, self.stop_rx, session);
        (pass, guard, check)
    }
}

/// The snapshot frame of the activity feed: the service's part is read
/// here, the rest comes from `activity::snapshot`.
pub(super) async fn activity_snapshot_frame(
    session_mgr: &Arc<RwLock<SessionManager>>,
    in_turn: &AtomicBool,
    stage: &watch::Sender<i32>,
    start_time: std::time::Instant,
    sample_rx: &watch::Receiver<Option<activity::DbSample>>,
) -> ActivityFrame {
    let active_session = session_mgr.read().await.active_session.clone();
    let sample = sample_rx.borrow().clone();
    let snapshot = activity::snapshot(activity::SnapshotInput {
        stage: *stage.borrow(),
        in_turn: in_turn.load(Ordering::SeqCst),
        active_session,
        uptime_seconds: start_time.elapsed().as_secs(),
        sample: sample.as_ref(),
    });
    ActivityFrame { frame: Some(activity_frame::Frame::Snapshot(snapshot)) }
}

/// Convert a legacy on-disk `Message` (role + String content) to the
/// neutral `ApiMessage` IR. Thinking signatures were never persisted,
/// so every historical turn becomes a text-only block. Migration-era
/// shim; future schema bump introduces typed-block persistence.
pub(super) fn legacy_message_to_api(m: &Message) -> ApiMessage {
    // Text-only fast path; the attachment-aware conversion is
    // `media::replay::history_to_api`.
    media::replay::legacy_message_to_api(m)
}

/// Byte cap for `tools.turn_trace` input/result previews. Historically 200,
/// which clipped most tool args/results below usefulness for cross-turn
/// introspection (reviewing exact tool parameters after a turn). 2 KiB keeps
/// the worst-case trace doc ~4.3 KB (one doc per tool call) while
/// `turn_trace`'s max read (100 entries) stays ~430 KB, well under the 2 MiB
/// tool-result backstop.
pub(super) const TURN_TRACE_PREVIEW_MAX: usize = 2048;

/// Truncate `s` to at most `max` bytes on a UTF-8 char boundary, appending an
/// ellipsis when truncation occurred. Used to bound trace-entry previews.
pub(super) fn preview_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The tool results of one loop iteration with their sizes, for the
/// continuation failure that carries them: `file_read 1048576 B, git_log
/// 2048 B (2 results, 1050624 B total)`. A result whose call is not in
/// `calls` is named by its call id.
pub(super) fn tool_result_sizes(calls: &[Block], results: &[Block]) -> String {
    let name_of = |call_id: &str| -> String {
        calls
            .iter()
            .find_map(|b| match b {
                Block::ToolCall { id, name, .. } if id == call_id => Some(name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| call_id.to_string())
    };
    let mut parts: Vec<String> = Vec::new();
    let mut total = 0usize;
    for block in results {
        if let Block::ToolResult { call_id, content, .. } = block {
            total += content.len();
            parts.push(format!("{} {} B", name_of(call_id), content.len()));
        }
    }
    format!("{} ({} results, {} B total)", parts.join(", "), parts.len(), total)
}

/// The deletion whose reason a message gave, for as long as its turn has not
/// begun. Dropped with it, it goes back to the console's slot: nothing of the
/// turn was sent to a model, and the message that is sent again is the
/// reason still.
struct TakenReason<'a> {
    slot: &'a Mutex<Option<PendingSessionDelete>>,
    taken: Option<PendingSessionDelete>,
}

impl Drop for TakenReason<'_> {
    fn drop(&mut self) {
        if let Some(taken) = self.taken.take()
            && let Ok(mut slot) = self.slot.try_lock()
        {
            slot.get_or_insert(taken);
        }
    }
}

/// What a model call reasoned, as the OpenAI-compatible wire would send it
/// back (`conv::reasoning_of`); empty when it reasoned nothing, and for a
/// provider whose thinking is no such block.
pub(super) fn turn_reasoning(turn: &AssistantTurn) -> String {
    crate::provider::openai_compat::conv::reasoning_of(&turn.content).unwrap_or_default()
}

/// The reasoning a turn is stored with: the calls' reasoning, joined as
/// the turn's text is, for a model that keeps the reasoning of earlier
/// turns and a turn that ran to its end. A turn the operator stopped or a
/// failed call cut is stored without: what it reasoned is no part of a
/// conversation the model goes on from.
pub(super) fn kept_reasoning(keeps: bool, last: &AssistantTurn, calls: &TranscriptSegments) -> Option<String> {
    (keeps && ran_to_its_end(last)).then(|| calls.joined()).filter(|reasoning| !reasoning.is_empty())
}

/// A turn the model ended itself: not one the operator stopped, a failed
/// call cut, or the provider ended early. Such a turn is what the model
/// goes on from, and is saved with its reasoning and its tool steps.
pub(super) fn ran_to_its_end(last: &AssistantTurn) -> bool {
    !matches!(last.outcome, TurnOutcome::EarlyStop(_) | TurnOutcome::Pause)
}

/// Extract the plain-text portion of an assistant turn for session
/// persistence. Concatenates all `Text` blocks; thinking signatures and
/// tool calls are dropped.
pub(super) fn turn_text(turn: &AssistantTurn) -> String {
    turn.content
        .iter()
        .filter_map(|b| match b {
            Block::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Operator-visible assistant text accumulated across the tool-loop
/// iterations of ONE user turn, for session-transcript persistence.
/// Before this existed only the final iteration's text survived to
/// history while every iteration streamed live (`collect_response`
/// emits a Done frame per iteration) — narration emitted before or
/// between tool calls was lost from the recorded transcript.
///
/// REASONING-STREAM-01: fed exclusively from `turn_text` output
/// (`Block::Text` only) and the synthetic operator-visible markers the
/// loop already streams — never from `ReasoningDelta`.
/// `last_response_text` keeps its final-segment semantics for the
/// operator-stop Done frame, Gemini telemetry, and
/// `delete_flow_verdict`.
#[derive(Default)]
pub(super) struct TranscriptSegments(Vec<String>);

impl TranscriptSegments {
    /// Append a segment; empty/whitespace-only text is skipped so
    /// text-less tool iterations don't inject blank paragraphs.
    pub(super) fn push(&mut self, segment: &str) {
        if !segment.trim().is_empty() {
            self.0.push(segment.to_string());
        }
    }

    /// Join with a blank line — the per-iteration boundary the operator
    /// watched live. Single-segment turns join byte-identically to the
    /// segment itself.
    pub(super) fn joined(&self) -> String {
        self.0.join("\n\n")
    }
}

/// Render the placeholder persisted to the session transcript when an
/// assistant turn fired tool calls but produced no text in its terminal
/// iteration. Embra_Debug #70: previously persisted as `(no response)`,
/// which made tool-only turns look like silence on session reload.
///
/// First eight names are rendered verbatim (deduped first-seen order at
/// the call site); a trailing `, …` is appended when more names exist.
pub(super) fn render_tool_only_placeholder(names: &[String]) -> String {
    const MAX_NAMES: usize = 8;
    let head = names
        .iter()
        .take(MAX_NAMES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = if names.len() > MAX_NAMES { ", …" } else { "" };
    format!("[tool calls: {}{}]", head, suffix)
}

/// What the operator reads under a turn a failed model call cut: what is
/// on record.
pub(super) const CUT_NOTICE: &str =
    "The turn was cut by a failed model call (the error is above). Your message and the reply so far are saved.";

/// The same for a reply whose stream the server closed before saying why
/// the model stopped: no error was shown, so the notice says what happened.
pub(super) const STREAM_ENDED_NOTICE: &str =
    "The turn was cut: the model server closed the stream before the reply was finished. Your message and the reply so far are saved.";

/// The same for a reply whose visible text was the rest of the model's
/// reasoning (`EarlyStopReason::ReasoningSpilled`): the text was shown,
/// since an answer may stand somewhere in it, and none of it is saved.
pub(super) const SPILLED_NOTICE: &str =
    "The turn was cut: the model server ended the model's reasoning before the model did, so the text above is the rest of that reasoning, with any answer somewhere in it. Your message and the reply up to that call are saved; the text above is not.";

/// How a cut turn was cut, for a sentence that goes on.
fn how_cut(outcome: TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded) => {
            "(the model server closed the stream before it was finished)"
        }
        TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled) => {
            "(the model server ended the model's reasoning before the model did, and the rest of it arrived as the reply)"
        }
        _ => "by a failed model call (the error is above)",
    }
}

/// What is on record of a cut turn, by how it was cut.
pub(super) fn cut_notice(outcome: TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded) => STREAM_ENDED_NOTICE,
        TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled) => SPILLED_NOTICE,
        _ => CUT_NOTICE,
    }
}

/// And what can be done about it, when the turn is kept for `/continue`.
pub(super) const CONTINUE_HINT: &str =
    "/continue sends that call once more with everything the turn held; a message of yours starts a new turn, which is told what was cut.";

/// What the operator reads of a turn that ended at its length. A turn sends
/// a native model's server no `max_tokens`, and llama.cpp's server stops an
/// answer once the prompt and the answer have filled the context window (its
/// context shift is off): there the length is the window, and the ways on
/// are those of a request over the window. Ollama and LM Studio are sent
/// none either, and which limit of theirs it was they do not say. Every
/// other provider's is the output-token limit.
fn at_the_length(provider: ProviderKind) -> &'static str {
    use crate::provider::Wire;
    use crate::provider::openai_compat::OpenAiCompatPreset;
    match provider.wire() {
        Wire::OpenAiCompat(OpenAiCompatPreset::Native) => {
            "The answer stopped at the end of the context window the native model is loaded with — the reply above \
             may be cut off. /native context <tokens> loads it with a larger one, which takes more memory; or \
             continue in a new session (/new <name>)."
        }
        Wire::OpenAiCompat(OpenAiCompatPreset::Ollama | OpenAiCompatPreset::LmStudio) => {
            "The model's server ended the answer at a length limit of its own — the reply above may be cut off. \
             embraOS sets none: it is the context window the model is loaded with there, or a limit set on that server."
        }
        Wire::Anthropic | Wire::Gemini | Wire::OpenAi => {
            "Response hit the output-token limit (max_tokens) — the reply above may be truncated mid-thought."
        }
    }
}

/// Operator-facing notice for a terminal turn outcome, emitted post-loop by
/// the driver so a refusal or truncation can never end a turn silently.
/// `None` for the normal outcomes — `EndTurn` needs no frame, and
/// `ToolUse`/`Pause` are only terminal here when a stream aborted mid-loop,
/// which already surfaced its own error frame.
pub(super) fn terminal_outcome_notice(
    outcome: TurnOutcome,
    stop_details: Option<&StopDetails>,
    provider: ProviderKind,
) -> Option<(SystemMessageType, String)> {
    match outcome {
        TurnOutcome::EndTurn | TurnOutcome::ToolUse | TurnOutcome::Pause => None,
        TurnOutcome::MaxTokens => Some((SystemMessageType::Warning, at_the_length(provider).to_string())),
        // The Anthropic API offers server-side fallback-to-another-model on
        // refusal (`betas: ["server-side-fallback-2026-06-01"]` + a
        // `fallbacks` param), and it is opt-in; embraOS deliberately does
        // NOT opt in — the OS gives a single model a sealed identity, and
        // silently swapping models mid-conversation would be a continuity
        // violation. Refusals surface to the operator instead.
        TurnOutcome::EarlyStop(EarlyStopReason::Refusal) => {
            // The provider that declined: Anthropic's and OpenAI's wires say
            // a refusal.
            let mut msg = format!("{} declined to complete this response (refusal", provider.label());
            if let Some(cat) = stop_details.and_then(|d| d.category.as_deref()) {
                msg.push_str(", category: ");
                msg.push_str(cat);
            }
            msg.push(')');
            if let Some(expl) = stop_details.and_then(|d| d.explanation.as_deref()) {
                msg.push_str(" — ");
                // The sentence goes on after it: a full stop of its own is
                // not doubled (OpenAI's refusal is a whole sentence).
                msg.push_str(expl.trim_end().trim_end_matches('.'));
            }
            msg.push_str(". Any partial text above is incomplete. No fallback model was used.");
            Some((SystemMessageType::Error, msg))
        }
        // Truncation, like MaxTokens: the reply is incomplete, nothing
        // was declined. The remedy is a shorter history, which for the
        // operator means a new session.
        TurnOutcome::EarlyStop(EarlyStopReason::ContextWindow) => Some((
            SystemMessageType::Warning,
            "Response stopped because the conversation no longer fits the model's context \
             window — the reply above may be cut off. Continue in a new session (/new <name>)."
                .to_string(),
        )),
        // The server closed the stream before it said why the model
        // stopped. A cut turn, like a failed call; this arm is the notice
        // of one that is not kept for `/continue` (the delete flow's).
        TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded) => {
            Some((SystemMessageType::Warning, STREAM_ENDED_NOTICE.to_string()))
        }
        // The reply's visible text was the rest of the model's reasoning.
        // A cut turn as well, and this arm the notice of one that is not
        // kept for `/continue`.
        TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled) => {
            Some((SystemMessageType::Warning, SPILLED_NOTICE.to_string()))
        }
        // Gemini blocked the prompt and answered nothing. Not a failure of
        // the call: the same request meets the same block.
        TurnOutcome::EarlyStop(EarlyStopReason::PromptBlocked) => {
            let reason = stop_details.and_then(|d| d.category.as_deref()).unwrap_or("no reason given");
            Some((
                SystemMessageType::Warning,
                format!(
                    "Gemini blocked this prompt and generated nothing (block reason: {reason}). Sending it again meets the same block: rephrase the message. No other model was asked."
                ),
            ))
        }
        // The call failed, and the operator was shown the error where it
        // happened. This says what the turn left behind.
        TurnOutcome::EarlyStop(EarlyStopReason::CallFailed) => {
            Some((SystemMessageType::Warning, CUT_NOTICE.to_string()))
        }
        // Operator interrupt — not an error and not a provider action; the
        // generic "Provider stopped..." wording below would misattribute it.
        TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop) => Some((
            SystemMessageType::Warning,
            "Turn stopped by operator — any partial response above is incomplete.".to_string(),
        )),
        // The provider's own word for it, where the turn carries one (an
        // incomplete response of OpenAI's for a reason this build names no
        // outcome for).
        TurnOutcome::EarlyStop(reason) => Some((
            SystemMessageType::Error,
            match stop_details.and_then(|d| d.category.as_deref()) {
                Some(said) => format!("Provider stopped this response early ({reason:?}: {said})."),
                None => format!("Provider stopped this response early ({reason:?})."),
            },
        )),
    }
}

/// What the operator is told of a turn that was not saved: that the session
/// is full and the next turn goes into a new one, or why the write failed
/// and that a later turn may be saved.
pub(super) fn not_saved(session: &str, e: &crate::sessions::SessionError) -> String {
    const STANDS: &str = "The reply above stands, but the history does not carry it";
    match e {
        crate::sessions::SessionError::Full(_) => {
            // The session of an epoch is moved on by the epoch's own
            // command, which is refused once the epoch is over.
            let next = if session.starts_with(crate::swarm::SESSION_PREFIX) { "/swarm roll now, or /new <name> once the epoch is over" } else { "/new <name>" };
            format!("This turn was not saved: {e}. {STANDS}. Go on in a new session: {next}")
        }
        e => format!("This turn was not saved to session '{session}': {e}. {STANDS}; try again once the database answers."),
    }
}

/// How often a console that waits for a running turn's end looks at the
/// turn's record without having heard that a turn ended.
const RUNNING_TURN_RECHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// A turn's running mark goes when its loop ends, and its save follows:
/// the record is removed by the save's last write, a moment later. After a
/// turn's end is heard the record is read this often, this many times.
const SAVE_POLL: std::time::Duration = std::time::Duration::from_millis(100);
const SAVE_POLLS: u32 = 50;

/// Send a console that attached during a turn the turn's reply when it has
/// ended. The turn's own frames went to the console that started it. The
/// end is heard on the activity bus (`TurnEnded`, any session's) and read
/// from the record: a record that is gone is a turn that is saved, or one
/// that saved nothing. Ends when the console goes.
pub(super) async fn tell_when_the_turn_ends(
    mut events: tokio::sync::broadcast::Receiver<activity::Event>,
    tx: mpsc::Sender<Result<ConversationResponse, Status>>,
    store: crate::sessions::SessionStore,
    session: String,
    open_id: String,
    base_len: usize,
) {
    // A record that cannot be read right now is no reason to say that the
    // turn ended: it counts as there.
    let record_is_gone = async || match store.get_meta(&session).await {
        Ok(Some(meta)) => !meta.open_turns.iter().any(|open| open.id == open_id),
        Ok(None) => true,
        Err(_) => false,
    };
    'turn: loop {
        if record_is_gone().await {
            break;
        }
        // Until a turn ends somewhere, or the slow look.
        loop {
            tokio::select! {
                () = tx.closed() => return,
                event = events.recv() => match event {
                    Ok(activity::Event::TurnEnded) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                () = tokio::time::sleep(RUNNING_TURN_RECHECK) => continue 'turn,
            }
        }
        // A turn ended. If it was this one, its record goes with its save.
        for _ in 0..SAVE_POLLS {
            if record_is_gone().await {
                break 'turn;
            }
            tokio::select! {
                () = tx.closed() => return,
                () = tokio::time::sleep(SAVE_POLL) => {}
            }
        }
    }
    // The turn's reply is the history's last entry, when the history grew.
    let reply = match store.load_history(&session).await {
        Ok(history) if history.len() > base_len => {
            history.last().filter(|last| last.role == "assistant").map(|last| last.content.clone())
        }
        _ => None,
    };
    let said = match &reply {
        Some(_) => "The turn that was running has ended. Its reply:",
        None => "The turn that was running has ended and saved no reply.",
    };
    send_system(&tx, said.to_string(), SystemMessageType::Info).await;
    // The `Done` ends the busy state this console was given at its attach,
    // and carries the reply as a row.
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Done(StreamDone {
                full_response: reply.unwrap_or_default(),
            })),
        }))
        .await;
}

/// Tells one client that the frames that follow replay a session's history:
/// it clears its transcript first. `content` names the session. Sent at the
/// head of every replay (`replay_history`).
pub(super) async fn send_transcript_reset(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    session: &str,
) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                content: session.to_string(),
                msg_type: SystemMessageType::TranscriptReset as i32,
            })),
        }))
        .await;
}

/// Tells one client how many messages `session`'s history holds: after a
/// replay's last row, and after a turn is saved (to every console shown the
/// turn). No row: a page that reconnects keeps what it shows and is drawn
/// only the replayed rows past this count (the mobile chat's catch-up); the
/// terminal console redraws every replay and reads nothing in it.
pub(super) async fn send_history_length(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, session: &str, len: usize) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage {
                content: history_length_content(session, len),
                msg_type: SystemMessageType::HistoryLength as i32,
            })),
        }))
        .await;
}

/// The content of a history-length frame: the count, then the session
/// (a session's name holds no space: `valid_session_name`).
fn history_length_content(session: &str, len: usize) -> String {
    format!("{len} {session}")
}

/// The cards a row of `role` brings: its attachments' media and file
/// frames (an image's card, a file attached by the operator or offered by
/// the intelligence). `replay` marks them as a replay's, which no console
/// opens or downloads by itself; the cards under a row another console is
/// sending now are live.
pub(super) fn attachment_frames(role: &str, refs: &[crate::brain::AttachmentRef], replay: bool) -> Vec<ConversationResponse> {
    refs.iter()
        .map(|r| {
            let frame = if r.is_image() {
                conversation_response::ResponseType::Media(embra_common::proto::brain::MediaRef { replay, ..media::media_ref_from_attachment(r) })
            } else {
                let origin = if role == "user" { "attached" } else { "offered" };
                conversation_response::ResponseType::File(embra_common::proto::brain::FileRef { replay, ..media::text::file_ref_from_attachment(r, origin) })
            };
            ConversationResponse { response_type: Some(frame) }
        })
        .collect()
}

/// Replays a session's history to one client: the reset frame, then one
/// `[user] …` / `[assistant] …` row per message with its `replay:true` media
/// and file frames right under it, so the cards come back with their turn,
/// then how many messages the history holds (`send_history_length`). The
/// attach, `/switch`, `/new` (a history of none) and a move of every
/// console all go through here, so they show the same thing.
pub(super) async fn replay_history(
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    session: &str,
    history: &[crate::brain::Message],
) {
    send_transcript_reset(tx, session).await;
    for msg in history {
        let role_display = if msg.role == "user" { "user" } else { "assistant" };
        let _ = tx
            .send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage {
                        content: format!("[{}] {}", role_display, msg.content),
                        msg_type: SystemMessageType::Reconnection as i32,
                    },
                )),
            }))
            .await;
        for frame in attachment_frames(&msg.role, msg.attachment_refs(), true) {
            let _ = tx.send(Ok(frame)).await;
        }
    }
    send_history_length(tx, session, history.len()).await;
}

/// The text of a response whose `Done` never went out. A stop that cuts the
/// stream, and a call that fails, come back from the model call as a turn
/// with the partial and no `Done`; every `Complete` sends its own.
pub(super) fn undelivered_after(turn: &AssistantTurn) -> Option<String> {
    matches!(
        turn.outcome,
        TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop | EarlyStopReason::CallFailed)
    )
    .then(|| turn_text(turn))
}

/// Whether the loop goes on after this turn of the model's: tools to run,
/// or a pause to resume. Any other turn is the loop's last.
fn goes_on(turn: &AssistantTurn) -> bool {
    matches!(turn.outcome, TurnOutcome::ToolUse | TurnOutcome::Pause)
}

/// How a turn ended, for the runner of a swarm turn. At the tool iteration
/// cap the turn's last call is the summary the model was asked for
/// (`summary`, how that call ended), while the turn the loop holds is the
/// one that asked for the tools that were not run: read as that one, a
/// swarm turn that reached the cap was taken for a cut, run once more with
/// every tool it had run, and then declined as a failed model call, and its
/// summary went to nobody. A summary that asks for tools again is the cap's
/// end all the same. A stop wins: the loop wrote it into `current` itself.
pub(super) fn ended_as(current: TurnOutcome, summary: Option<TurnOutcome>) -> TurnOutcome {
    match (current, summary) {
        (TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop), _) | (_, None) => current,
        (_, Some(TurnOutcome::ToolUse | TurnOutcome::Pause)) => TurnOutcome::EndTurn,
        (_, Some(summary)) => summary,
    }
}

/// Whether the turn is a model call that did not finish: one that failed
/// (the turn loop's own `CallFailed`), one whose stream the server closed
/// before it said why the model stopped (a parser's `StreamEnded`), or one
/// whose visible text was the rest of the model's reasoning, in a reply
/// that called no tool (a parser's `ReasoningSpilled`). Either way the
/// reply is not known to be whole, and the call can be sent again.
pub(super) fn is_cut(turn: &AssistantTurn) -> bool {
    matches!(
        turn.outcome,
        TurnOutcome::EarlyStop(EarlyStopReason::CallFailed | EarlyStopReason::StreamEnded | EarlyStopReason::ReasoningSpilled)
    )
}

/// The turn a failed call comes back as: the text that had arrived.
fn cut_turn(partial: String) -> AssistantTurn {
    AssistantTurn {
        content: if partial.is_empty() { Vec::new() } else { vec![Block::Text(partial)] },
        outcome: TurnOutcome::EarlyStop(EarlyStopReason::CallFailed),
        stop_details: None,
    }
}

/// The frames that close a turn, in order: a `Done` first — carrying text the
/// operator saw stream in without its `Done`, or empty after a stop or a
/// failed call so the clients end their live state — then the notice,
/// under the text it talks about. A normal end whose text was closed by its
/// own `Done` sends nothing. Text a `Complete` already closed is never sent
/// again: the console and the mobile chat add a row per non-empty `Done`.
pub(super) fn closing_frames(
    stopped: bool,
    cut: bool,
    undelivered: Option<String>,
    notice: Option<(SystemMessageType, String)>,
) -> Vec<conversation_response::ResponseType> {
    let mut frames = Vec::new();
    match undelivered {
        Some(text) => frames.push(conversation_response::ResponseType::Done(StreamDone {
            full_response: text,
        })),
        None if stopped || cut => {
            frames.push(conversation_response::ResponseType::Done(StreamDone {
                full_response: String::new(),
            }))
        }
        None => {}
    }
    if let Some((kind, content)) = notice {
        frames.push(conversation_response::ResponseType::System(SystemMessage {
            content,
            msg_type: kind as i32,
        }));
    }
    frames
}

/// Final assistant text persisted to session history for a terminal turn.
/// `transcript_text` is the joined `TranscriptSegments` accumulator (every
/// iteration's text, blank-line separated), so outcome suffixes land once
/// at the very end of the full transcript. Extracted from the inline
/// persistence chain so refusal honesty is unit-testable: a refused turn
/// must never persist as a bare normal message. Empty refusals persist an explicit marker (instead of
/// `(no response)`, and taking precedence over the tool placeholder —
/// the refusal frame and `turn_trace` carry the tool detail); refused
/// partials carry an interruption suffix so both the operator on session
/// reload and the model on the next turn see that the reply was cut.
pub(crate) fn final_assistant_text(
    transcript_text: &str,
    tool_names: &[String],
    outcome: TurnOutcome,
) -> String {
    // A prompt the provider blocked was declined like a refused one: the
    // history says so in the same words (the markers are a closed set).
    let refused = matches!(
        outcome,
        TurnOutcome::EarlyStop(EarlyStopReason::Refusal | EarlyStopReason::PromptBlocked)
    );
    let stopped = matches!(outcome, TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop));
    // A reply whose visible text was the rest of its reasoning is marked
    // as a failed call is: the marker says nothing of why, and the model
    // is told of a cut and of no tag.
    let cut = matches!(
        outcome,
        TurnOutcome::EarlyStop(EarlyStopReason::CallFailed | EarlyStopReason::StreamEnded | EarlyStopReason::ReasoningSpilled)
    );
    if !transcript_text.trim().is_empty() {
        if refused {
            format!("{transcript_text}\n\n(response interrupted by provider refusal)")
        } else if stopped {
            format!("{transcript_text}\n\n(response interrupted by operator stop)")
        } else if cut {
            format!("{transcript_text}\n\n{}", crate::sessions::model_view::CALL_FAILED_SUFFIX)
        } else {
            transcript_text.to_string()
        }
    } else if refused {
        crate::sessions::model_view::REFUSED_MARKER.to_string()
    } else if stopped {
        // Takes precedence over the tool placeholder for the same reason
        // the refusal marker does: the stop frame + turn_trace carry the
        // tool detail, and the next turn must see the interruption.
        crate::sessions::model_view::OPERATOR_STOP_MARKER.to_string()
    } else if cut {
        // Before the tool placeholder, like the stop: the turn did not end
        // of the model's own accord, and `turn_trace` carries the tools.
        crate::sessions::model_view::CALL_FAILED_MARKER.to_string()
    } else if !tool_names.is_empty() {
        render_tool_only_placeholder(tool_names)
    } else {
        crate::sessions::model_view::NO_RESPONSE_MARKER.to_string()
    }
}

/// gRPC status mapping for the media RPCs.
/// An offer's refusal, in the words the operator reads back.
pub(super) fn offer_status(e: media::offer::OfferError) -> Status {
    use media::offer::OfferError;
    match e {
        OfferError::Denied(_) | OfferError::NotAFile(_) => Status::invalid_argument(e.to_string()),
        OfferError::NotFound(_) => Status::not_found(e.to_string()),
        OfferError::TooLarge(..) => Status::resource_exhausted(e.to_string()),
        OfferError::Io(_) => Status::internal(e.to_string()),
    }
}

/// A text upload's refusal, in the words the operator reads back.
pub(super) fn text_status(e: media::text::TextError) -> Status {
    use media::text::TextError;
    match e {
        TextError::TooLarge(..) => Status::resource_exhausted(e.to_string()),
        TextError::NotText => Status::invalid_argument(
            "not an image (PNG, JPEG, GIF, WebP), not a document (PDF, Word, Excel, PowerPoint, OpenDocument) and not UTF-8 text; other binaries are refused",
        ),
        TextError::Refused(_) => Status::invalid_argument(e.to_string()),
        TextError::Io(_) => Status::internal(e.to_string()),
    }
}

pub(super) fn media_status(e: media::store::MediaError) -> Status {
    use media::ingest::IngestError;
    use media::store::MediaError;
    match e {
        MediaError::Ingest(IngestError::TooLarge(..)) => Status::resource_exhausted(e.to_string()),
        MediaError::Ingest(_) => Status::invalid_argument(e.to_string()),
        MediaError::BadId(_) => Status::invalid_argument(e.to_string()),
        MediaError::NotFound(_) => Status::not_found(e.to_string()),
        MediaError::Corrupt(..) | MediaError::Io(_) => Status::internal(e.to_string()),
    }
}

/// When the loop driver hits its iteration cap with `current_turn` carrying
/// undispatched `ToolCall` blocks, synthesize one `Block::ToolResult` per
/// call so the next API request satisfies Anthropic's "every tool_use must
/// be answered by a tool_result" invariant. Embra_Debug #80.
///
/// `cap_msg` is replayed verbatim into every result with `is_error: true`,
/// instructing the model to summarize and stop. Non-`ToolCall` blocks in
/// `blocks` are ignored. An empty input yields an empty output — callers
/// must skip pushing a degenerate `user_tool_results(vec![])`.
pub(super) fn synthesize_cap_results(blocks: &[Block], cap_msg: &str) -> Vec<Block> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::ToolCall { id, .. } => Some(Block::ToolResult {
                call_id: id.clone(),
                content: cap_msg.to_string(),
                is_error: true,
                images: Vec::new(),
            }),
            _ => None,
        })
        .collect()
}

/// Operator-stop observer for one turn: a subscribed watch receiver plus
/// the stop-generation value snapshotted at turn start. "Stopped" = the
/// counter advanced past the baseline — so a StopTurn RPC can only ever
/// affect the turn that was in flight when it fired (a pre-turn bump is
/// below the next turn's baseline; no reset is needed).
pub(crate) struct StopCheck {
    pub(super) rx: watch::Receiver<u64>,
    pub(super) baseline: u64,
}

impl StopCheck {
    pub(crate) fn new(rx: watch::Receiver<u64>) -> Self {
        let baseline = *rx.borrow();
        Self { rx, baseline }
    }

    /// Non-blocking poll — the between-iterations / per-tool checkpoints.
    pub(crate) fn stopped(&self) -> bool {
        *self.rx.borrow() > self.baseline
    }

    /// Await the stop signal (`select!` arms: mid-stream, mid-tool).
    /// Resolves only when the generation advances past the baseline;
    /// pends forever if the sender is gone (no stop can ever arrive).
    pub(crate) async fn triggered(&mut self) {
        loop {
            if self.stopped() {
                return;
            }
            if self.rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// What asking a provider for its stream came to.
pub(super) enum Opened {
    Stream(BoxStream<'static, StreamEvent>),
    /// The operator's stop came while the request waited for its answer to
    /// begin; the request was dropped with it.
    Stopped,
    /// The request was refused or lost before any stream.
    Failed(crate::provider::ProviderError),
}

/// Ask `provider` for its stream, raced against the operator's stop.
/// Gemini and the local presets send their request inside `stream_turn`,
/// and a local model can take the whole model wait to begin its answer:
/// awaited alone, that wait could not be ended. Dropping the request
/// closes its connection, which is what stops a local model server. The
/// turn loop and Learning Mode both open their calls here.
pub(super) async fn open_model_stream(
    provider: &dyn LlmProvider,
    messages: &[ApiMessage],
    system: &SystemPromptBundle,
    tools: &ToolManifest,
    options: LlmRequestOptions,
    stop: &mut StopCheck,
) -> Opened {
    tokio::select! {
        biased;
        () = stop.triggered() => Opened::Stopped,
        opened = provider.stream_turn(messages, system, tools, options) => match opened {
            Ok(stream) => Opened::Stream(stream),
            Err(e) => Opened::Failed(e),
        },
    }
}

/// One model call of a turn: what every call of the turn is asked with,
/// and where its frames go.
pub(super) struct ModelCall<'a> {
    pub(super) provider: &'a dyn LlmProvider,
    pub(super) system: &'a SystemPromptBundle,
    pub(super) tools: &'a ToolManifest,
    pub(super) options: LlmRequestOptions,
    pub(super) tx: &'a mpsc::Sender<Result<ConversationResponse, Status>>,
    pub(super) config_name: &'a str,
}

impl ModelCall<'_> {
    /// Ask the model with `messages` and hand back its turn. Every way the
    /// call can end is a turn: the provider's own; the operator's stop
    /// (`OperatorStop`, with the text that had arrived, or none when the
    /// stop came before the answer began); a failed call (`CallFailed`,
    /// with the text that had arrived), whether the request was refused or
    /// lost before its stream or the stream ended without a result. Nothing
    /// comes back as an error, because the caller has a turn to close and
    /// to save whatever happened. The request is raced against the stop
    /// (`open_model_stream`).
    pub(super) async fn run(&self, messages: &[ApiMessage], stop: &mut StopCheck) -> AssistantTurn {
        activity::emit(activity::Event::ModelCallStarted);
        match open_model_stream(self.provider, messages, self.system, self.tools, self.options, stop).await {
            Opened::Stopped => {
                activity::emit(activity::Event::ModelCallEnded { error: false });
                AssistantTurn {
                    content: Vec::new(),
                    outcome: TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop),
                    stop_details: None,
                }
            }
            Opened::Failed(e) => {
                error!(
                    target: "dispatch",
                    config = %self.config_name,
                    "Brain call failed: {e}"
                );
                send_system(self.tx, format!("Brain error: {e}"), SystemMessageType::Error).await;
                activity::emit(activity::Event::ModelCallEnded { error: true });
                cut_turn(String::new())
            }
            Opened::Stream(stream) => collect_response(stream, self.tx, self.config_name, Some(stop)).await,
        }
    }
}

/// Drive a provider stream, forwarding `TextDelta` events to the gRPC
/// UX channel (`tx`) and returning the neutral `AssistantTurn` the stream
/// ends in. Synthesizes a gRPC `Done` from the terminal `Complete(turn)`
/// event so the TUI's typing animation behavior matches pre-refactor.
///
/// A stream that ends without a `Complete` (the connection dropped, or the
/// server answered with an error inside it, which is shown here) is a
/// failed call: the turn is `CallFailed` with the text that had arrived,
/// and no `Done` has gone out for it.
pub(super) async fn collect_response(
    mut brain_rx: BoxStream<'static, StreamEvent>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    config_name: &str,
    mut stop: Option<&mut StopCheck>,
) -> AssistantTurn {
    let mut first_token = true;
    let mut full_turn: Option<AssistantTurn> = None;
    let mut accum_text = String::new();

    loop {
        // Stop-aware receive: the select! wakes on the operator-stop watch
        // even while the provider is silent. On stop, returning drops
        // `brain_rx`: the provider's parser ends at its next read, whatever
        // the stream is doing (`provider::sse::next_chunk`), and the
        // severed connection stops a local model's generation. The partial
        // becomes a synthetic OperatorStop turn so the driver's terminal
        // path (notice + persistence marker + Done) runs normally.
        let event = match stop.as_deref_mut() {
            Some(check) => {
                tokio::select! {
                    ev = brain_rx.next() => ev,
                    _ = check.triggered() => {
                        activity::emit(activity::Event::ModelCallEnded { error: false });
                        let mut content = Vec::new();
                        if !accum_text.is_empty() {
                            content.push(Block::Text(std::mem::take(&mut accum_text)));
                        }
                        return AssistantTurn {
                            content,
                            outcome: TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop),
                            stop_details: None,
                        };
                    }
                }
            }
            None => brain_rx.next().await,
        };
        let Some(event) = event else { break };
        match event {
            StreamEvent::TextDelta(text) => {
                activity::emit(activity::Event::TextDelta {
                    chars: u32::try_from(text.chars().count()).unwrap_or(u32::MAX),
                });
                if first_token {
                    let _ = tx
                        .send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::Thinking(
                                ThinkingState {
                                    is_thinking: false,
                                    name: String::new(),
                                    current_tool: String::new(),
                                },
                            )),
                        }))
                        .await;
                    first_token = false;
                }
                accum_text.push_str(&text);
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::Token(
                            StreamToken { text },
                        )),
                    }))
                    .await;
            }
            StreamEvent::Error(err) => {
                error!(
                    target: "dispatch",
                    config = %config_name,
                    "Brain stream error: {err}"
                );
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage {
                                content: format!("Brain error: {err}"),
                                msg_type: SystemMessageType::Error as i32,
                            },
                        )),
                    }))
                    .await;
            }
            StreamEvent::BlockComplete => {}
            StreamEvent::ReasoningDelta(text) => {
                activity::emit(activity::Event::ReasoningDelta {
                    chars: u32::try_from(text.chars().count()).unwrap_or(u32::MAX),
                });
                // Forward to the expression panel via the dedicated
                // ReasoningDelta proto frame. CRITICAL: must NOT append
                // to `accum_text` (would persist to session history via
                // turn_text fallback) and must NOT toggle `is_thinking:
                // false` (the typing indicator stays gated on real text
                // deltas, not reasoning).
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(
                            conversation_response::ResponseType::ReasoningDelta(
                                ReasoningDelta { text },
                            ),
                        ),
                    }))
                    .await;
            }
            StreamEvent::Complete(turn) => {
                // Synthesize a gRPC Done from the assembled turn so the
                // TUI gets a terminal "full text" frame for its
                // streaming animation, matching pre-refactor behavior.
                let full_text = if accum_text.is_empty() {
                    turn_text(&turn)
                } else {
                    accum_text.clone()
                };
                let _ = tx
                    .send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::Done(
                            StreamDone {
                                full_response: full_text,
                            },
                        )),
                    }))
                    .await;
                full_turn = Some(turn);
                // A provider's last event. Reading on waited for the stream
                // to close with the stop still armed: a stop in that window
                // made a finished reply a stopped one, sent its text in a
                // second `Done` and dropped its tool calls.
                break;
            }
        }
    }

    // A stream that ended without `Complete` is a failed call: a provider
    // error, or the connection gone. What had arrived of it comes back.
    activity::emit(activity::Event::ModelCallEnded { error: full_turn.is_none() });
    full_turn.unwrap_or_else(|| cut_turn(accum_text))
}
