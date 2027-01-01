//! Learning Mode: the learning loop and the seal.

use super::*;
use crate::identity_graph::import_flow::{as_typed, ask_for_the_words, digits_typed, typed, unfinished_notice, wait_for_the_next_try, wait_for_user_line, Typed, Wait, SEALS_NOTHING};

/// Build the Learning→Operational `ModeChange` announced when the soul is
/// sealed. Emitted both by the stream that drives learning to completion AND
/// by any other stream woken out of its own blocked learning loop by the
/// onboarding-stage signal — hence one shared constructor. Clients parse the
/// message for the status bar (`Name:`/`TZ:`/`Brain:`), so the shape is
/// load-bearing; see the `soul_sealed_mode_change_tests` regression guards.
pub(super) fn soul_sealed_mode_change(config: &config::SystemConfig) -> ConversationResponse {
    ConversationResponse {
        response_type: Some(conversation_response::ResponseType::ModeChange(
            ModeTransition {
                from_mode: OperatingMode::Learning as i32,
                to_mode: OperatingMode::Operational as i32,
                message: format!(
                    "Soul sealed — Name: {} — TZ: {} — Brain: {}",
                    config.name,
                    config.timezone,
                    display_model_for(&config.api_provider, config)
                ),
            },
        )),
    }
}

/// The status line of a console in Learning Mode.
fn learning_status(from: OperatingMode, config: &config::SystemConfig, phase: &learning::LearningPhase) -> ConversationResponse {
    ConversationResponse {
        response_type: Some(conversation_response::ResponseType::ModeChange(ModeTransition {
            from_mode: from as i32,
            to_mode: OperatingMode::Learning as i32,
            message: format!(
                "Learning Mode — Name: {} — Phase: {} — TZ: {} — Brain: {}",
                config.name,
                learning::phase_label(phase),
                config.timezone,
                display_model_for(&config.api_provider, config)
            ),
        })),
    }
}

/// The model Learning Mode speaks to, as the stored configuration names it
/// now. Two consoles are in it at once as a rule, and `/provider` at one of
/// them changes it for both: a loop that kept the model it began with went
/// on asking the one that refuses. The name stays this loop's, which a
/// phase can have changed. A console's status line follows.
async fn take_the_stored_model(
    db: &WardsonDbClient,
    api_key: &str,
    provider: &mut Arc<dyn LlmProvider>,
    config: &mut config::SystemConfig,
    phase: &learning::LearningPhase,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) {
    let Ok(stored) = config::load_config(db).await else { return };
    let spoke_to = display_model_for(&config.api_provider, config);
    match build_provider_from_config(&stored, api_key) {
        Ok(built) => {
            *provider = built;
            let name = std::mem::take(&mut config.name);
            *config = config::SystemConfig { name, ..stored };
        }
        Err(why) => return warn!("Learning Mode goes on with the model it began with: {why}"),
    }
    if display_model_for(&config.api_provider, config) != spoke_to {
        let _ = tx.send(Ok(learning_status(OperatingMode::Learning, config, phase))).await;
    }
}

/// The soul phase's conversation, from embraOS's first question before the seal
/// on: a console that comes into Learning Mode goes on with it. A phone that
/// locks while its owner reads would take the whole phase with it, and the
/// stream it left can look alive for a while, so it is put here when the
/// question goes out (`complete_phase`) and again behind each turn
/// (`turn_of_the_phase`), never as it stood before. It stays until the words
/// are typed, or its operator goes back to the identity or begins the phase
/// anew ([`let_go`]).
pub(super) type Unanswered = std::sync::Mutex<Option<learning::LearningState>>;

fn waiting(unanswered: &Unanswered) -> std::sync::MutexGuard<'_, Option<learning::LearningState>> {
    unanswered.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The conversation of `state` waits for no other console any more. Another
/// console's stays.
fn let_go(unanswered: &Unanswered, state: &learning::LearningState) {
    let mut waits = waiting(unanswered);
    let said = |state: &learning::LearningState| state.conversation_history.iter().map(|said| said.content.clone()).collect::<Vec<_>>();
    if waits.as_ref().is_some_and(|there| said(there) == said(state)) {
        *waits = None;
    }
}

/// Whether a console that comes into the soul phase goes on with a
/// conversation there.
pub(super) fn goes_on_later(unanswered: &Unanswered) -> bool {
    waiting(unanswered).is_some()
}

/// Drive the 6-phase Learning Mode over gRPC.
/// Creates LearningState, runs each phase with Brain calls, detects [PHASE_COMPLETE],
/// persists extracted documents, and transitions to Operational when complete.
/// The soul is sealed on the operator's own word (`ask_before_the_seal`).
#[expect(clippy::too_many_arguments, reason = "what the service holds for one console's stream, each used once")]
pub(super) async fn run_learning_loop<S>(
    incoming: &mut S,
    db: &Arc<WardsonDbClient>,
    config: &config::SystemConfig,
    api_key: &str,
    onboarding_stage: &Arc<watch::Sender<i32>>,
    stop: TurnStop<'_>,
    commands: &SetupCommands,
    unanswered: &Unanswered,
) -> anyhow::Result<LearningEnd>
where
    S: futures::Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    // The client's stream, which the door for commands answers on too.
    let tx = commands.stream();
    // Local working copy of the config: Phase 2 can rename the
    // intelligence (identity → config name sync in handle_phase_complete),
    // and phases 3–6 prompts, thinking frames, and the seal-time
    // ModeChange must all carry the new name without re-loading config
    // every iteration.
    let mut config = config.clone();

    // The provider this loop begins with (`take_the_stored_model`
    // before each call). Learning never invokes tools; pass an empty tool manifest so
    // the request body omits `tools` / `tool_choice` (the provider
    // handles that gating). Provider selection comes from the
    // persisted config (or its anthropic default for first-run).
    if kind_of(&config) == ProviderKind::Gemini {
        let model_id = resolve_gemini_model_id(&config);
        info!(
            target: "gemini::diag",
            model = %model_id,
            "gemini learning turn starting"
        );
    }
    // The one builder the turn loop and the replicant check use: the key
    // fallback, the model and effort resolvers and the provider gateway all
    // come with it. An unconfigured preset is the
    // error it names.
    let mut provider: Arc<dyn LlmProvider> =
        build_provider_from_config(&config, api_key)
            .map_err(|msg| anyhow::anyhow!(msg))?;

    // A soul that another console sealed meanwhile: nothing is learned here,
    // whatever else of it reads.
    if learning::a_seal_stands(db).await.unwrap_or(false) {
        return Ok(LearningEnd::Sealed);
    }

    let mut state = learned_before(db).await?;

    // Send mode transition. Sprint 4: include Brain: <model> so the
    // console status bar refreshes during learning (would otherwise
    // sit on the default "opus-5" until next session-attach).
    let _ = tx.send(Ok(learning_status(OperatingMode::Setup, &config, &state.phase))).await;

    // A reply can be under way still that a console asked for which is gone by
    // now, the phone's own of before it locked. What it completes is stored,
    // or asked about, and this console goes on from there.
    if let Some(holder) = stop.gate.held_by() {
        send_system(tx, holder.told_to_one_who_waits().to_string(), SystemMessageType::Info).await;
        // Under the sign that something runs: a console stops a turn while it
        // is shown one, and this wait is as long as that turn.
        thinking(tx, true, &config.name).await;
        drop(stop.gate.enter(turn_gate::Holder::Turn).await);
        thinking(tx, false, "").await;
        // That turn can have given the intelligence its name.
        if let Ok(stored) = config::load_config(db).await {
            config = stored;
        }
        state = learned_before(db).await?;
        let _ = tx.send(Ok(learning_status(OperatingMode::Learning, &config, &state.phase))).await;
    }
    // embraOS asked about a soul before, at a console that can be gone: its
    // conversation goes on here.
    let mut goes_on = false;
    if state.phase == learning::LearningPhase::SoulDefinition
        && let Some(there) = waiting(unanswered).clone()
    {
        state = learning::LearningState { user_profile: state.user_profile, identity: state.identity, begins_anew: false, ..there };
        goes_on = true;
    }

    // Wake signal: fires when ANOTHER stream advances the global onboarding
    // stage (i.e. seals the soul) while we sit blocked on the operator's
    // next message below (`wait_for_user_line`). Without it, a second
    // client that entered its own learning loop stays frozen on Learning
    // after the driver completes onboarding.
    let mut stage_rx = onboarding_stage.subscribe();

    // The import offer fires once per learning loop, at the entry to
    // Phase 2 (identity formation). Deliberately loop-local and
    // unpersisted: a disconnect mid-offer wrote nothing, so the next
    // learning loop re-offers. Covers the fresh-boot path AND the
    // production re-seal ceremony (whose resume-seed lands at
    // IdentityFormation with memory.user intact).
    let mut import_offered = false;

    'phases: loop {
        if state.phase == learning::LearningPhase::Complete {
            break;
        }

        // Another console may have sealed the soul while this one was in a
        // turn. A phase before the seal has nothing left to do then: its
        // model turn is not run and nothing is written.
        if before_the_seal(&state.phase) && learning::a_seal_stands(db).await.unwrap_or(false) {
            let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
            return Ok(LearningEnd::Sealed);
        }

        // Nor is it made to an operator who went back to the identity: they
        // built one in the conversation.
        if state.phase == learning::LearningPhase::IdentityFormation && !import_offered && !state.reopened {
            import_offered = true;
            use crate::identity_graph::import_flow::{offer_import, ImportOutcome};
            match offer_import(tx, incoming, &mut stage_rx, db, &config, &mut state, commands).await? {
                ImportOutcome::NoCandidates | ImportOutcome::Conversational => {
                    // On to the phase's first turn, unless another console
                    // sealed the soul while the offer stood here.
                    if learning::a_seal_stands(db).await.unwrap_or(false) {
                        let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                        return Ok(LearningEnd::Sealed);
                    }
                }
                ImportOutcome::SealedByOtherStream { agreed } => {
                    // Mirror the wait-block handling: announce Operational
                    // on OUR stream and hand off. An offer nobody had said
                    // yes to is over, and nothing of it is missed.
                    let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                    return Ok(if agreed { LearningEnd::SealedElsewhere(NOT_SEALED_HERE) } else { LearningEnd::Sealed });
                }
                ImportOutcome::Aside => return Ok(LearningEnd::Aside),
                ImportOutcome::Disconnected => {
                    debug!("Client disconnected during import dialogue");
                    return Ok(LearningEnd::ConsoleLeft);
                }
                ImportOutcome::Imported { renamed_to, summary_line } => {
                    if let Some(new_name) = renamed_to {
                        // Same operator-facing pair as the Phase-2 name
                        // sync: an Info line + a Learning→Learning
                        // ModeChange so the console status bar picks up
                        // the imported name mid-learning.
                        let old_name = std::mem::replace(&mut config.name, new_name);
                        let _ = tx.send(Ok(ConversationResponse {
                            response_type: Some(conversation_response::ResponseType::System(
                                SystemMessage {
                                    content: format!(
                                        "Name updated: {} → {} (from the imported \
                                         identity graph; persisted to config).",
                                        old_name, config.name
                                    ),
                                    msg_type: SystemMessageType::Info as i32,
                                }
                            )),
                        })).await;
                        let _ = tx.send(Ok(learning_status(OperatingMode::Learning, &config, &state.phase))).await;
                    }
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::System(
                            SystemMessage {
                                content: summary_line,
                                msg_type: SystemMessageType::Info as i32,
                            }
                        )),
                    })).await;
                    // state.phase is InitialToolset — the Phase-4
                    // special case runs on the next iteration.
                    continue;
                }
            }
        }

        // Phase 4 is non-interactive: render a deterministic tool summary,
        // persist an "all_enabled" registry doc, and auto-advance to Confirmation
        // without consulting the Brain.
        if state.phase == learning::LearningPhase::InitialToolset {
            let summary = learning::tool_summary_message(&config.name);
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage {
                        content: summary,
                        msg_type: SystemMessageType::Info as i32,
                    }
                )),
            })).await;

            match complete_phase(&mut state, db, &mut config, unanswered, tx).await {
                PhaseEnd::Advanced => {}
                PhaseEnd::SealedElsewhere => {
                    let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                    return Ok(LearningEnd::Sealed);
                }
                PhaseEnd::Open | PhaseEnd::Asks { .. } | PhaseEnd::Failed | PhaseEnd::Unfinished => {
                    // The registry was not written, and this phase has no
                    // conversation to wait in. It is tried again when the
                    // operator says so: a database that is down would
                    // otherwise be written to as fast as this loop turns.
                    let waited = match wait_for_user_line(incoming, &mut stage_rx, db, commands).await {
                        Ok(waited) => waited,
                        Err(e) => {
                            left(&state, db, tx, &config, onboarding_stage).await;
                            return Err(e);
                        }
                    };
                    match waited {
                        Wait::Line(_) => continue,
                        Wait::Aside => return Ok(aside(&state, db, tx, &config, onboarding_stage).await),
                        Wait::Sealed => {
                            let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                            return Ok(LearningEnd::Sealed);
                        }
                        Wait::Disconnected => {
                            debug!("Client disconnected during learning");
                            left(&state, db, tx, &config, onboarding_stage).await;
                            return Ok(LearningEnd::ConsoleLeft);
                        }
                    }
                }
            }

            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage {
                        content: format!("Phase complete — advancing to: {}", learning::phase_label(&state.phase)),
                        msg_type: SystemMessageType::Info as i32,
                    }
                )),
            })).await;
            continue;
        }

        // What the model is asked first, on the phase's kickoff. A conversation
        // that is taken over goes on from its last reply, which is shown here,
        // and its operator is asked about the soul as it stands by now.
        let mut ended = if std::mem::take(&mut goes_on) {
            let in_words = |said: &&Message| said.role == "assistant" && !crate::sessions::model_view::is_a_marker(&said.content);
            if let Some(last) = state.conversation_history.iter().rev().find(in_words) {
                let reply = StreamDone { full_response: last.content.clone() };
                let _ = tx.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::Done(reply)) })).await;
            }
            match learning::newest_soul(&state) {
                Ok(_) => complete_phase(&mut state, db, &mut config, unanswered, tx).await,
                Err(_) => PhaseEnd::Open,
            }
        } else {
            take_the_stored_model(db, api_key, &mut provider, &mut config, &state.phase, tx).await;
            let kickoff = if state.reopened {
                let back_to = learning::phase_label(&state.phase);
                send_system(tx, format!("Nothing is sealed. Back to: {back_to}"), SystemMessageType::Info).await;
                learning::back_to_the_identity(&state.identity)
            } else {
                // Send phase kickoff as first message
                let kickoff = learning::phase_kickoff(&state.phase);
                if !kickoff.is_empty() {
                    send_system(tx, kickoff.clone(), SystemMessageType::Info).await;
                }
                kickoff
            };
            // The phase begins with its kickoff as a user message: what the
            // model wrote before it is no part of this phase.
            state.begin_phase(&kickoff);
            turn_of_the_phase(&mut state, db, &mut config, provider.as_ref(), stop, unanswered, tx).await
        };

        // The phase stays open until it advances, a turn a message of the
        // operator's. A completion that failed is tried again by the model's
        // answer to the next one, and never by a turn this loop starts on
        // its own: the kickoff above is sent once a phase.
        let mut there = true;
        while !matches!(ended, PhaseEnd::Advanced | PhaseEnd::SealedElsewhere) {
            // The same document again: no model is asked, and no word of the
            // operator's is waited for.
            if matches!(ended, PhaseEnd::Unfinished) {
                wait_for_the_next_try(incoming, &mut there, commands).await;
                ended = complete_phase(&mut state, db, &mut config, unanswered, tx).await;
                continue;
            }
            if let PhaseEnd::Asks { shown } = ended {
                ask_before_the_seal(&state, shown, &config, commands).await;
            }
            // The operator's message is the conversation's; a command is the
            // door's (`SetupCommands`), answered or told to wait and never
            // sent to the model. A wake with the soul sealed is another
            // console that completed onboarding: this one announces
            // Operational on its own stream and hands off (the converse
            // handler runs its post-learning setup on `Ok`).
            let content = match wait_for_user_line(incoming, &mut stage_rx, db, commands).await {
                Ok(Wait::Line(content)) => content,
                Ok(Wait::Aside) => {
                    if state.begins_anew {
                        let_go(unanswered, &state);
                    }
                    return Ok(aside(&state, db, tx, &config, onboarding_stage).await);
                }
                Ok(Wait::Sealed) => {
                    let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                    return Ok(LearningEnd::Sealed);
                }
                Ok(Wait::Disconnected) => {
                    debug!("Client disconnected during learning");
                    left(&state, db, tx, &config, onboarding_stage).await;
                    return Ok(LearningEnd::ConsoleLeft);
                }
                Err(e) => {
                    left(&state, db, tx, &config, onboarding_stage).await;
                    return Err(e);
                }
            };
            let answer = answer_to_the_seal(&state, &content);
            // Another console may have sealed the soul while this one waited,
            // and have gone before it woke this one. The message is none of
            // Learning Mode's then, and no model reads it under its prompt.
            if before_the_seal(&state.phase) && learning::a_seal_stands(db).await.unwrap_or(false) {
                let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                return Ok(LearningEnd::SealedElsewhere(if answer == SealAnswer::Yes { NOT_SEALED_HERE } else { SENT_TO_NO_MODEL }));
            }
            match answer {
                SealAnswer::Yes => {
                    say_ended(tx).await;
                    state.agreed();
                    ended = complete_phase(&mut state, db, &mut config, unanswered, tx).await;
                    continue;
                }
                SealAnswer::BackToTheIdentity => {
                    if let Err(e) = learning::reopen_the_identity(&mut state, db).await {
                        send_system(tx, format!("The identity could not be opened again: {e}. Nothing is sealed."), SystemMessageType::Error).await;
                        ended = PhaseEnd::Asks { shown: true };
                        continue;
                    }
                    say_ended(tx).await;
                    let_go(unanswered, &state);
                    continue 'phases;
                }
                SealAnswer::NotTheWords => {
                    send_system(tx, SEALS_NOTHING.to_string(), SystemMessageType::Warning).await;
                    ended = PhaseEnd::Asks { shown: true };
                    continue;
                }
                SealAnswer::Words => {
                    state.not_agreed();
                    say_ended(tx).await;
                    send_system(tx, format!("Nothing is sealed: your message goes to {}.", config.name), SystemMessageType::Info).await;
                }
                // The question they were shown with can be over, by a message
                // that no model answered, and its soul still be the newest:
                // held against what stands now, as at the question.
                SealAnswer::WordsLater(words) => match learning::newest_soul(&state) {
                    Ok(soul) => {
                        state.agreement = learning::Agreement::Given { soul, words };
                        ended = complete_phase(&mut state, db, &mut config, unanswered, tx).await;
                        continue;
                    }
                    Err(none) => send_system(tx, format!("Nothing is sealed: {none}. Your message goes to {}.", config.name), SystemMessageType::Warning).await,
                },
                SealAnswer::NotAsked => {}
            }
            state.operator_says(&content);

            take_the_stored_model(db, api_key, &mut provider, &mut config, &state.phase, tx).await;
            ended = turn_of_the_phase(&mut state, db, &mut config, provider.as_ref(), stop, unanswered, tx).await;
        }

        if matches!(ended, PhaseEnd::SealedElsewhere) {
            let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
            return Ok(LearningEnd::SealedElsewhere(NOT_SEALED_HERE));
        }

        if state.phase == learning::LearningPhase::Complete {
            learning_ends(&state, db, tx, &config, onboarding_stage).await;
            break;
        }
        // The conversation that led to the seal stands nowhere but here: it
        // is kept behind it, and once more at the end.
        if !before_the_seal(&state.phase) {
            let _ = save_learning_history(db, &state.conversation_history).await;
        }
        // Notify phase change
        let _ = tx.send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(
                SystemMessage {
                    content: format!("Phase complete — advancing to: {}", learning::phase_label(&state.phase)),
                    msg_type: SystemMessageType::Info as i32,
                }
            )),
        })).await;
    }

    Ok(LearningEnd::Sealed)
}

