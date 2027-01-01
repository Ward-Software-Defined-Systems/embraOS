//! Learning Mode: the learning loop and the seal.

use super::*;
use crate::identity_graph::import_flow::{unfinished_notice, wait_for_the_next_try, wait_for_user_line, Wait};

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

/// Drive the 6-phase Learning Mode over gRPC.
/// Creates LearningState, runs each phase with Brain calls, detects [PHASE_COMPLETE],
/// persists extracted documents, and transitions to Operational when complete.
pub(super) async fn run_learning_loop<S>(
    incoming: &mut S,
    db: &Arc<WardsonDbClient>,
    config: &config::SystemConfig,
    api_key: &str,
    onboarding_stage: &Arc<watch::Sender<i32>>,
    stop: TurnStop<'_>,
    commands: &SetupCommands,
) -> anyhow::Result<LearningEnd>
where
    S: futures::Stream<Item = Result<ConversationRequest, Status>> + Unpin,
{
    // The client's stream, which the door for commands answers on too.
    let tx = commands.stream();
    let mut state = learning::LearningState::new();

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

    // Resume support: load any previously persisted documents. A read that
    // failed is no phase that was not done: that phase would be held again,
    // and the document that is there would stand at its end, with the new
    // answers in no place at all.
    if let Some(profile) = learned_before(db, "memory.user", "user").await? {
        state.user_profile = Some(profile);
        state.phase = learning::LearningPhase::IdentityFormation;
    }
    if let Some(identity) = learned_before(db, "memory.identity", "identity").await? {
        state.identity = Some(identity);
        state.phase = learning::LearningPhase::SoulDefinition;
    }

    // Send mode transition. Sprint 4: include Brain: <model> so the
    // console status bar refreshes during learning (would otherwise
    // sit on the default "opus-5" until next session-attach).
    let _ = tx.send(Ok(learning_status(OperatingMode::Setup, &config, &state.phase))).await;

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

    loop {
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

        if state.phase == learning::LearningPhase::IdentityFormation && !import_offered {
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

            match complete_phase(&mut state, db, &mut config, tx).await {
                PhaseEnd::Advanced => {}
                PhaseEnd::SealedElsewhere => {
                    let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                    return Ok(LearningEnd::Sealed);
                }
                PhaseEnd::Open | PhaseEnd::Failed | PhaseEnd::Unfinished => {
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

        take_the_stored_model(db, api_key, &mut provider, &mut config, &state.phase, tx).await;

        // Build system prompt for current phase
        let system_prompt = learning::system_prompt_for_phase(&state, &config);
        let system_bundle = SystemPromptBundle {
            text: system_prompt,
            session_name: "learning".to_string(),
        };

        // Send phase kickoff as first message
        let kickoff = learning::phase_kickoff(&state.phase);
        if !kickoff.is_empty() {
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage {
                        content: kickoff.clone(),
                        msg_type: SystemMessageType::Info as i32,
                    }
                )),
            })).await;
        }

        // The phase begins with its kickoff as a user message: what the
        // model wrote before it is no part of this phase.
        state.begin_phase(&kickoff);

        // Send thinking indicator
        let _ = tx.send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Thinking(
                ThinkingState { is_thinking: true, name: config.name.clone(), current_tool: String::new() }
            )),
        })).await;

        // Call Brain with conversation history (text-only neutral IR).
        let messages: Vec<ApiMessage> = crate::sessions::model_view::fold_stopped_turns(
            state.conversation_history.iter().map(legacy_message_to_api).collect(),
        );
        // A turn of the learning loop is a turn: marked as running from
        // here to the end of its stream, so that an operator stop reaches it.
        let (pass, in_turn_guard, mut stop_check) = stop.begin("learning").await;
        let answer = learning_answer(
            provider.as_ref(),
            kind_of(&config),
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
        drop(pass);

        // What goes into the conversation history, and whether the phase is
        // over (`[PHASE_COMPLETE]`, never on a stopped turn).
        let (history_entry, phase_complete) = learning_turn_outcome(&answer);
        state.conversation_history.push(Message::assistant(&history_entry));
        let mut ended = if phase_complete {
            complete_phase(&mut state, db, &mut config, tx).await
        } else {
            PhaseEnd::Open
        };

        // The phase stays open until it advances, a turn a message of the
        // operator's. A completion that failed is tried again by the model's
        // answer to the next one, and never by a turn this loop starts on
        // its own: the kickoff above is sent once a phase.
        let mut there = true;
        while matches!(ended, PhaseEnd::Open | PhaseEnd::Failed | PhaseEnd::Unfinished) {
            // The same document again: no model is asked, and no word of the
            // operator's is waited for.
            if matches!(ended, PhaseEnd::Unfinished) {
                wait_for_the_next_try(incoming, &mut there, commands).await;
                ended = complete_phase(&mut state, db, &mut config, tx).await;
                continue;
            }
            // The operator's message is the conversation's; a command is the
            // door's (`SetupCommands`), answered or told to wait and never
            // sent to the model. A wake with the soul sealed is another
            // console that completed onboarding: this one announces
            // Operational on its own stream and hands off (the converse
            // handler runs its post-learning setup on `Ok`).
            let content = match wait_for_user_line(incoming, &mut stage_rx, db, commands).await {
                Ok(Wait::Line(content)) => content,
                Ok(Wait::Aside) => return Ok(aside(&state, db, tx, &config, onboarding_stage).await),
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
            // Another console may have sealed the soul while this one waited,
            // and have gone before it woke this one. The message is none of
            // Learning Mode's then, and no model reads it under its prompt.
            if before_the_seal(&state.phase) && learning::a_seal_stands(db).await.unwrap_or(false) {
                let _ = tx.send(Ok(soul_sealed_mode_change(&config))).await;
                return Ok(LearningEnd::SealedElsewhere(SENT_TO_NO_MODEL));
            }
            state.operator_says(&content);

            take_the_stored_model(db, api_key, &mut provider, &mut config, &state.phase, tx).await;

            // Rebuild system prompt (may include newly extracted docs)
            let system_prompt = learning::system_prompt_for_phase(&state, &config);
            let system_bundle = SystemPromptBundle {
                text: system_prompt,
                session_name: "learning".to_string(),
            };

            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::Thinking(
                    ThinkingState { is_thinking: true, name: config.name.clone(), current_tool: String::new() }
                )),
            })).await;

            let messages: Vec<ApiMessage> = crate::sessions::model_view::fold_stopped_turns(
                state.conversation_history.iter().map(legacy_message_to_api).collect(),
            );
            let (pass, in_turn_guard, mut stop_check) = stop.begin("learning").await;
            let answer = learning_answer(
                provider.as_ref(),
                kind_of(&config),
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
            drop(pass);

            let (history_entry, phase_complete) = learning_turn_outcome(&answer);
            state.conversation_history.push(Message::assistant(&history_entry));
            ended = if phase_complete {
                complete_phase(&mut state, db, &mut config, tx).await
            } else {
                PhaseEnd::Open
            };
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

/// What an earlier conversation of Learning Mode's left in `collection`; none
/// where that phase was not done.
async fn learned_before(db: &WardsonDbClient, collection: &str, id: &str) -> anyhow::Result<Option<serde_json::Value>> {
    match db.read(collection, id).await {
        Ok(document) => Ok(Some(document)),
        Err(e) if crate::db::error::is_not_found(&e) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("what was learned before could not be read ({e}), and no phase is begun without it")),
    }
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
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
) -> PhaseEnd {
    // Once this console has handed a soul over, the seal that stands can be
    // its own, and `seal_soul` says whose it is.
    let first = state.made_at.is_none();
    if first && before_the_seal(&state.phase) && learning::a_seal_stands(db).await.unwrap_or(false) {
        return PhaseEnd::SealedElsewhere;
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
            PhaseEnd::Advanced
        }
        // The model is told with the operator's next message, and asked
        // nothing before it: a turn of the loop's own would ask one that
        // keeps calling the phase complete without end.
        Err(e) if e.is::<learning::NoDocument>() => {
            state.document_missing = e.downcast_ref::<learning::NoDocument>().map(|none| none.note().to_string());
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
            let _ = tx.send(Ok(ConversationResponse {
                response_type: Some(conversation_response::ResponseType::System(
                    SystemMessage {
                        content: format!(
                            "Error processing phase: {e}\nThe phase stays open and nothing was advanced. \
                             Send a message to try again."
                        ),
                        msg_type: SystemMessageType::Error as i32,
                    }
                )),
            })).await;
            PhaseEnd::Failed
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
        let chunk = |delta: serde_json::Value, finish: Option<&str>| {
            let frame = json!({
                "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            });
            format!("data: {frame}\n\n")
        };
        let body = format!("{}{}data: [DONE]\n\n", chunk(json!({"content": text}), None), chunk(json!({}), Some("stop")));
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
        /// The machine's stage, which wakes every console that waits in a loop of its own.
        stage: Arc<watch::Sender<i32>>,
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
            let db = Arc::new(WardsonDbClient::from_url(&db.uri()));
            let (say, said) = mpsc::channel(8);
            let (tx, frames) = mpsc::channel(256);
            let machines = Arc::new(watch::channel(OperatingMode::Learning as i32).0);
            let stage = machines.clone();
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
                    &stage,
                    TurnStop { gate: &crate::grpc_service::turn_gate::TurnGate::new(), in_turn: &in_turn, stop_rx: &stop_rx },
                    &commands,
                )
                .await;
                drop(stop_tx);
                ended
            });
            Console { say, frames, task, stage: machines }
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

        /// The console goes away; how the loop ended.
        async fn detach(self) -> anyhow::Result<LearningEnd> {
            drop(self.say);
            tokio::time::timeout(Duration::from_secs(10), self.task).await.expect("the loop ends").expect("no panic")
        }
    }

    fn system(frame: &ResponseType, kind: SystemMessageType, part: &str) -> bool {
        matches!(frame, ResponseType::System(m) if m.msg_type == kind as i32 && m.content.contains(part))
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

        let last_words = |request: &serde_json::Value| request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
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

    /// The database does not say whether it took the soul. The console waits
    /// for that without being asked or left alone: it is told once, a command
    /// and a message are answered, and no model hears of either. The steps
    /// behind the seal are done once, by the console that made it, also when
    /// it has left meanwhile: no other console does them, and a later start
    /// the projection alone.
    #[tokio::test]
    async fn a_seal_that_is_not_finished_is_waited_for_and_its_console_is_answered() {
        const SOUL: &str = "soul.invariant";
        const EVER: u64 = u64::MAX;
        for leaves in [false, true] {
            let seals = learning::tests_support::SealsIn::a_scratch("loop");
            let (server, mem, _db) = crate::db::mem::MemDb::start().await;
            mem.put("memory.user", json!({"_id": "user", "name": "Operator", "role": "developer"}));
            mem.put("memory.identity", json!({"_id": "identity", "name": "Embra", "traits": ["curious"], "voice": "plain"}));
            mem.make("memory.edges");
            let provider = MockServer::start().await;
            let failing = mem.clone();
            let soul_phase = std::sync::atomic::AtomicBool::new(true);
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(move |_: &wiremock::Request| {
                    if !soul_phase.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        return answer("Does all of it hold?");
                    }
                    // From here on: three looks at the collection, then the
                    // soul's write and all that is asked behind it fail.
                    failing.fail_calls(SOUL, 3, EVER);
                    completes_with(r#"{"purpose": "To keep the light on.", "values": ["candor"]}"#)
                })
                .mount(&provider)
                .await;
            let mut console = Console::attach(&provider, &server);
            let stage = console.stage.clone();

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