/// The sign that something runs, on the client, or its end.
async fn thinking(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, runs: bool, name: &str) {
    let state = ThinkingState { is_thinking: runs, name: name.to_string(), current_tool: String::new() };
    let _ = tx.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::Thinking(state)) })).await;
}

/// One turn of the phase: the model is asked with the conversation as it
/// stands, its answer joins it, and the phase is completed where the answer
/// calls it complete.
async fn turn_of_the_phase(
    state: &mut learning::LearningState,
    db: &Arc<WardsonDbClient>,
    config: &mut config::SystemConfig,
    provider: &dyn LlmProvider,
    stop: TurnStop<'_>,
    unanswered: &Unanswered,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) -> PhaseEnd {
    // Built for each turn: it carries the documents of the phases before.
    let system_bundle = SystemPromptBundle {
        text: learning::system_prompt_for_phase(state, config),
        session_name: "learning".to_string(),
    };
    thinking(tx, true, &config.name).await;

    // Call Brain with conversation history (text-only neutral IR).
    let messages: Vec<ApiMessage> = crate::sessions::model_view::fold_stopped_turns(
        state.conversation_history.iter().map(legacy_message_to_api).collect(),
    );
    // A turn of the learning loop is a turn: marked as running from
    // here to the end of its stream, so that an operator stop reaches it.
    let (pass, in_turn_guard, mut stop_check) = stop.begin("learning").await;
    let answer = learning_answer(
        provider,
        kind_of(config),
        &messages,
        &system_bundle,
        &provider.build_tool_manifest(&[]),
        LlmRequestOptions {
            include_reasoning: config.show_reasoning(),
        },
        !before_the_seal(&state.phase),
        tx,
        &mut stop_check,
    )
    .await;
    drop(in_turn_guard);

    // What goes into the conversation history, and whether the phase is
    // over (`[PHASE_COMPLETE]`, never on a stopped turn).
    let (history_entry, phase_complete) = learning_turn_outcome(&answer);
    state.conversation_history.push(Message::assistant(&history_entry));
    state.begins_anew = offers_to_begin_anew(answer.ended);
    let ended = if phase_complete { complete_phase(state, db, config, unanswered, tx).await } else { PhaseEnd::Open };
    if state.asked && before_the_seal(&state.phase) && matches!(ended, PhaseEnd::Open | PhaseEnd::Failed) {
        *waiting(unanswered) = Some(state.clone());
    }
    // Given back once the phase's document is stored, or its conversation
    // waits: a console that came in the middle of this turn waits for that.
    drop(pass);
    ended
}

/// embraOS asks the operator itself before it seals a soul of the
/// conversation, and shows what would be sealed, the identity and the soul in
/// one. The model's marker alone sealed what it wrote last: a version the
/// operator had turned down, or one they were never asked about. `shown`: it
/// stands on the console already, and the question alone comes again.
async fn ask_before_the_seal(state: &learning::LearningState, shown: bool, config: &config::SystemConfig, commands: &SetupCommands) {
    let learning::Agreement::Asked { soul, words } = &state.agreement else { return };
    let name = &config.name;
    if !shown {
        let would_be_sealed = crate::brain::render_before_the_seal(&learning::graph_to_seal(state, soul, name));
        let said = format!("Nothing is sealed yet. This is what would be sealed as {name}, the identity and the soul in one:\n\n{would_be_sealed}");
        send_system(commands.stream(), said, SystemMessageType::Info).await;
    }
    let or_else = format!("To change the identity first, type: {} — A message to {name} goes on in the conversation.", learning::BACK_TO_THE_IDENTITY);
    ask_for_the_words(commands, name, words, &or_else).await;
}

/// What the operator's line is to the question before the seal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SealAnswer {
    /// The question does not stand.
    NotAsked,
    /// Nor does it here, and its words, or words of their form, are typed.
    WordsLater(String),
    Yes,
    BackToTheIdentity,
    NotTheWords,
    /// A message of the conversation.
    Words,
}

fn answer_to_the_seal(state: &learning::LearningState, line: &str) -> SealAnswer {
    let learning::Agreement::Asked { words, .. } = &state.agreement else {
        let later = digits_typed(line).filter(|_| state.phase == learning::LearningPhase::SoulDefinition);
        return later.map_or(SealAnswer::NotAsked, |digits| SealAnswer::WordsLater(format!("seal {digits}")));
    };
    match typed(words, line) {
        Typed::TheWords => SealAnswer::Yes,
        Typed::NotTheWords => SealAnswer::NotTheWords,
        Typed::AnotherLine if as_typed(line).replace(" the ", " ") == learning::BACK_TO_THE_IDENTITY => SealAnswer::BackToTheIdentity,
        Typed::AnotherLine => SealAnswer::Words,
    }
}

/// This console made the seal, and Learning Mode ends with it: the
/// conversation is kept, the console is told, and any other one that waits
/// in a learning loop of its own is woken, so that it advances too.
async fn learning_ends(
    state: &learning::LearningState,
    db: &Arc<WardsonDbClient>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    config: &config::SystemConfig,
    onboarding_stage: &watch::Sender<i32>,
) {
    let _ = save_learning_history(db, &state.conversation_history).await;
    let _ = tx.send(Ok(soul_sealed_mode_change(config))).await;
    let _ = onboarding_stage.send_replace(OperatingMode::Operational as i32);
}

/// The console went. Behind its seal nothing is left of Learning Mode but
/// the model's last words: it ends there, as it does for a command (`aside`).
/// The conversation is kept, which stands nowhere else, and a console that
/// waits in a loop of its own is woken. Before the seal a console that comes
/// back goes on with the phase.
async fn left(
    state: &learning::LearningState,
    db: &Arc<WardsonDbClient>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    config: &config::SystemConfig,
    onboarding_stage: &watch::Sender<i32>,
) {
    if !before_the_seal(&state.phase) {
        learning_ends(state, db, tx, config, onboarding_stage).await;
    }
}

/// What an earlier conversation of Learning Mode's left, and the phase that
/// comes behind it. A read that failed is no phase that was not done: that
/// phase would be held again, and the document that is there would stand at its
/// end, with the new answers in no place at all.
async fn learned_before(db: &WardsonDbClient) -> anyhow::Result<learning::LearningState> {
    let read = async |collection: &str, id: &str| match db.read(collection, id).await {
        Ok(document) => Ok(Some(document)),
        Err(e) if crate::db::error::is_not_found(&e) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("what was learned before could not be read ({e}), and no phase is begun without it")),
    };
    let mut state = learning::LearningState::new();
    if let Some(profile) = read("memory.user", "user").await? {
        state.user_profile = Some(profile);
        state.phase = learning::LearningPhase::IdentityFormation;
    }
    if let Some(identity) = read("memory.identity", "identity").await? {
        // Its operator had gone back to it (`learning::reopen_the_identity`).
        state.reopened = identity["reopened"] == true;
        state.identity = Some(identity);
        if !state.reopened {
            state.phase = learning::LearningPhase::SoulDefinition;
        }
    }
    Ok(state)
}

/// The operator set Learning Mode aside. Behind the seal nothing is left of
/// it but the model's last words, which a provider that refuses never says:
/// it ends there, and the command is answered in the session.
async fn aside(
    state: &learning::LearningState,
    db: &Arc<WardsonDbClient>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    config: &config::SystemConfig,
    onboarding_stage: &watch::Sender<i32>,
) -> LearningEnd {
    if before_the_seal(&state.phase) {
        return LearningEnd::Aside;
    }
    learning_ends(state, db, tx, config, onboarding_stage).await;
    LearningEnd::Sealed
}

/// How Learning Mode ended for one console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LearningEnd {
    /// The soul is sealed, by this console or by another while this one
    /// waited: the console goes on into its session.
    Sealed,
    /// The same, by another console, and the last word of this one's operator
    /// came to nothing: what they are told of it, once the console is in its
    /// session. Said before that it was gone with the transcript, which the
    /// attach begins anew.
    SealedElsewhere(&'static str),
    /// The operator set it aside for a command, and no soul is sealed: the
    /// commands are answered, and its next message takes it up again.
    Aside,
    /// The console closed its stream. Neither a session nor the operational
    /// loop is its due, also where its soul was sealed before it left.
    ConsoleLeft,
}

/// What is said of a message behind another console's seal.
const SENT_TO_NO_MODEL: &str = "The soul was sealed at another console meanwhile, and Learning Mode is over. Your message was sent to no model: this console goes on in the session.";

/// And of a phase, or of an imported identity, that was agreed on behind it.
const NOT_SEALED_HERE: &str = "The soul was sealed at another console first. What was agreed on here is not stored: this console goes on with that soul.";

/// The phases a console runs before the soul is sealed. A console that
/// finds the soul sealed while it is in one of them is behind another
/// console's seal, unless it has handed over a soul itself
/// (`LearningState::made_at`); in the two after it (the toolset, the
/// confirmation) the seal is its own.
fn before_the_seal(phase: &learning::LearningPhase) -> bool {
    matches!(
        phase,
        learning::LearningPhase::UserConfiguration
            | learning::LearningPhase::IdentityFormation
            | learning::LearningPhase::SoulDefinition
    )
}

/// What became of a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhaseEnd {
    /// The model has not called it complete: the conversation goes on.
    Open,
    /// The soul is whole, and the operator is asked before it is sealed
    /// (`ask_before_the_seal`).
    Asks { shown: bool },
    /// Its documents are stored and the state is on the next phase.
    Advanced,
    /// Another console sealed the soul while this one was in the phase.
    /// Nothing was written here.
    SealedElsewhere,
    /// Completing it failed, and the state is on the same phase.
    Failed,
    /// The soul was handed to the database, which does not say whether it
    /// took it: completing the phase is tried again until it does.
    Unfinished,
}

/// Complete the phase the model called complete, and tell the client what
/// the completion did: a name the phase changed, or the failure.
///
/// Where the phase ends in the question before the seal, its conversation waits
/// for the next console from here on (`Unanswered`).
///
/// The one place a completion is handled. A failure used to fall back into
/// the loop, which sent the phase's kickoff and ran a model turn again at
/// once: with two consoles finishing the first phase together the second
/// write of the profile was refused, and a provider that kept calling the
/// phase complete was asked again without end. It is said to the operator
/// now, and the phase stays open for the next message.
async fn complete_phase(
    state: &mut learning::LearningState,
    db: &Arc<WardsonDbClient>,
    config: &mut config::SystemConfig,
    unanswered: &Unanswered,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) -> PhaseEnd {
    // Once this console has handed a soul over, the seal that stands can be
    // its own, and `seal_soul` says whose it is.
    let first = state.made_at.is_none();
    if first && before_the_seal(&state.phase) && learning::a_seal_stands(db).await.unwrap_or(false) {
        return PhaseEnd::SealedElsewhere;
    }
    let agreed = matches!(state.agreement, learning::Agreement::Given { .. });
    if agreed {
        *waiting(unanswered) = None;
    }
    match learning::handle_phase_complete(state, db, config).await {
        Ok(renamed) => {
            if let Some(new_name) = renamed {
                // Phase 2 renamed the intelligence (identity → config sync,
                // already persisted). Adopt it in the loop's working copy so
                // the later phases' prompts, the name the seal stamps and the
                // seal-time ModeChange carry it, tell the operator, and
                // refresh the console name mid-learning (the console parses
                // the `Name:` token on any ModeTransition).
                let old_name = std::mem::replace(&mut config.name, new_name);
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content: format!(
                                "Name updated: {} → {} (synced from the Phase-2 \
                                 identity; persisted to config).",
                                old_name, config.name
                            ),
                            msg_type: SystemMessageType::Info as i32,
                        }
                    )),
                })).await;
                let _ = tx.send(Ok(learning_status(OperatingMode::Learning, config, &state.phase))).await;
            }
            if !matches!(state.agreement, learning::Agreement::Asked { .. }) {
                return PhaseEnd::Advanced;
            }
            if agreed {
                send_system(tx, "What would be sealed is not what those digits were shown for. Nothing is sealed: this is how it stands now.".to_string(), SystemMessageType::Warning).await;
            }
            state.asked = true;
            *waiting(unanswered) = Some(state.clone());
            PhaseEnd::Asks { shown: false }
        }
        // The model is told with the operator's next message, and asked
        // nothing before it: a turn of the loop's own would ask one that
        // keeps calling the phase complete without end.
        Err(e) if e.is::<learning::NoDocument>() => {
            state.stays_open = e.downcast_ref::<learning::NoDocument>().map(|none| none.note().to_string());
            info!(phase = learning::phase_label(&state.phase), "the phase was called complete without its document and stays open");
            send_system(
                tx,
                format!("The phase is not complete yet: {} called it complete, and {e}. Nothing was stored. Send a message, and it is asked to write it.", config.name),
                SystemMessageType::Warning,
            )
            .await;
            PhaseEnd::Failed
        }
        Err(e) if e.is::<learning::Unfinished>() => {
            if first {
                send_system(tx, unfinished_notice(&e), SystemMessageType::Warning).await;
            }
            PhaseEnd::Unfinished
        }
        // Another console was faster: that is a seal, and no failure.
        Err(e) if e.is::<learning::SealedElsewhere>() => PhaseEnd::SealedElsewhere,
        Err(e) => {
            error!("Phase complete handling failed: {}", e);
            // One that the operator had typed the words for: they are asked again.
            let asks = matches!(state.agreement, learning::Agreement::Asked { .. });
            let what_next = if asks { "Nothing is sealed." } else { "Send a message to try again." };
            send_system(tx, format!("Error processing phase: {e}\nThe phase stays open and nothing was advanced. {what_next}"), SystemMessageType::Error).await;
            if !asks {
                return PhaseEnd::Failed;
            }
            *waiting(unanswered) = Some(state.clone());
            PhaseEnd::Asks { shown: true }
        }
    }
}

/// What one model turn of the learning loop produced.
pub(super) struct LearningAnswer {
    /// The concatenation of all `TextDelta`s: all that had arrived when the
    /// answer ended.
    pub(super) text: String,
    /// How it ended: as the provider said, by the operator's stop, or with a
    /// call that failed (the request was refused or lost, or its stream ended
    /// without a result).
    pub(super) ended: TurnOutcome,
}

/// An end that an answer is whole behind. Every other, the length limit among
/// them, decides nothing: a marker in a text that was refused or cut is not
/// the model's last word, and ends no phase here and deletes no session.
pub(super) fn answered_whole(ended: TurnOutcome) -> bool {
    matches!(ended, TurnOutcome::EndTurn | TurnOutcome::ToolUse | TurnOutcome::EarlyStop(EarlyStopReason::StopSequence))
}

/// The provider a configuration names.
fn kind_of(config: &config::SystemConfig) -> ProviderKind {
    ProviderKind::from_str(&config.api_provider).unwrap_or(ProviderKind::Anthropic)
}

/// What follows the notice of an answer that was not whole.
const PHASE_STAYS: &str = "The phase is where it was: write again to go on.";

/// The way on where writing again meets the same end: what the phase holds
/// so far goes with every message of it.
const PHASE_ANEW: &str = "/provider sets Learning Mode aside, and your next message after it begins the phase anew, without what was said in it.";

/// The same behind the seal, where only the model's last words are left
/// ([`aside`]).
const LEARNING_IS_OVER: &str = "/provider ends Learning Mode, since the soul is sealed, and your next message goes on in the session.";

/// An end whose notice offers that ([`PHASE_ANEW`]): the model cannot take what
/// was said in the phase, or cannot answer it within its limits.
pub(super) fn offers_to_begin_anew(ended: TurnOutcome) -> bool {
    matches!(ended, TurnOutcome::MaxTokens | TurnOutcome::EarlyStop(EarlyStopReason::ContextWindow | EarlyStopReason::PromptBlocked))
}

/// What the operator is told of an answer that was not whole, by how it
/// ended. A turn's own notices name `/new` and `/native context`, which are
/// not run before a session. `sealed`: the soul is, and no phase is left that
/// could begin anew.
fn not_finished_words(ended: TurnOutcome, details: Option<&crate::provider::ir::StopDetails>, provider: ProviderKind, sealed: bool) -> (SystemMessageType, String) {
    let way_on = if sealed { LEARNING_IS_OVER } else { PHASE_ANEW };
    match ended {
        TurnOutcome::MaxTokens => (SystemMessageType::Warning, format!("The answer was cut at a limit of its length. {PHASE_STAYS} Where it is cut again, {way_on}")),
        TurnOutcome::EarlyStop(EarlyStopReason::ContextWindow) => (SystemMessageType::Warning, format!("The answer was cut: the phase's conversation no longer fits the model's context window. {way_on}")),
        TurnOutcome::EarlyStop(EarlyStopReason::PromptBlocked) => {
            let reason = details.and_then(|d| d.category.as_deref()).unwrap_or("no reason given");
            (SystemMessageType::Warning, format!("Gemini blocked this message and generated nothing (block reason: {reason}). It stays in the phase's conversation, and can be blocked with your next one. {way_on}"))
        }
        _ => {
            let (kind, said) = terminal_outcome_notice(ended, details, provider).unwrap_or((SystemMessageType::Warning, "The answer was not finished.".to_string()));
            (kind, format!("{said} {PHASE_STAYS}"))
        }
    }
}

/// One model call of a learning turn, and its answer however the call
/// ended. A request that was refused or lost before its stream was an
/// error out of the loop: Learning Mode ended for that console, which went
/// on into the session loop with no session and no seal. It is a turn that
/// was cut: said, closed with its `Done`, and the phase stays open.
#[expect(clippy::too_many_arguments, reason = "the call's nine inputs, each used once; a struct would name them twice")]
async fn learning_answer(
    provider: &dyn LlmProvider,
    kind: ProviderKind,
    messages: &[ApiMessage],
    system: &SystemPromptBundle,
    tools: &ToolManifest,
    options: LlmRequestOptions,
    sealed: bool,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    stop: &mut StopCheck,
) -> LearningAnswer {
    match open_model_stream(provider, messages, system, tools, options, stop).await {
        Opened::Stream(mut brain_rx) => stream_brain_to_grpc(&mut brain_rx, tx, kind, sealed, Some(stop)).await,
        Opened::Stopped => {
            close_stopped_answer(tx, String::new()).await;
            LearningAnswer { text: String::new(), ended: TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop) }
        }
        Opened::Failed(e) => {
            error!("Brain call failed in learning: {e}");
            send_system(tx, format!("Brain error: {e}"), SystemMessageType::Error).await;
            close_cut_answer(tx, String::new()).await;
            LearningAnswer { text: String::new(), ended: TurnOutcome::EarlyStop(EarlyStopReason::CallFailed) }
        }
    }
}

/// The frames that end a learning turn the operator stopped: the `Done`
/// first, which turns the partial the operator watched into a row, then
/// the Warning under it, where "above" is true.
async fn close_stopped_answer(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, partial: String) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Done(StreamDone { full_response: partial })),
        }))
        .await;
    send_system(
        tx,
        "Turn stopped by operator — any partial response above is incomplete.".to_string(),
        SystemMessageType::Warning,
    )
    .await;
}

/// The frames that end a learning turn whose model call failed: the `Done`
/// with what had arrived, then what the operator does next.
async fn close_cut_answer(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, partial: String) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Done(StreamDone { full_response: partial })),
        }))
        .await;
    send_system(
        tx,
        "The answer was cut by a failed model call (the error is above). The phase is where it was: write again to go on, or change the provider first with /provider."
            .to_string(),
        SystemMessageType::Warning,
    )
    .await;
}

/// What a learning turn leaves in the conversation history, and whether it
/// ends the phase.
///
/// The marker `[PHASE_COMPLETE]` never goes into the history. A model may
/// send it alone, and an empty assistant message is rejected by the API: such
/// an answer is written as [`PHASE_COMPLETE_MARKER`]. One that ended
/// otherwise than of the model's own accord ends no phase, whatever had
/// arrived of it, and is marked as the operational loop marks one; so is one
/// without a word and without the marker.
///
/// [`PHASE_COMPLETE_MARKER`]: crate::sessions::model_view::PHASE_COMPLETE_MARKER
pub(super) fn learning_turn_outcome(answer: &LearningAnswer) -> (String, bool) {
    let clean = answer.text.replace("[PHASE_COMPLETE]", "").trim().to_string();
    let phase_complete = answered_whole(answer.ended) && answer.text.contains("[PHASE_COMPLETE]");
    if phase_complete && clean.is_empty() {
        return (crate::sessions::model_view::PHASE_COMPLETE_MARKER.to_string(), true);
    }
    (final_assistant_text(&clean, &[], answer.ended), phase_complete)
}

/// Stream a provider response to gRPC for the learning loop, return
/// the full response text (concatenation of all `TextDelta`s) and how it
/// ended. An end that leaves the answer less than whole is said to the
/// operator, with what there is to do about it (`sealed`:
/// [`not_finished_words`]).
pub(super) async fn stream_brain_to_grpc(
    brain_rx: &mut BoxStream<'static, StreamEvent>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    provider: crate::provider::ProviderKind,
    sealed: bool,
    mut stop: Option<&mut StopCheck>,
) -> LearningAnswer {
    let mut full_response = String::new();
    let mut first_token = true;

    loop {
        // Same stop-aware receive as collect_response: on operator stop,
        // abandon the stream (dropping it exits the provider pump and
        // severs the connection), surface the notice + Done so the client
        // animation terminates, and hand the partial back to the learning
        // loop — which simply waits for the operator's next message.
        let event = match stop.as_deref_mut() {
            Some(check) => {
                tokio::select! {
                    ev = brain_rx.next() => ev,
                    _ = check.triggered() => {
                        close_stopped_answer(tx, full_response.clone()).await;
                        return LearningAnswer { text: full_response, ended: TurnOutcome::EarlyStop(EarlyStopReason::OperatorStop) };
                    }
                }
            }
            None => brain_rx.next().await,
        };
        let Some(event) = event else { break };
        match event {
            StreamEvent::TextDelta(text) => {
                if first_token {
                    let _ = tx.send(Ok(ConversationResponse {
                        response_type: Some(conversation_response::ResponseType::Thinking(
                            ThinkingState { is_thinking: false, name: String::new(), current_tool: String::new() }
                        )),
                    })).await;
                    first_token = false;
                }
                full_response.push_str(&text);
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::Token(
                        StreamToken { text }
                    )),
                })).await;
            }
            StreamEvent::Error(err) => {
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::System(
                        SystemMessage {
                            content: format!("Brain error: {}", err),
                            msg_type: SystemMessageType::Error as i32,
                        }
                    )),
                })).await;
            }
            StreamEvent::Complete(turn) => {
                // Use the assembled turn for the Done payload — this is
                // the equivalent of the pre-refactor `Done(full)` event.
                let full = if full_response.is_empty() {
                    turn_text(&turn)
                } else {
                    full_response.clone()
                };
                let clean = full.replace("[PHASE_COMPLETE]", "").trim().to_string();
                let _ = tx.send(Ok(ConversationResponse {
                    response_type: Some(conversation_response::ResponseType::Done(
                        StreamDone { full_response: clean }
                    )),
                })).await;
                if full_response.is_empty() {
                    full_response = full;
                }
                // A stream the server closed before it said why the model
                // stopped is no whole answer: its `Done` is out, the
                // operator is told, and the phase stays where it was, as
                // after a failed call.
                if turn.outcome == TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded) {
                    send_system(
                        tx,
                        "The answer was cut: the model server closed the stream before it was finished. The phase is where it was: write again to go on."
                            .to_string(),
                        SystemMessageType::Warning,
                    )
                    .await;
                    return LearningAnswer { text: full_response, ended: turn.outcome };
                }
                // A reply whose visible text was the rest of the model's
                // reasoning is no answer either: its `Done` showed the
                // text, none of it is kept, and the phase stays.
                if turn.outcome == TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled) {
                    send_system(
                        tx,
                        "The answer was cut: the model server ended the model's reasoning before the model did, so the text above is the rest of that reasoning. None of it is kept, and the phase is where it was: write again to go on."
                            .to_string(),
                        SystemMessageType::Warning,
                    )
                    .await;
                    return LearningAnswer { text: String::new(), ended: turn.outcome };
                }
                // Refused, blocked, at the length limit, at the end of the
                // context window: said, and the phase stays. An answer
                // without a word is said too, or the operator waits for one
                // that came.
                if !answered_whole(turn.outcome) {
                    let (kind, said) = not_finished_words(turn.outcome, turn.stop_details.as_ref(), provider, sealed);
                    send_system(tx, said, kind).await;
                } else if full_response.trim().is_empty() {
                    send_system(tx, format!("The model answered without a word. {PHASE_STAYS}"), SystemMessageType::Warning).await;
                }
                // A provider's last event. Reading on waited for the stream
                // to close with the stop still armed, and a stop in that
                // window sent a second `Done`.
                return LearningAnswer { text: full_response, ended: turn.outcome };
            }
            StreamEvent::BlockComplete => {}
            StreamEvent::ReasoningDelta(text) => {
                // Forward to the expression panel via the dedicated
                // ReasoningDelta proto frame. CRITICAL: must NOT append
                // to `full_response` (would persist to session history)
                // and must NOT toggle `is_thinking: false` (the typing
                // indicator stays gated on real text deltas, not
                // reasoning).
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
        }
    }

    // The stream ended without its result (the error was shown as it
    // arrived): no `Done` went out, and the client waited on. The partial is
    // closed as a row, without the phase's marker.
    let partial = full_response.replace("[PHASE_COMPLETE]", "").trim().to_string();
    close_cut_answer(tx, partial).await;
    LearningAnswer { text: full_response, ended: TurnOutcome::EarlyStop(EarlyStopReason::CallFailed) }
}

/// Save learning conversation history to WardSONDB
pub(super) async fn save_learning_history(db: &Arc<WardsonDbClient>, history: &[Message]) -> anyhow::Result<()> {
    let collection = "sessions.learning.history";
    if !db.collection_exists(collection).await? {
        db.create_collection(collection).await?;
    }
    let now = chrono::Utc::now().to_rfc3339();
    let doc = serde_json::json!({
        "_id": "learning",
        "turns": history,
        "completed_at": &now,
    });
    match db.write(collection, &doc).await {
        Ok(_) => {}
        Err(_) => { let _ = db.update(collection, "learning", &doc).await; }
    }

    // Create meta entry so learning session appears in /sessions listing
    let meta_collection = "sessions.learning.meta";
    if !db.collection_exists(meta_collection).await? {
        db.create_collection(meta_collection).await?;
    }
    let meta = serde_json::json!({
        "_id": "learning",
        "name": "learning",
        "state": "Closed",
        "created_at": &now,
        "last_active": &now,
    });
    match db.write(meta_collection, &meta).await {
        Ok(_) => Ok(()),
        Err(_) => db.update(meta_collection, "learning", &meta).await,
    }
}

// ── NATIVE-TOOLS-01 helpers ──

#[cfg(test)]
mod loop_tests {
    //! The learning loop itself, between a provider and a database that are
    //! mocks: what it asks the model, what it writes, what it tells the
    //! client. The provider is the LM Studio preset pointed at a mock that
    //! answers a stream; the database answers 404 to what a test did not
    //! mount, which is "no such document" and "no seal".
    use super::*;
    use crate::config::tests_support::minimal_cfg;
    use embra_common::proto::brain::conversation_response::ResponseType;
    use serde_json::json;
    use std::time::Duration;
    use tokio_stream::wrappers::ReceiverStream;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A model's answer as the OpenAI-compatible stream carries it.
    fn answer(text: &str) -> ResponseTemplate {
        ends(text, "stop")
    }

    /// One that ends for the reason `why`.
    fn ends(text: &str, why: &str) -> ResponseTemplate {
        let chunk = |delta: serde_json::Value, finish: Option<&str>| {
            let frame = json!({
                "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            });
            format!("data: {frame}\n\n")
        };
        let body = format!("{}{}data: [DONE]\n\n", chunk(json!({"content": text}), None), chunk(json!({}), Some(why)));
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }

    /// An answer that calls the phase complete with `document`.
    fn completes_with(document: &str) -> ResponseTemplate {
        answer(&format!("Noted.\n```json\n{document}\n```\n[PHASE_COMPLETE]"))
    }

    fn stored(doc: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "data": doc, "meta": {}}))
    }

    /// One console in Learning Mode: what it sends, what it is sent, and
    /// the loop's task.
    struct Console {
        say: mpsc::Sender<Result<ConversationRequest, Status>>,
        frames: mpsc::Receiver<Result<ConversationResponse, Status>>,
        task: tokio::task::JoinHandle<anyhow::Result<LearningEnd>>,
        machine: Machine,
    }

    /// What the consoles of one machine share.
    #[derive(Clone)]
    struct Machine {
        /// Its stage, which wakes every console that waits in a loop of its own.
        stage: Arc<watch::Sender<i32>>,
        gate: Arc<turn_gate::TurnGate>,
        /// Its question before the seal, while it has no answer.
        unanswered: Arc<Unanswered>,
    }

    impl Machine {
        fn new() -> Self {
            Machine { stage: Arc::new(watch::channel(OperatingMode::Learning as i32).0), gate: turn_gate::TurnGate::new(), unanswered: Arc::default() }
        }
    }

    /// The configuration of a machine whose provider is `provider`.
    fn speaks_to(provider: &MockServer) -> config::SystemConfig {
        let mut config = minimal_cfg();
        config.api_provider = "lm_studio".into();
        config.openai_compat.lm_studio_endpoint = provider.uri();
        config.openai_compat.lm_studio_model = "scripted".into();
        config
    }

    impl Console {
        fn attach(provider: &MockServer, db: &MockServer) -> Self {
            Self::attach_with(speaks_to(provider), db)
        }

        fn attach_with(config: config::SystemConfig, db: &MockServer) -> Self {
            Self::attach_to(config, db, &Machine::new())
        }

        /// One more console of `machine`.
        fn attach_to(config: config::SystemConfig, db: &MockServer, machine: &Machine) -> Self {
            let (machine, its) = (machine.clone(), machine.clone());
            let db = Arc::new(WardsonDbClient::from_url(&db.uri()));
            let (say, said) = mpsc::channel(8);
            let (tx, frames) = mpsc::channel(256);
            let task = tokio::spawn(async move {
                let mut incoming = ReceiverStream::new(said);
                let in_turn = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let (stop_tx, stop_rx) = watch::channel(0u64);
                let commands = SetupCommands::for_a_test(&tx);
                let ended = run_learning_loop(
                    &mut incoming,
                    &db,
                    &config,
                    "k",
                    &its.stage,
                    TurnStop { gate: &its.gate, in_turn: &in_turn, stop_rx: &stop_rx },
                    &commands,
                    &its.unanswered,
                )
                .await;
                drop(stop_tx);
                ended
            });
            Console { say, frames, task, machine }
        }

        async fn message(&self, text: &str) {
            self.typed(text, false).await;
        }

        /// A message, or what was typed under a mask.
        async fn typed(&self, text: &str, secret_answer: bool) {
            let request = ConversationRequest {
                request_type: Some(conversation_request::RequestType::UserMessage(UserMessage {
                    content: text.to_string(),
                    secret_answer,
                    ..Default::default()
                })),
            };
            self.say.send(Ok(request)).await.expect("the loop reads its console");
        }

        async fn command(&self, command: &str) {
            let typed = SlashCommand { command: command.to_string(), args: String::new() };
            let request = ConversationRequest { request_type: Some(conversation_request::RequestType::SlashCommand(typed)) };
            self.say.send(Ok(request)).await.expect("the loop reads its console");
        }

        /// The frames up to and including the first one `wanted` accepts.
        async fn until(&mut self, what: &str, wanted: impl Fn(&ResponseType) -> bool) -> Vec<ResponseType> {
            let mut seen = Vec::new();
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(10), self.frames.recv())
                    .await
                    .unwrap_or_else(|_| panic!("no {what} within 10 s; the frames so far: {seen:?}"))
                    .unwrap_or_else(|| panic!("the stream ended before {what}; the frames so far: {seen:?}"))
                    .expect("a frame")
                    .response_type
                    .expect("a typed frame");
                let found = wanted(&frame);
                seen.push(frame);
                if found {
                    return seen;
                }
            }
        }

        /// The question before the seal: what stands on the console ahead
        /// of it, and the words that seal.
        async fn asked_to_seal(&mut self) -> (Vec<ResponseType>, String) {
            let mut frames = self.until("the question before the seal", |f| matches!(f, ResponseType::Setup(_))).await;
            let Some(ResponseType::Setup(asked)) = frames.pop() else { unreachable!() };
            // No option to choose: nothing seals by a key that scrolls.
            assert!(asked.field_type == SetupFieldType::Text as i32 && asked.options.is_empty() && asked.default_value.is_empty(), "{asked:?}");
            assert!(asked.prompt.starts_with("Seal '") && asked.prompt.contains("The soul seal is IRREVERSIBLE."), "{}", asked.prompt);
            let words = asked.prompt.split("To seal it, type: ").nth(1).and_then(|rest| rest.split(" —").next()).expect("the words").to_string();
            (frames, words)
        }

        /// The console goes away; how the loop ended.
        async fn detach(self) -> anyhow::Result<LearningEnd> {
            drop(self.say);
            tokio::time::timeout(Duration::from_secs(10), self.task).await.expect("the loop ends").expect("no panic")
        }
    }

    fn system(frame: &ResponseType, kind: SystemMessageType, part: &str) -> bool {
        matches!(frame, ResponseType::System(m) if m.msg_type == kind as i32 && m.content.contains(part))
    }

    const SOUL: &str = "soul.invariant";

    /// A machine whose profile and identity are stored: a console begins at
    /// the soul.
    async fn at_the_soul() -> (MockServer, crate::db::mem::MemDb) {
        let (server, mem, _db) = crate::db::mem::MemDb::start().await;
        mem.put("memory.user", json!({"_id": "user", "name": "Operator"}));
        mem.put("memory.identity", json!({"_id": "identity", "name": "Embra", "personality": "Steady.", "traits": ["curious"], "voice": "plain"}));
        mem.make("memory.edges");
        (server, mem)
    }

    /// A model that answers with `replies`, one after the other.
    async fn says(replies: &[&str]) -> MockServer {
        let provider = MockServer::start().await;
        for reply in replies {
            Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answer(reply)).up_to_n_times(1).mount(&provider).await;
        }
        provider
    }

    /// A soul with one value, as a model writes it.
    fn a_soul(value: &str) -> String {
        format!("```json\n{{\"purpose\": \"To keep the light on.\", \"values\": [\"{value}\"]}}\n```")
    }

    fn the_values_sealed(mem: &crate::db::mem::MemDb) -> Vec<String> {
        let nodes = |soul: &serde_json::Value| crate::identity_graph::format::parse_sealed(&soul["soul"]).expect("a graph").nodes;
        mem.docs(SOUL).iter().flat_map(nodes).filter(|node| node.node_type == "value").map(|node| node.text).collect()
    }

    /// What a request ends on: the operator's words, and what stands before them.
    fn last_words(request: &serde_json::Value) -> String {
        request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string()
    }

    async fn asked(provider: &MockServer) -> Vec<serde_json::Value> {
        provider
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).expect("a JSON request"))
            .collect()
    }

    /// The loop of 2026-11-14. A completion that failed fell back into the
    /// loop, which sent the kickoff and asked the model again at once; a
    /// provider that calls the phase complete each time was asked 3,742
    /// times in forty seconds. The failure is said to the operator, nothing
    /// is asked until the operator writes, and the message that follows is
    /// one turn in the same phase.
    #[tokio::test]
    async fn a_phase_that_cannot_be_completed_waits_for_the_operator_and_asks_the_model_nothing() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completes_with(r#"{"name": "Operator"}"#))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        Mock::given(method("GET")).and(path("/memory.user")).respond_with(ResponseTemplate::new(200)).mount(&db).await;
        Mock::given(method("POST"))
            .and(path("/memory.user/docs"))
            .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
            .mount(&db)
            .await;
        let mut console = Console::attach(&provider, &db);

        let frames = console.until("the failure", |f| system(f, SystemMessageType::Error, "Error processing phase")).await;
        let ResponseType::System(said) = frames.last().unwrap() else { unreachable!() };
        assert!(said.content.contains("503") && said.content.contains("Send a message to try again"), "{}", said.content);
        assert!(
            !frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to")),
            "a phase that did not advance is not announced as one that did: {frames:?}"
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(asked(&provider).await.len(), 1, "the kickoff's turn and no other");

        console.message("try again").await;
        console.until("the second failure", |f| system(f, SystemMessageType::Error, "Error processing phase")).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let requests = asked(&provider).await;
        assert_eq!(requests.len(), 2, "one more turn, for the operator's message");
        // The same phase's conversation: the kickoff once, then the answer
        // and the operator's message.
        let texts: Vec<&str> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(texts, [learning::phase_kickoff(&learning::LearningPhase::UserConfiguration).as_str(), "try again"]);

        console.detach().await.expect("a console that goes away ends the loop without an error");
    }

    /// A model that calls a phase complete without having written its
    /// document: a weak one forgets it, and an identity phase or a soul
    /// phase went on with whatever JSON stood in the conversation. The
    /// phase stays open, the operator is told, and the model is asked
    /// nothing until the operator writes. It reads then what is missing, in
    /// front of the operator's words, and once.
    #[tokio::test]
    async fn a_phase_called_complete_without_its_document_stays_open_and_the_model_is_told() {
        let provider = MockServer::start().await;
        let turn = |template: ResponseTemplate| {
            Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(template).up_to_n_times(1)
        };
        turn(answer("Noted, all of it. [PHASE_COMPLETE]")).mount(&provider).await;
        turn(answer("Which one do you mean?")).mount(&provider).await;
        turn(completes_with(r#"{"name": "Operator"}"#)).mount(&provider).await;
        turn(answer("What would you like me to be called?")).mount(&provider).await;
        let (_server, mem, database) = crate::db::mem::MemDb::start().await;
        drop(database);
        let mut console = Console::attach(&provider, &_server);

        let frames = console.until("the notice", |f| system(f, SystemMessageType::Warning, "The phase is not complete yet")).await;
        let ResponseType::System(said) = frames.last().unwrap() else { unreachable!() };
        assert!(said.content.contains("the operator's profile") && said.content.contains("Send a message"), "{}", said.content);
        assert!(!frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to") || system(f, SystemMessageType::Error, "")), "{frames:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(asked(&provider).await.len(), 1, "the kickoff's turn and no other");

        console.message("go on").await;
        console.until("the question", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("Which one"))).await;
        console.message("the profile").await;
        console.until("the next phase", |f| system(f, SystemMessageType::Info, "advancing to: Identity Formation")).await;
        assert_eq!(mem.docs("memory.user")[0]["name"], "Operator");
        console.until("its first answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("called"))).await;

        let requests = asked(&provider).await;
        assert_eq!(last_words(&requests[1]), format!("{}\n\ngo on", learning::NoDocument::Unwritten("").note()));
        assert_eq!(last_words(&requests[2]), "the profile", "said once");
        console.detach().await.expect("the loop went on");
    }

    /// A provider that cannot be built ends the loop with an error that
    /// names it, before anything is asked or written. The console is told
    /// what helps: it stays without a turn until a soul is sealed.
    #[tokio::test]
    async fn a_provider_that_cannot_be_built_is_named_to_the_console() {
        let (_server, mem, database) = crate::db::mem::MemDb::start().await;
        drop(database);
        let nowhere = MockServer::start().await;
        let mut config = minimal_cfg();
        config.api_provider = "lm_studio".into();
        config.openai_compat.lm_studio_endpoint = nowhere.uri();
        config.openai_compat.lm_studio_model = String::new();
        let console = Console::attach_with(config, &_server);
        let ended = tokio::time::timeout(Duration::from_secs(10), console.task).await.expect("the loop ends").unwrap().unwrap_err();
        let notice = learning_failed_notice(&ended);
        assert!(notice.contains(&ended.to_string()) && notice.contains("LM Studio") && notice.contains("/provider --setup"), "{notice}");
        assert!(asked(&nowhere).await.is_empty() && mem.docs("memory.user").is_empty());
    }

    /// A learning turn's call is refused before any stream. On Gemini and
    /// the local presets that was an error out of the loop: Learning Mode
    /// ended for this console, which went on into the session loop with no
    /// session and no seal. The failure is said, the phase stays where it
    /// was, and the operator's next message is one more turn of it, sent
    /// the cut as a note and never as a reply of the model's own.
    #[tokio::test]
    async fn a_learning_call_that_fails_ends_no_phase_and_keeps_the_loop() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("no such model"))
            .up_to_n_times(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(answer("What would you like me to be called?"))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        let mut console = Console::attach(&provider, &db);

        let frames = console.until("the cut turn's Done", |f| matches!(f, ResponseType::Done(_))).await;
        assert!(frames.iter().any(|f| system(f, SystemMessageType::Error, "HTTP 400")), "{frames:?}");
        console.until("the notice", |f| system(f, SystemMessageType::Warning, "failed model call")).await;

        console.message("hello again").await;
        let frames = console
            .until("the answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("called")))
            .await;
        assert!(
            !frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to")),
            "a cut turn ends no phase: {frames:?}"
        );
        let requests = asked(&provider).await;
        assert_eq!(requests.len(), 2, "the kickoff's turn, and the operator's");
        let sent: Vec<(&str, &str)> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] != "system")
            .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
            .collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let kickoff = learning::phase_kickoff(&learning::LearningPhase::UserConfiguration);
        assert_eq!(
            sent[0],
            (
                "user",
                format!("{kickoff}\n\n{}\n\nhello again", crate::sessions::model_view::CALL_FAILED_NOTE).as_str()
            )
        );

        console.detach().await.expect("the loop went on, and ends when its console goes");
    }

    /// What was typed for a question of the setup that is over by the time
    /// it arrives (a key, a passphrase) is no line of the learning
    /// conversation: the console is told so, and the model never reads it.
    #[tokio::test]
    async fn a_secret_that_comes_late_is_no_line_of_the_learning_conversation() {
        let provider = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answer("What would you like me to be called?")).mount(&provider).await;
        let db = MockServer::start().await;
        let mut console = Console::attach(&provider, &db);
        let asks = |f: &ResponseType| matches!(f, ResponseType::Done(d) if d.full_response.contains("called"));
        console.until("the first question", asks).await;

        console.typed("made-up-value-0123", true).await;
        console.until("the refusal", |f| system(f, SystemMessageType::Warning, crate::grpc_service::questions::SECRET_NOT_SENT)).await;
        console.message("Call yourself Atlas").await;
        console.until("the next question", asks).await;

        let requests = asked(&provider).await;
        assert_eq!(requests.len(), 2, "the kickoff's turn, and the operator's one message");
        let sent = requests[1].to_string();
        assert!(sent.contains("Call yourself Atlas") && !sent.contains("made-up-value"), "{sent}");
        console.detach().await.expect("the loop went on");
    }

    /// An answer whose stream the server closes before it says why the
    /// model stopped: no finish reason and no `[DONE]`. It came back as a
    /// whole answer, and its marker ended the phase from half a reply. It is
    /// a cut answer: closed with its `Done`, said, and the phase stays open.
    #[tokio::test]
    async fn a_learning_answer_whose_stream_just_ends_ends_no_phase() {
        let provider = MockServer::start().await;
        let partial = json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "Noted. [PHASE_COMPLETE]"}, "finish_reason": null}],
        });
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(format!("data: {partial}\n\n"), "text/event-stream"))
            .up_to_n_times(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(answer("What would you like me to be called?"))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        let mut console = Console::attach(&provider, &db);

        let frames = console.until("the notice", |f| system(f, SystemMessageType::Warning, "closed the stream")).await;
        assert_eq!(
            frames.iter().filter(|f| matches!(f, ResponseType::Done(_))).count(),
            1,
            "the answer's own Done, and no second one: {frames:?}"
        );
        assert!(frames.iter().any(|f| matches!(f, ResponseType::Done(d) if d.full_response == "Noted.")), "{frames:?}");
        assert!(
            !frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to")
                || system(f, SystemMessageType::Error, "Error processing phase")),
            "an answer that was cut completes no phase: {frames:?}"
        );

        console.message("go on").await;
        console.until("the answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("called"))).await;
        let requests = asked(&provider).await;
        let replies: Vec<&str> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(replies, [format!("Noted.\n\n{}", crate::sessions::model_view::CALL_FAILED_SUFFIX).as_str()]);

        console.detach().await.expect("the loop went on, and ends when its console goes");
    }

    /// An answer that is cut inside its stream after the marker that ends
    /// a phase had arrived. A cut answer decides nothing: it completed the
    /// phase from a partial.
    #[tokio::test]
    async fn a_learning_answer_cut_in_its_stream_ends_no_phase() {
        let provider = MockServer::start().await;
        let partial = json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "Noted. [PHASE_COMPLETE]"}, "finish_reason": null}],
        });
        let broken = format!("data: {partial}\n\ndata: {}\n\n", json!({"error": {"message": "the slot was lost"}}));
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(broken, "text/event-stream"))
            .up_to_n_times(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(answer("What would you like me to be called?"))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        let mut console = Console::attach(&provider, &db);

        let frames = console.until("the notice", |f| system(f, SystemMessageType::Warning, "failed model call")).await;
        assert!(frames.iter().any(|f| system(f, SystemMessageType::Error, "the slot was lost")), "{frames:?}");
        assert!(
            frames.iter().any(|f| matches!(f, ResponseType::Done(d) if d.full_response == "Noted.")),
            "the partial is closed as a row, without the marker: {frames:?}"
        );
        assert!(
            !frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to")
                || system(f, SystemMessageType::Error, "Error processing phase")),
            "a cut answer completes no phase: {frames:?}"
        );

        console.message("go on").await;
        console.until("the answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("called"))).await;
        let requests = asked(&provider).await;
        let replies: Vec<&str> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(replies, [format!("Noted.\n\n{}", crate::sessions::model_view::CALL_FAILED_SUFFIX).as_str()]);

        console.detach().await.expect("the loop went on");
    }

    /// Two consoles finish the first phase together: the web console keeps
    /// a console of its own attached beside a chat client. The second one's
    /// profile is refused by the store as a conflict; it adopts the stored
    /// one and goes on to the next phase, with no error and nothing
    /// written over.
    #[tokio::test]
    async fn a_console_that_finishes_a_phase_second_adopts_the_first_ones_document() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completes_with(r#"{"name": "Second Console"}"#))
            .up_to_n_times(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(answer("What would you like me to be called?"))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        Mock::given(method("GET")).and(path("/memory.user")).respond_with(ResponseTemplate::new(200)).mount(&db).await;
        Mock::given(method("POST"))
            .and(path("/memory.user/docs"))
            .respond_with(ResponseTemplate::new(409).set_body_json(json!({
                "error": {"code": "DOCUMENT_CONFLICT", "message": "Document conflict: Document already exists: user"},
                "meta": {}, "ok": false,
            })))
            .expect(1)
            .mount(&db)
            .await;
        // Absent when the loop starts (the first console has not written it
        // yet), there when this console's own write is refused.
        Mock::given(method("GET"))
            .and(path("/memory.user/docs/user"))
            .respond_with(ResponseTemplate::new(404))
            .up_to_n_times(1)
            .mount(&db)
            .await;
        Mock::given(method("GET"))
            .and(path("/memory.user/docs/user"))
            .respond_with(stored(json!({"_id": "user", "name": "First Console"})))
            .mount(&db)
            .await;
        Mock::given(method("PUT")).and(path("/memory.user/docs/user")).respond_with(stored(json!({}))).expect(0).mount(&db).await;
        let mut console = Console::attach(&provider, &db);

        let frames = console
            .until("the next phase's first answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("called")))
            .await;
        assert!(frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to: Identity Formation")), "{frames:?}");
        assert!(
            !frames.iter().any(|f| matches!(f, ResponseType::System(m) if m.msg_type == SystemMessageType::Error as i32)),
            "a document another console stored is no failure: {frames:?}"
        );
        // The next phase is built on the profile that is stored.
        let requests = asked(&provider).await;
        assert_eq!(requests.len(), 2);
        let prompt = requests[1]["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.contains("First Console") && !prompt.contains("Second Console"), "{prompt}");

        console.detach().await.unwrap();
        db.verify().await;
    }

    /// A console that closes its stream in Learning Mode has completed
    /// nothing. The loop used to end the same way as after a seal, and its
    /// caller went on: "Learning Mode complete" in the log, and session
    /// `main` made with no soul sealed.
    #[tokio::test]
    async fn a_console_that_leaves_learning_mode_has_left_and_has_sealed_nothing() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(answer("What would you like me to be called?"))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        let mut console = Console::attach(&provider, &db);
        console.until("the kickoff's answer", |f| matches!(f, ResponseType::Done(_))).await;

        assert_eq!(console.detach().await.expect("no error"), LearningEnd::ConsoleLeft);
    }

    /// A provider that refuses every call holds no console in Learning Mode:
    /// `/provider` sets it aside, with nothing stored and no model asked. A
    /// soul that was sealed by then stays sealed, and Learning Mode ends as
    /// it does with the model's last words.
    #[tokio::test]
    async fn provider_sets_learning_mode_aside_where_every_call_is_refused() {
        let provider = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(401).set_body_string("revoked")).mount(&provider).await;
        let db = MockServer::start().await;
        let mut console = Console::attach(&provider, &db);
        console.until("the refusal", |f| system(f, SystemMessageType::Error, "Brain error")).await;
        console.message("Are you there?").await;
        console.until("the next refusal", |f| system(f, SystemMessageType::Error, "Brain error")).await;
        let asked_by_then = asked(&provider).await.len();
        console.command("/provider").await;
        let ended = tokio::time::timeout(Duration::from_secs(10), console.task).await.expect("the loop ends").unwrap().unwrap();
        assert_eq!((ended, asked(&provider).await.len()), (LearningEnd::Aside, asked_by_then));
        let writes = |r: &wiremock::Request| r.method.as_str() != "GET" && !r.url.path().ends_with("/query");
        assert!(!db.received_requests().await.unwrap().iter().any(writes), "nothing is written");

        let state = |phase| learning::LearningState { phase, ..learning::LearningState::new() };
        let (tx, mut frames) = mpsc::channel(8);
        let (stage, woken) = watch::channel(OperatingMode::Learning as i32);
        let db = Arc::new(WardsonDbClient::from_url(&db.uri()));
        for (phase, end) in [
            (learning::LearningPhase::UserConfiguration, LearningEnd::Aside),
            (learning::LearningPhase::SoulDefinition, LearningEnd::Aside),
            (learning::LearningPhase::Confirmation, LearningEnd::Sealed),
        ] {
            assert_eq!(aside(&state(phase), &db, &tx, &minimal_cfg(), &stage).await, end);
            let told = matches!(frames.try_recv(), Ok(Ok(ConversationResponse { response_type: Some(ResponseType::ModeChange(m)) })) if m.to_mode == OperatingMode::Operational as i32);
            assert_eq!((told, *woken.borrow() == OperatingMode::Operational as i32), (end == LearningEnd::Sealed, end == LearningEnd::Sealed));
        }
    }

    /// `/provider` at one console changes the model for every console in
    /// Learning Mode: the next message of another one goes to the model that
    /// is stored by then, and its status line names it. It went to the one
    /// the loop began with, which had refused.
    #[tokio::test]
    async fn a_message_goes_to_the_model_that_is_stored_by_then() {
        let (refuses, works, db) = (MockServer::start().await, MockServer::start().await, MockServer::start().await);
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(401).set_body_string("revoked")).mount(&refuses).await;
        Mock::given(method("POST")).respond_with(answer("Who are you?")).mount(&works).await;
        let mut console = Console::attach(&refuses, &db);
        console.until("the refusal", |f| system(f, SystemMessageType::Error, "Brain error")).await;

        let mut stored_now = speaks_to(&works);
        stored_now.openai_compat.lm_studio_model = "another".into();
        stored_now.name = "a name of the stored one".into();
        let mut doc = serde_json::to_value(&stored_now).unwrap();
        doc["_id"] = json!("config");
        Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(stored(doc)).mount(&db).await;
        console.message("Are you there?").await;
        let frames = console.until("the answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("Who are you?"))).await;
        let status = frames.iter().find_map(|f| match f {
            ResponseType::ModeChange(m) => Some(m.message.clone()),
            _ => None,
        });
        let status = status.expect("the status line changes");
        assert!(status.contains("Brain: another") && !status.contains("a name of the stored one"), "{status}");
        assert_eq!((asked(&refuses).await.len(), asked(&works).await.len()), (1, 1));
        console.detach().await.unwrap();
    }

    /// Another console seals the soul while this one is in a turn of a
    /// phase before the seal. The answer that calls the phase complete
    /// writes nothing; this console announces the sealed soul and hands
    /// off, as it does when it is woken while it waits.
    #[tokio::test]
    async fn a_console_behind_another_ones_seal_writes_nothing_and_hands_off() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(completes_with(r#"{"name": "Operator"}"#))
            .mount(&provider)
            .await;
        let db = MockServer::start().await;
        // Unsealed at the loop's two reads before the turn, sealed after it.
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(404)).up_to_n_times(2).mount(&db).await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(ResponseTemplate::new(200)).mount(&db).await;
        Mock::given(method("POST")).and(path("/soul.invariant/query")).respond_with(stored(json!([{"_id": "soul"}]))).mount(&db).await;
        // The profile's write would go through, were it made.
        Mock::given(method("GET")).and(path("/memory.user")).respond_with(ResponseTemplate::new(200)).mount(&db).await;
        Mock::given(method("POST")).and(path("/memory.user/docs")).respond_with(stored(json!({"_id": "user"}))).expect(0).mount(&db).await;
        let mut console = Console::attach(&provider, &db);

        let frames = console
            .until("the hand-off", |f| matches!(f, ResponseType::ModeChange(m) if m.to_mode == OperatingMode::Operational as i32))
            .await;
        assert!(
            !frames.iter().any(|f| matches!(f, ResponseType::System(m) if m.msg_type == SystemMessageType::Error as i32)),
            "{frames:?}"
        );
        let ended = tokio::time::timeout(Duration::from_secs(10), console.task).await.expect("the loop ends").unwrap().unwrap();
        assert_eq!(ended, LearningEnd::SealedElsewhere(NOT_SEALED_HERE), "a seal made elsewhere is a seal: this console goes on into its session");
        assert_eq!(asked(&provider).await.len(), 1);
        db.verify().await;
    }

    /// Another console sealed the soul and went, and nobody woke this one.
    /// What its operator writes next is none of Learning Mode's: the seal is
    /// looked for before the message, which goes to no model, and the console
    /// is told so and hands off.
    #[tokio::test]
    async fn a_message_behind_another_ones_seal_goes_to_no_model() {
        let (server, mem, _db) = crate::db::mem::MemDb::start().await;
        let provider = MockServer::start().await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answer("Who are you?")).mount(&provider).await;
        let mut console = Console::attach(&provider, &server);
        console.until("the first question", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("Who"))).await;

        mem.put("soul.invariant", json!({"_id": "soul", "purpose": "to be there"}));
        console.message("My name is Wren").await;

        console.until("the hand-off", |f| matches!(f, ResponseType::ModeChange(m) if m.to_mode == OperatingMode::Operational as i32)).await;
        let ended = tokio::time::timeout(Duration::from_secs(10), console.task).await.expect("the loop ends").unwrap().unwrap();
        assert_eq!(ended, LearningEnd::SealedElsewhere(SENT_TO_NO_MODEL));
        assert_eq!(asked(&provider).await.len(), 1);
    }

    /// What a phase left is read before a phase begins. Where that read
    /// fails, no phase was "not done": it would be held again, and at its end
    /// the stored document stands and the new answers are nowhere. The
    /// console is told, and the next try goes on where the last one stopped.
    #[tokio::test]
    async fn a_phase_that_was_done_is_not_begun_again_for_a_read_that_failed() {
        for (unread, phase) in [("memory.user", "Identity Formation"), ("memory.identity", "Soul Definition")] {
            let (server, mem, _db) = crate::db::mem::MemDb::start().await;
            mem.put("memory.user", json!({"_id": "user", "name": "Operator"}));
            if unread == "memory.identity" {
                mem.put("memory.identity", json!({"_id": "identity", "name": "Embra", "traits": ["curious"]}));
            }
            mem.fail(unread, true);
            let provider = MockServer::start().await;
            Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answer("Go on.")).mount(&provider).await;

            let refused = Console::attach(&provider, &server).detach().await.unwrap_err();
            assert!(refused.to_string().starts_with("what was learned before could not be read ("), "{refused}");
            assert!(asked(&provider).await.is_empty(), "{unread}: no phase was begun");

            mem.fail(unread, false);
            let mut console = Console::attach(&provider, &server);
            let frames = console.until("the phase", |f| matches!(f, ResponseType::ModeChange(_))).await;
            assert!(matches!(frames.last(), Some(ResponseType::ModeChange(m)) if m.message.contains(phase)), "{unread}: {frames:?}");
            console.detach().await.unwrap();
        }
    }

    fn shown(frames: &[ResponseType]) -> &str {
        match frames.last() {
            Some(ResponseType::System(shown)) if shown.content.contains("Nothing is sealed yet") => &shown.content,
            _ => panic!("what would be sealed is not shown: {frames:?}"),
        }
    }

    fn says_done(part: &'static str) -> impl Fn(&ResponseType) -> bool {
        move |f| matches!(f, ResponseType::Done(d) if d.full_response.contains(part))
    }

    /// The model's word that the operator agreed seals nothing. They are shown
    /// what would be sealed, the identity with the soul, and it is sealed once
    /// they type the words that were made for it. Here the model ends the phase
    /// behind a change that the operator turned down, without writing the
    /// former version again: the change would have been sealed. The words of
    /// one version seal no other, also where they arrive late.
    #[tokio::test]
    async fn a_soul_is_sealed_on_the_operators_own_word_and_never_on_the_models() {
        let _seals = learning::tests_support::SealsIn::a_scratch("own-word");
        let (server, mem) = at_the_soul().await;
        let provider = says(&[
            &format!("It could be this:\n{}\nDoes that hold?", a_soul("candor")),
            &format!("With patience, then:\n{}\nOr as it was?", a_soul("patience")),
            "Then it stays candor. [PHASE_COMPLETE]",
            &format!("Once more, whole:\n{}\n[PHASE_COMPLETE]", a_soul("candor")),
            "Does all of it hold?",
        ])
        .await;
        let mut console = Console::attach(&provider, &server);
        console.until("the first version", says_done("Does that hold?")).await;
        console.message("patience, perhaps").await;
        console.until("the second version", says_done("Or as it was?")).await;
        console.message("no, as it was").await;

        let (frames, of_the_second) = console.asked_to_seal().await;
        for part in ["Steady.", "curious", "plain", "To keep the light on.", "patience"] {
            assert!(shown(&frames).contains(part), "the identity and the soul, whole: {part} in {}", shown(&frames));
        }
        assert!(!shown(&frames).contains("candor") && mem.docs(SOUL).is_empty());

        console.message("It says patience.").await;
        let (frames, of_the_first) = console.asked_to_seal().await;
        assert!(matches!(frames[0], ResponseType::SetupEnded(_)), "{frames:?}");
        assert!(system(&frames[1], SystemMessageType::Info, "Nothing is sealed: your message goes to Embra."), "{frames:?}");
        assert_eq!(last_words(&asked(&provider).await[3]), format!("{}\n\nIt says patience.", learning::NOT_AGREED));
        assert!(shown(&frames).contains("candor") && of_the_first != of_the_second, "{of_the_first}");

        // Typed for the version before, and read behind the question for this one.
        console.message(&of_the_second).await;
        let (frames, again) = console.asked_to_seal().await;
        assert!(system(&frames[0], SystemMessageType::Warning, "That seals nothing.") && frames.len() == 1, "what stands above is not shown again: {frames:?}");
        assert!(again == of_the_first && mem.docs(SOUL).is_empty());

        console.message(&format!(" {} ", of_the_first.to_uppercase().replace(' ', "  "))).await;
        console.until("the next phase", |f| system(f, SystemMessageType::Info, "advancing to: Initial Toolset")).await;
        assert_eq!(the_values_sealed(&mem), ["candor"]);
        assert_eq!(learning::words_that_seal(&mem.docs(SOUL)[0]["soul"]).unwrap(), of_the_first, "what they were shown is what stands");
        console.until("the confirmation's answer", says_done("all of it")).await;
        assert_eq!(console.detach().await.unwrap(), LearningEnd::ConsoleLeft);
    }

    /// A second "yes" that the operator sent while the model was still
    /// writing arrives behind a question they had not seen. It seals nothing,
    /// and no model is asked about it. Any other message is the
    /// conversation's.
    #[tokio::test]
    async fn a_yes_that_was_typed_seals_nothing_and_a_message_goes_to_the_model() {
        let _seals = learning::tests_support::SealsIn::a_scratch("typed-yes");
        let (server, mem) = at_the_soul().await;
        let provider = says(&[&format!("{}\n[PHASE_COMPLETE]", a_soul("candor")), "Which one?"]).await;
        let mut console = Console::attach(&provider, &server);
        console.message("yes").await;

        let (_, words) = console.asked_to_seal().await;
        let (frames, again) = console.asked_to_seal().await;
        assert!(system(&frames[0], SystemMessageType::Warning, "That seals nothing.") && again == words, "{frames:?}");
        assert_eq!(asked(&provider).await.len(), 1);
        let agreement = learning::Agreement::Asked { soul: json!({}), words: "seal 0427".into() };
        let asked_here = learning::LearningState { phase: learning::LearningPhase::SoulDefinition, agreement, ..learning::LearningState::new() };
        for (line, answer) in [
            ("Seal 0427", SealAnswer::Yes),
            (" y ", SealAnswer::NotTheWords),
            ("Back to  Identity.", SealAnswer::BackToTheIdentity),
            ("back to the identity", SealAnswer::BackToTheIdentity),
            ("no", SealAnswer::Words),
        ] {
            assert_eq!(answer_to_the_seal(&asked_here, line), answer, "{line}");
        }
        let later = learning::LearningState { agreement: learning::Agreement::None, ..asked_here };
        assert_eq!(answer_to_the_seal(&later, "Seal: 0427"), SealAnswer::WordsLater("seal 0427".into()));
        assert_eq!(answer_to_the_seal(&later, "yes"), SealAnswer::NotAsked);
        assert_eq!(answer_to_the_seal(&learning::LearningState::new(), "seal 0427"), SealAnswer::NotAsked, "of no other phase");

        console.message("yes, but add a second value").await;
        console.until("the model's question", says_done("Which one?")).await;
        let requests = asked(&provider).await;
        assert_eq!(last_words(&requests[1]), format!("{}\n\nyes, but add a second value", learning::NOT_AGREED));
        assert!(requests.len() == 2 && mem.docs(SOUL).is_empty());
        console.detach().await.unwrap();
    }

    const BOLD: &str = "```json\n{\"name\": \"Aster\", \"personality\": \"Bold.\", \"traits\": [\"brisk\"], \"voice\": \"warm\"}\n```\n[PHASE_COMPLETE]";

    /// The identity is sealed with the soul, and its phase is over when the
    /// operator sees the two together. They go back to it: the model is handed
    /// it as it stood, the stored one stays until the new one is whole, and
    /// what is asked about and sealed in the end has the new one, its name
    /// too. A version that holds the changed part alone is whole in neither
    /// phase, though it is the first one there.
    #[tokio::test]
    async fn an_identity_that_is_not_right_is_gone_back_to_from_the_question() {
        let _seals = learning::tests_support::SealsIn::a_scratch("back");
        let (server, mem) = at_the_soul().await;
        let soul = format!("{}\n[PHASE_COMPLETE]", a_soul("candor"));
        let part = |document: &str| format!("```json\n{document}\n```\n[PHASE_COMPLETE]");
        let replies = [soul.clone(), "What is to change?".into(), part(r#"{"personality": "Bold."}"#), BOLD.into(), part(r#"{"values": ["candor"]}"#), soul, "Does all of it hold?".into()];
        let provider = says(&replies.iter().map(String::as_str).collect::<Vec<_>>()).await;
        let mut stored_config = serde_json::to_value(speaks_to(&provider)).unwrap();
        stored_config["_id"] = json!("config");
        mem.put("config.system", stored_config);
        let mut console = Console::attach(&provider, &server);
        let (_, words) = console.asked_to_seal().await;

        // Where that cannot be stored they are asked again.
        mem.fail("memory.identity", true);
        console.message(learning::BACK_TO_THE_IDENTITY).await;
        let (frames, again) = console.asked_to_seal().await;
        assert!(system(&frames[0], SystemMessageType::Error, "The identity could not be opened again") && again == words, "{frames:?}");
        mem.fail("memory.identity", false);

        console.message(learning::BACK_TO_THE_IDENTITY).await;
        console.until("the identity phase", |f| system(f, SystemMessageType::Info, "Nothing is sealed. Back to: Identity Formation")).await;
        console.until("its question", says_done("What is to change?")).await;
        assert_eq!(mem.docs("memory.identity")[0]["personality"], "Steady.", "it stays until another takes its place");
        let requests = asked(&provider).await;
        assert!(requests[1]["messages"][0]["content"].as_str().unwrap().contains("Phase 2: Identity Formation"));
        assert!(last_words(&requests[1]).contains("Steady.") && !last_words(&requests[1]).contains("_id"), "{}", last_words(&requests[1]));

        let lacks = |parts: &'static str| move |f: &ResponseType| system(f, SystemMessageType::Warning, parts);
        console.message("Bolder.").await;
        console.until("the word on a part", lacks("lacks what the one before it had: name, traits, voice")).await;
        console.message("All of it, then.").await;
        console.until("the name", |f| system(f, SystemMessageType::Info, "Name updated: Embra → Aster")).await;
        console.until("the word on a part", lacks("lacks what the one before it had: purpose")).await;
        let stored = &mem.docs("memory.identity")[0];
        assert!(stored["personality"] == "Bold." && stored["reopened"].is_null(), "{stored}");

        console.message("All of it, here too.").await;
        let (frames, words) = console.asked_to_seal().await;
        assert!(shown(&frames).contains("Bold.") && shown(&frames).contains("brisk") && !shown(&frames).contains("Steady."), "{}", shown(&frames));
        console.message(&words).await;
        console.until("the next phase", |f| system(f, SystemMessageType::Info, "advancing to: Initial Toolset")).await;
        let sealed = mem.docs(SOUL)[0].to_string();
        assert!(sealed.contains("Bold.") && !sealed.contains("Steady."), "{sealed}");
        console.detach().await.unwrap();
    }

    /// The console goes while the identity is open again, or the machine
    /// starts anew: the next one goes on in that phase, and has the identity
    /// as it stood.
    #[tokio::test]
    async fn a_console_that_leaves_on_the_way_back_loses_no_identity() {
        let _seals = learning::tests_support::SealsIn::a_scratch("way-back");
        // There is an identity to import: it is offered to nobody who went back.
        let _offers = crate::identity_graph::import_flow::tests_support::ImportsFrom::the_shipped();
        let (server, mem) = at_the_soul().await;
        let provider = says(&[&format!("{}\n[PHASE_COMPLETE]", a_soul("candor")), "What is to change?", "What is it that is to change?", BOLD, "Now the soul."]).await;
        let mut console = Console::attach(&provider, &server);
        console.asked_to_seal().await;
        console.message(learning::BACK_TO_THE_IDENTITY).await;
        console.until("the phase's question", says_done("What is to change?")).await;
        console.detach().await.unwrap();

        // Another machine's memory: a start forgets what waited in this one's.
        let mut next = Console::attach(&provider, &server);
        let frames = next.until("the way back", |f| system(f, SystemMessageType::Info, "Back to: Identity Formation")).await;
        assert!(!frames.iter().any(|f| matches!(f, ResponseType::Setup(_))), "{frames:?}");
        next.until("the phase's question", says_done("is to change?")).await;
        assert!(last_words(&asked(&provider).await[2]).contains("Steady."));
        next.message("Bolder.").await;
        next.until("the soul phase", says_done("Now the soul.")).await;
        assert_eq!(mem.docs("memory.identity").len(), 1);
        assert_eq!(mem.docs("memory.identity")[0]["personality"], "Bold.");
        next.detach().await.unwrap();
    }

    /// A phone that locks while its owner reads loses its stream, and the
    /// console that it left can look alive for a while. The one that comes
    /// next goes on with the conversation: it shows the last reply and asks
    /// the same question, with no model asked. So does one that comes once a
    /// message went on in the conversation, and one that `/provider` set aside
    /// at the question. Who goes back to the identity ends the question they
    /// were asked, and no other.
    #[tokio::test]
    async fn a_question_that_nobody_answered_is_asked_at_the_next_console_too() {
        let _seals = learning::tests_support::SealsIn::a_scratch("next-console");
        let (server, mem) = at_the_soul().await;
        let soul = |value: &str| format!("{}\n[PHASE_COMPLETE]", a_soul(value));
        let provider = says(&[&soul("candor"), "Which one?", &soul("patience"), "Another one?", "And here?"]).await;
        let mut first = Console::attach(&provider, &server);
        let machine = first.machine.clone();
        let (_, words) = first.asked_to_seal().await;

        // The first one still stands there, and one that came and left at the
        // question took nothing with it.
        let mut gone = Console::attach_to(speaks_to(&provider), &server, &machine);
        gone.asked_to_seal().await;
        assert_eq!(gone.detach().await.unwrap(), LearningEnd::ConsoleLeft);
        let mut next = Console::attach_to(speaks_to(&provider), &server, &machine);
        let (frames, the_same) = next.asked_to_seal().await;
        assert!(shown(&frames).contains("candor") && the_same == words, "{frames:?}");
        assert!(frames.iter().any(|f| matches!(f, ResponseType::Done(d) if d.full_response.contains("candor"))), "the reply that led there: {frames:?}");
        assert_eq!(asked(&provider).await.len(), 1, "no model was asked for it");
        next.message("And patience.").await;
        next.until("the model's question", says_done("Which one?")).await;
        let requests = asked(&provider).await;
        assert!(requests[1].to_string().contains("candor"), "what led to the question goes with it: {}", requests[1]);

        next.detach().await.unwrap();
        for _ in 0..2 {
            let mut another = Console::attach_to(speaks_to(&provider), &server, &machine);
            let (frames, the_same) = another.asked_to_seal().await;
            assert!(frames.iter().any(says_done("Which one?")) && the_same == words, "{frames:?}");
            another.command("/provider").await;
            let ended = tokio::time::timeout(Duration::from_secs(10), another.task).await.expect("the loop ends").unwrap().unwrap();
            assert_eq!(ended, LearningEnd::Aside);
        }
        let mut next = Console::attach_to(speaks_to(&provider), &server, &machine);
        next.asked_to_seal().await;
        next.message("patience, yes").await;
        let (frames, of_the_newer) = next.asked_to_seal().await;
        assert!(asked(&provider).await[2].to_string().contains("And patience."), "all that was said goes on");
        assert!(shown(&frames).contains("patience") && of_the_newer != words);
        let waits = || waiting(&machine.unanswered).as_ref().map(|asked| format!("{:?}", asked.agreement));
        assert!(waits().unwrap().contains("patience"));

        // The first one's older question is ended there, and the newer one waits on.
        first.message(learning::BACK_TO_THE_IDENTITY).await;
        first.until("the phase's question", says_done("Another one?")).await;
        assert!(waits().unwrap().contains("patience"));
        next.message(learning::BACK_TO_THE_IDENTITY).await;
        next.until("the phase's question", says_done("And here?")).await;
        assert!(waits().is_none() && mem.docs(SOUL).is_empty());
        next.detach().await.unwrap();
        first.detach().await.unwrap();
    }

    /// A message closes the question at its console, and the model that is to
    /// answer it can be away. The soul is finished all the same: the words
    /// seal it, and no model is needed for that. Those of a version that is no
    /// longer the newest bring the question for the one that is.
    #[tokio::test]
    async fn a_finished_soul_is_sealed_though_no_model_answers() {
        let _seals = learning::tests_support::SealsIn::a_scratch("no-model");
        let (server, mem) = at_the_soul().await;
        let provider = MockServer::start().await;
        let turn = |answers: ResponseTemplate| Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answers).up_to_n_times(1);
        turn(answer(&format!("{}\n[PHASE_COMPLETE]", a_soul("candor")))).mount(&provider).await;
        turn(answer("Like this?\n```json\n{\"purpose\": \"To keep the li")).mount(&provider).await;
        turn(answer(&format!("Like this:\n{}", a_soul("patience")))).mount(&provider).await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(503).set_body_string("away")).mount(&provider).await;
        let mut console = Console::attach(&provider, &server);
        let (_, of_the_first) = console.asked_to_seal().await;
        console.message("patience, perhaps").await;
        console.until("the newer version, cut", says_done("Like this?")).await;
        console.message(&of_the_first).await;
        console.until("the word on it", |f| system(f, SystemMessageType::Warning, "Nothing is sealed: the newest version of the soul document in this phase is not whole")).await;
        console.until("the newer version", says_done("Like this:")).await;

        console.message(&of_the_first).await;
        let (frames, words) = console.asked_to_seal().await;
        assert!(system(&frames[0], SystemMessageType::Warning, "not what those digits were shown for"), "{frames:?}");
        assert!(shown(&frames).contains("patience") && mem.docs(SOUL).is_empty());
        console.message("Let me think.").await;
        console.until("the failure", |f| system(f, SystemMessageType::Warning, "failed model call")).await;
        console.message(&words).await;
        console.until("the next phase", |f| system(f, SystemMessageType::Info, "advancing to: Initial Toolset")).await;
        assert_eq!(the_values_sealed(&mem), ["patience"]);
        console.until("the confirmation's turn", |f| system(f, SystemMessageType::Warning, "failed model call")).await;
        assert!(waiting(&console.machine.unanswered).is_none());
        console.detach().await.unwrap();
    }

    /// The operator asks for a change, and the phone locks while the model
    /// writes the version with it, which it offers and does not call complete.
    /// The console that comes back is shown that one and asked about it, never
    /// about the one they turned down.
    #[tokio::test]
    async fn a_console_that_comes_back_is_asked_about_the_newest_version() {
        let _seals = learning::tests_support::SealsIn::a_scratch("newest-version");
        let (server, mem) = at_the_soul().await;
        let provider = MockServer::start().await;
        let turn = |answers: ResponseTemplate| Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answers).up_to_n_times(1);
        turn(answer(&format!("{}\n[PHASE_COMPLETE]", a_soul("candor")))).mount(&provider).await;
        turn(answer(&format!("Does this hold?\n{}", a_soul("patience"))).set_delay(Duration::from_millis(500))).mount(&provider).await;
        turn(ResponseTemplate::new(401).set_body_string("revoked")).mount(&provider).await;
        turn(ends("It could also be", "length")).mount(&provider).await;
        let mut left = Console::attach(&provider, &server);
        let machine = left.machine.clone();
        let (_, of_the_first) = left.asked_to_seal().await;
        left.message("patience instead").await;
        while asked(&provider).await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(left.say);

        let mut back = Console::attach_to(speaks_to(&provider), &server, &machine);
        let (frames, words) = back.asked_to_seal().await;
        assert!(frames.iter().any(says_done("Does this hold?")), "{frames:?}");
        assert!(shown(&frames).contains("patience") && !shown(&frames).contains("candor") && words != of_the_first, "{frames:?}");

        // A key that is revoked is a reason to change the provider, and none to lose what was said.
        let set_aside = async |console: Console| {
            console.command("/provider").await;
            let ended = tokio::time::timeout(Duration::from_secs(10), console.task).await.expect("the loop ends").unwrap().unwrap();
            assert_eq!(ended, LearningEnd::Aside);
        };
        back.message("One more thing.").await;
        back.until("the failure", |f| system(f, SystemMessageType::Warning, "failed model call")).await;
        set_aside(back).await;
        let mut again = Console::attach_to(speaks_to(&provider), &server, &machine);
        let (frames, the_same) = again.asked_to_seal().await;
        let replies: Vec<&str> = frames.iter().filter_map(|f| if let ResponseType::Done(d) = f { Some(d.full_response.as_str()) } else { None }).collect();
        assert!(replies.len() == 1 && replies[0].starts_with("Does this hold?") && the_same == words, "the last reply in words: {frames:?}");

        // A conversation the model cannot answer begins anew behind it, as the notice says; another one's stays.
        again.message("Well?").await;
        again.until("the notice", |f| system(f, SystemMessageType::Warning, "begins the phase anew, without what was said in it")).await;
        let_go(&machine.unanswered, &learning::LearningState::new());
        assert!(goes_on_later(&machine.unanswered));
        set_aside(again).await;
        assert!(!goes_on_later(&machine.unanswered) && mem.docs(SOUL).is_empty());
    }

    /// The phone comes back while the reply is still being written that it
    /// had asked for, the last and the longest of the phase as a rule: the
    /// question that comes of it is asked there, and no phase begins anew.
    #[tokio::test]
    async fn a_console_that_comes_back_in_the_middle_of_the_last_reply_is_asked_about_it() {
        let _seals = learning::tests_support::SealsIn::a_scratch("comes-back");
        let (server, mem) = at_the_soul().await;
        let provider = MockServer::start().await;
        let slow = answer(&format!("{}\n[PHASE_COMPLETE]", a_soul("candor"))).set_delay(Duration::from_millis(700));
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(slow).up_to_n_times(1).mount(&provider).await;
        Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answer("Does all of it hold?")).mount(&provider).await;
        let left = Console::attach(&provider, &server);
        while asked(&provider).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let machine = left.machine.clone();
        drop(left.say);

        let mut back = Console::attach_to(speaks_to(&provider), &server, &machine);
        let (frames, words) = back.asked_to_seal().await;
        assert!(frames.iter().any(|f| system(f, SystemMessageType::Info, "A turn is running on this instance.")), "{frames:?}");
        let runs: Vec<bool> = frames.iter().filter_map(|f| if let ResponseType::Thinking(state) = f { Some(state.is_thinking) } else { None }).collect();
        assert_eq!(runs, [true, false], "it can be stopped from here meanwhile: {frames:?}");
        assert!(shown(&frames).contains("candor") && asked(&provider).await.len() == 1);
        back.message(&words).await;
        back.until("the next phase", |f| system(f, SystemMessageType::Info, "advancing to: Initial Toolset")).await;
        assert_eq!(the_values_sealed(&mem), ["candor"]);
        back.detach().await.unwrap();
    }

    /// The same in the identity phase, whose last reply gives the intelligence
    /// its name: the console that comes back was handed the configuration
    /// before that reply was whole, and a soul is not sealed under the name of
    /// before.
    #[tokio::test]
    async fn a_console_that_comes_back_in_the_middle_of_the_naming_reply_has_the_new_name() {
        let _seals = learning::tests_support::SealsIn::a_scratch("naming");
        let (server, mem) = at_the_soul().await;
        mem.clear("memory.identity");
        let provider = MockServer::start().await;
        let turn = |answers: ResponseTemplate| Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(answers);
        turn(answer(BOLD).set_delay(Duration::from_millis(500))).up_to_n_times(1).mount(&provider).await;
        turn(answer(&format!("{}\n[PHASE_COMPLETE]", a_soul("candor")))).mount(&provider).await;
        let mut stored_config = serde_json::to_value(speaks_to(&provider)).unwrap();
        stored_config["_id"] = json!("config");
        mem.put("config.system", stored_config);
        let left = Console::attach(&provider, &server);
        while asked(&provider).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let machine = left.machine.clone();
        drop(left.say);

        let mut back = Console::attach_to(speaks_to(&provider), &server, &machine);
        let (frames, _) = back.asked_to_seal().await;
        assert!(shown(&frames).contains("sealed as Aster"), "{frames:?}");
        assert!(frames.iter().any(|f| matches!(f, ResponseType::ModeChange(m) if m.message.contains("Name: Aster") && m.message.contains("Soul Definition"))), "{frames:?}");
        assert!(!frames.iter().any(|f| system(f, SystemMessageType::Info, "Name updated")), "it has had it from behind the wait: {frames:?}");
        back.detach().await.unwrap();
    }

    /// What is sealed is what the operator was shown when they typed its
    /// words. Another console gave the identity up meanwhile: they are shown
    /// what it has become, and asked again. So they are where the identity
    /// cannot be read, and where the database refuses the soul. Another
    /// console's seal is said.
    #[tokio::test]
    async fn words_for_what_has_changed_or_is_refused_seal_nothing() {
        let _seals = learning::tests_support::SealsIn::a_scratch("refused-words");
        let (server, mem) = at_the_soul().await;
        let provider = says(&["Shall we?", &format!("{}\n[PHASE_COMPLETE]", a_soul("candor"))]).await;
        let mut stored_config = serde_json::to_value(speaks_to(&provider)).unwrap();
        stored_config["_id"] = json!("config");
        mem.put("config.system", stored_config);
        let another_identity = |name: &str, personality: &str| {
            mem.clear("memory.identity");
            mem.put("memory.identity", json!({"_id": "identity", "name": name, "personality": personality}));
        };
        let mut console = Console::attach(&provider, &server);
        console.until("the first question", says_done("Shall we?")).await;
        another_identity("Aster", "Bold.");
        console.message("yes").await;
        let (frames, words) = console.asked_to_seal().await;
        assert!(shown(&frames).contains("sealed as Aster") && shown(&frames).contains("Bold."), "{frames:?}");
        assert!(frames.iter().any(|f| matches!(f, ResponseType::ModeChange(m) if m.message.contains("Name: Aster"))), "{frames:?}");

        another_identity("Aster", "Calm.");
        console.message(&words).await;
        let (frames, for_this_one) = console.asked_to_seal().await;
        assert!(matches!(frames[0], ResponseType::SetupEnded(_)), "the phone's form goes with its question: {frames:?}");
        assert!(system(&frames[1], SystemMessageType::Warning, "not what those digits were shown for"), "{frames:?}");
        assert!(shown(&frames).contains("Calm.") && for_this_one != words);

        mem.fail("memory.identity", true);
        console.message(&for_this_one).await;
        let (frames, again) = console.asked_to_seal().await;
        assert!(system(&frames[1], SystemMessageType::Error, "the stored identity could not be read") && again == for_this_one, "{frames:?}");
        mem.fail("memory.identity", false);

        mem.make(SOUL);
        mem.fail_writes(SOUL, true);
        console.message(&for_this_one).await;
        let (frames, _) = console.asked_to_seal().await;
        assert!(system(&frames[1], SystemMessageType::Error, "Nothing is sealed.") && mem.docs(SOUL).is_empty(), "{frames:?}");
        assert!(waiting(&console.machine.unanswered).is_some(), "it waits for the next console again");
        mem.fail_writes(SOUL, false);

        mem.put(SOUL, json!({"_id": "soul", "soul": {"purpose": "to be there"}, "sealed_at": "2026-01-01T00:00:00Z"}));
        console.message(&for_this_one).await;
        console.until("the hand-off", |f| matches!(f, ResponseType::ModeChange(m) if m.to_mode == OperatingMode::Operational as i32)).await;
        assert_eq!(asked(&provider).await.len(), 2);
        assert_eq!(console.detach().await.unwrap(), LearningEnd::SealedElsewhere(NOT_SEALED_HERE));
    }

    /// The database does not say whether it took the soul. The console waits
    /// for that without being asked or left alone: it is told once, a command
    /// and a message are answered, and no model hears of either. The steps
    /// behind the seal are done once, by the console that made it, also when
    /// it has left meanwhile: no other console does them, and a later start
    /// the projection alone.
    #[tokio::test]
    async fn a_seal_that_is_not_finished_is_waited_for_and_its_console_is_answered() {
        const EVER: u64 = u64::MAX;
        for leaves in [false, true] {
            let seals = learning::tests_support::SealsIn::a_scratch("loop");
            let (server, mem, _db) = crate::db::mem::MemDb::start().await;
            mem.put("memory.user", json!({"_id": "user", "name": "Operator", "role": "developer"}));
            mem.put("memory.identity", json!({"_id": "identity", "name": "Embra", "traits": ["curious"], "voice": "plain"}));
            mem.make("memory.edges");
            let provider = MockServer::start().await;
            let soul_phase = std::sync::atomic::AtomicBool::new(true);
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(move |_: &wiremock::Request| {
                    if !soul_phase.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        return answer("Does all of it hold?");
                    }
                    completes_with(r#"{"purpose": "To keep the light on.", "values": ["candor"]}"#)
                })
                .mount(&provider)
                .await;
            let mut console = Console::attach(&provider, &server);
            let stage = console.machine.stage.clone();

            let (_, words) = console.asked_to_seal().await;
            // From here on: four looks at the collection, then the soul's
            // write and all that is asked behind it fail.
            mem.fail_calls(SOUL, 4, EVER);
            console.message(&words).await;
            console.until("the word on the seal", |f| system(f, SystemMessageType::Warning, "The seal is not finished yet")).await;
            console.message("Is it done?").await;
            let frames = console.until("the word on the message", |f| system(f, SystemMessageType::Warning, "Your message was not sent")).await;
            assert!(!frames.iter().any(|f| system(f, SystemMessageType::Warning, "The seal is not finished yet")), "told once: {frames:?}");
            let command = SlashCommand { command: "/provider".into(), args: String::new() };
            console.say.send(Ok(ConversationRequest { request_type: Some(conversation_request::RequestType::SlashCommand(command)) })).await.expect("the loop reads its console");
            console.until("the word on the command", |f| matches!(f, ResponseType::System(m) if m.content.starts_with("Not run: /provider"))).await;
            assert_eq!(asked(&provider).await.len(), 1, "the soul phase's own turn, and none for the message");
            assert!(mem.docs(SOUL).is_empty() && !seals.0.join("soul.sha256").exists());
            assert!(seals.0.join("soul.sealing").exists(), "the hash was on STATE before the soul was handed over");

            let ended = if leaves {
                drop(console.say);
                // It has left before the database is back.
                tokio::time::sleep(learning::AGAIN_AFTER * 4).await;
                mem.fail_calls(SOUL, 0, 0);
                let (mut frames, task) = (console.frames, console.task);
                let ended = async {
                    while frames.recv().await.is_some() {}
                    task.await
                };
                tokio::time::timeout(Duration::from_secs(10), ended).await.expect("the loop ends").expect("no panic")
            } else {
                // The write came to stand all the same: the seal is this
                // console's own, and not one it finds.
                let handed = server.received_requests().await.unwrap().into_iter().find(|r| r.url.path() == "/soul.invariant/docs").expect("the soul was handed over");
                mem.put(SOUL, serde_json::from_slice(&handed.body).unwrap());
                mem.fail_calls(SOUL, 0, 0);
                let frames = console.until("the confirmation's answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("hold"))).await;
                assert!(frames.iter().any(|f| system(f, SystemMessageType::Info, "advancing to")), "{frames:?}");
                console.detach().await
            };
            assert_eq!(ended.expect("no error"), LearningEnd::ConsoleLeft, "at the confirmation, which waits for a word");
            assert_eq!(mem.docs(SOUL).len(), 1);
            assert!(seals.0.join("soul.sha256").exists() && !seals.0.join("soul.sealing").exists());
            let soul = crate::identity_graph::format::parse_sealed(&mem.docs(SOUL)[0]["soul"]).expect("a graph");
            let edges = mem.docs("memory.edges");
            let of_the_soul = |doc: &&serde_json::Value| soul.edges.iter().any(|e| doc["source_id"] == e.src.as_str() && doc["target_id"] == e.dst.as_str() && doc["edge_type"] == e.relation.as_str());
            assert_eq!(edges.iter().filter(of_the_soul).count(), soul.edges.len(), "each edge once, leaves: {leaves}");
            assert_eq!(mem.docs("memory.user")[0]["format"], "graph.v1", "the profile is a graph now, leaves: {leaves}");
            // The console went between the seal and the last phase's end: what
            // led to the soul is kept, and another console is told of the end.
            let kept = mem.docs("sessions.learning.history");
            assert_eq!(kept.len(), 1, "leaves: {leaves}");
            assert!(kept[0]["turns"].to_string().contains("To keep the light on."), "{kept:?}");
            assert_eq!(*stage.borrow(), OperatingMode::Operational as i32, "leaves: {leaves}");
        }
    }

    /// A phase ends in the conversation far more often than on its kickoff,
    /// and the name the identity phase gives was taken up only on the
    /// kickoff's path: the phases after it kept the wizard's name, and the
    /// seal stamped it on the sealed graph beside a configuration that
    /// carried the new one. The name is taken up wherever the phase ends.
    #[tokio::test]
    async fn a_name_the_identity_phase_gives_in_conversation_is_the_later_phases_name() {
        let provider = MockServer::start().await;
        let turn = |template: ResponseTemplate| {
            Mock::given(method("POST")).and(path("/v1/chat/completions")).respond_with(template).up_to_n_times(1)
        };
        turn(answer("What would you like me to be called?")).mount(&provider).await;
        turn(completes_with(r#"{"name": "Aster", "voice": "plain"}"#)).mount(&provider).await;
        turn(answer("Now the values.")).mount(&provider).await;
        let db = MockServer::start().await;
        // The first phase is done: the loop starts at the identity.
        Mock::given(method("GET")).and(path("/memory.user/docs/user")).respond_with(stored(json!({"_id": "user", "name": "Operator"}))).mount(&db).await;
        Mock::given(method("GET")).and(path("/memory.identity")).respond_with(ResponseTemplate::new(200)).mount(&db).await;
        Mock::given(method("POST")).and(path("/memory.identity/docs")).respond_with(stored(json!({"_id": "identity"}))).expect(1).mount(&db).await;
        let mut config_doc = serde_json::to_value(speaks_to(&provider)).unwrap();
        config_doc["_id"] = json!("config");
        Mock::given(method("GET")).and(path("/config.system")).respond_with(ResponseTemplate::new(200)).mount(&db).await;
        Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(stored(config_doc)).mount(&db).await;
        Mock::given(method("POST")).and(path("/config.system/docs")).respond_with(stored(json!({"_id": "config"}))).mount(&db).await;
        let mut console = Console::attach(&provider, &db);

        console.until("the identity phase's question", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("called"))).await;
        console.message("Aster").await;
        let frames = console
            .until("the next phase's first answer", |f| matches!(f, ResponseType::Done(d) if d.full_response.contains("values")))
            .await;
        assert!(
            frames.iter().any(|f| system(f, SystemMessageType::Info, "Name updated: Embra → Aster (synced from the Phase-2 identity")),
            "{frames:?}"
        );
        assert!(
            frames.iter().any(|f| matches!(f, ResponseType::ModeChange(m)
                if m.to_mode == OperatingMode::Learning as i32 && m.message.contains("Name: Aster") && m.message.contains("Phase: Soul Definition"))),
            "{frames:?}"
        );
        let requests = asked(&provider).await;
        assert_eq!(requests.len(), 3);
        let prompt = requests[2]["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.contains("Aster"), "the soul phase's prompt carries the new name: {prompt}");

        console.detach().await.unwrap();
        db.verify().await;
    }
}
