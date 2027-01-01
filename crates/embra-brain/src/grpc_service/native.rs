//! Native models (experimental) in the operator's commands.
//!
//! The pick of a model: `/model` while a native model leads the session and
//! `/provider --setup native` offer the catalogue (`native_model_selection`),
//! and `/native use` takes a model's id; the pick asks embrad to keep the
//! model loaded (`pick_native_model`), after its file was downloaded and
//! checked when it is not on the machine.
//!
//! `/native` itself: the models' files, the jobs on them and the terms a
//! model comes with, which are the machine's matters and are answered
//! before a session too, and what the stored configuration keeps loaded
//! (`use`, `off`, `context`), in a session.
//!
//! A model that comes with a policy on its use is neither installed nor
//! loaded before the operator accepted that policy on the machine
//! (`native_model::terms_refusal`; `/native terms`, `/native accept`). A
//! command that names such a model is told so with the policy's notice; the
//! model question asks (`provider_setup.rs`, the wizard). The updater and
//! embrad hold the same rule for every way in.
//!
//! A load that takes more memory than the machine has free is asked for
//! twice (`native_model::ask`): the pick of a model and a larger window are
//! told so the first time and change nothing, and the same ask once more is
//! made. `/native use <model> <tokens>` loads a model with a window of its
//! own, which is how one that does not fit at its default is loaded without
//! being loaded at the default first.

use super::*;
use crate::native_model::jobs::{JobEnd, JobEvent, JobKind, Jobs};
use crate::native_model::{self, Env, mb};
use crate::provider::openai_compat::OpenAiCompatPreset;
use embra_boot::native_model::{self as contract, Installed, NativeModel};
use std::time::Duration;
use tokio::sync::broadcast;

/// What a pick of a native model works with beyond the console that asked:
/// the machine's records and updater, the brain's jobs, and the two handles
/// of the service that a download's end needs when it comes much later.
#[derive(Clone)]
pub(crate) struct NativeHands {
    pub(super) env: Env,
    pub(super) jobs: Jobs,
    /// The load a console was last told takes more than the machine has
    /// free, and that was not made (`native_model::ask`).
    pub(super) told: native_model::Told,
    /// The mark of a turn in flight. A model that had to be downloaded
    /// first is asked for between turns: embrad ends the server that holds
    /// the model before it, and a turn on that one would be cut.
    pub(super) in_turn: Arc<AtomicBool>,
    pub(super) session_mgr: Arc<RwLock<SessionManager>>,
}

impl std::fmt::Debug for NativeHands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeHands").field("env", &self.env).finish_non_exhaustive()
    }
}

impl NativeHands {
    /// The machine's own.
    pub(super) fn in_force(in_turn: &Arc<AtomicBool>, session_mgr: &Arc<RwLock<SessionManager>>) -> Self {
        NativeHands {
            env: Env::in_force(),
            jobs: Jobs::shared().clone(),
            told: native_model::Told::shared().clone(),
            in_turn: in_turn.clone(),
            session_mgr: session_mgr.clone(),
        }
    }
}

/// The native model a typed name means: an id of the catalogue, whatever
/// its case. The error names the catalogue.
pub(super) fn native_model_choice(wanted: &str) -> Result<&'static NativeModel, String> {
    let wanted = wanted.trim();
    contract::CATALOGUE.iter().find(|m| m.id.eq_ignore_ascii_case(wanted)).ok_or_else(|| {
        let ids: Vec<&str> = contract::CATALOGUE.iter().map(|m| m.id).collect();
        format!("'{wanted}' is not a native model. The catalogue (experimental): {}. /model alone picks from the list.", ids.join(", "))
    })
}

/// The selector of the catalogue's models, and the state that receives the
/// pick at the reconfigure flow's model step. The model kept loaded is the
/// first option as well as the default: the console's selector starts on
/// the first option whatever the default, so Enter keeps the model.
pub(super) fn native_model_selection(current: Option<&str>, oc: &config::OpenAiCompatConfig, hands: NativeHands) -> (SetupPrompt, OpenAiCompatSetupState) {
    let (question, ids) = native_model::catalogue_question(current, &hands.env, &|model| oc.native_context(model));
    let prompt = SetupPrompt {
        field_type: SetupFieldType::Selector as i32,
        prompt: question,
        options: ids.clone(),
        default_value: ids.first().cloned().unwrap_or_default(),
    };
    let state = OpenAiCompatSetupState {
        preset: OpenAiCompatPreset::Native,
        current_endpoint: None,
        current_bearer: None,
        current_model: current.map(str::to_string),
        // A native model has no endpoint and no bearer to carry to the step.
        step: OpenAiCompatSetupStep::AwaitingModelSelection { endpoint: String::new(), bearer: None, models: ids },
        // The pick moves the model alone, as `/model` on a server preset.
        model_only: true,
        gateway: None,
        native: Some(hands),
    };
    (prompt, state)
}

async fn say(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, content: String, kind: SystemMessageType) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: kind as i32 })),
        }))
        .await;
}

/// What asking for a model came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Loaded {
    /// Another model than before, or the first.
    Changed,
    /// The model it was already.
    AsItWas,
    /// The model it was already, whose server embrad no longer started: it
    /// is started again (`native_model::ask_again_if_halted`).
    Restarted,
}

/// Why the configuration is as it was, in the words of `/native`.
fn not_changed(why: config::UpdateError) -> String {
    match why {
        config::UpdateError::Read(e) => format!("the configuration could not be read ({e})"),
        config::UpdateError::Write(e) => format!("the configuration could not be saved ({e})"),
    }
}

/// Why a model was not loaded, and what the configuration says of it now.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NotLoaded {
    /// Nothing was changed.
    Refused(String),
    /// The configuration asks for the model, and the record embrad follows
    /// does not say so: the brain writes it from the configuration at its
    /// next start.
    Unrecorded(String),
    /// The configuration asks for the model, whose server had halted, and
    /// embrad was not brought to start it again.
    StillHalted(String),
}

impl NotLoaded {
    fn words(&self, model: &NativeModel) -> String {
        match self {
            NotLoaded::Refused(why) => format!("{} was not loaded: {why}. Nothing was changed.", model.id),
            NotLoaded::Unrecorded(why) => format!(
                "{} is the model the configuration asks for now, and it was not loaded: {why}. The brain writes the record that embrad follows again at its next start.",
                model.id
            ),
            NotLoaded::StillHalted(why) => format!("{0} is the model the configuration asks for, and its server was not started again: {why}. /native use {0} tries it once more.", model.id),
        }
    }
}

/// Ask for `model` to be kept loaded, with a window of `window` tokens when
/// one is asked for with it: the stored configuration names the model and
/// keeps the window as the model's own, the record embrad follows is
/// written from it, and the health probe is asked to look. Returns the
/// configuration and what the asking came to.
pub(super) async fn load_native_model(
    model: &'static NativeModel,
    window: Option<u32>,
    db: &Arc<WardsonDbClient>,
    env: &Env,
) -> Result<(config::SystemConfig, Loaded), NotLoaded> {
    // Whatever led here: no configuration names a model whose terms are
    // not accepted on this machine. The callers say it with the policy's
    // notice before they come this far (`pick_native_model`).
    if !contract::terms_settled(model, &env.terms()) {
        return Err(NotLoaded::Refused(
            contract::terms_open_words(model).unwrap_or_else(|| format!("the terms of {} are not accepted on this machine", model.id)),
        ));
    }
    let (cfg, was) = config::update(db, |cfg| {
        // The window the model is kept loaded with until now, when it is
        // the model kept loaded.
        let was = (cfg.openai_compat.native_model == model.id).then(|| cfg.openai_compat.native_context(model));
        if was.is_none() {
            cfg.openai_compat.set_model(OpenAiCompatPreset::Native, model.id);
        }
        if let Some(tokens) = window {
            cfg.openai_compat.native_context_by_model.insert(model.id.to_string(), tokens);
        }
        was
    })
    .await
    .map_err(|why| NotLoaded::Refused(not_changed(why)))?;
    // The record also when the configuration said it already: one that was
    // lost is written again.
    native_model::follow(env, &cfg.openai_compat).map_err(NotLoaded::Unrecorded)?;
    // Another model than before, or the same one with another window:
    // either is another record, and embrad loads anew.
    let loaded = match was != Some(cfg.openai_compat.native_context(model)) {
        true => Loaded::Changed,
        false if native_model::ask_again_if_halted(env).await.map_err(NotLoaded::StillHalted)? => Loaded::Restarted,
        false => Loaded::AsItWas,
    };
    crate::provider::health::request_probe();
    Ok((cfg, loaded))
}

/// What a load says, by whether a native model leads the session; with the
/// window, when one was asked for with the model.
fn loaded_words(cfg: &config::SystemConfig, model: &NativeModel, loaded: Loaded, window: Option<u32>) -> String {
    let leads = ProviderKind::from_str(&cfg.api_provider) == Some(ProviderKind::Native);
    let switch = "Switch to it with /provider native when ready.";
    let with = window.map(|tokens| format!(" with a context window of {tokens} tokens")).unwrap_or_default();
    let also = window.map(|tokens| format!(", with a context window of {tokens} tokens")).unwrap_or_default();
    match (leads, loaded) {
        (true, Loaded::Changed) => format!(
            "Native model set to {}{with} (experimental). embrad loads it within seconds, and your next message waits for it.",
            model.id
        ),
        (true, Loaded::AsItWas) => format!("{} is the native model already{also}.", model.id),
        (false, Loaded::Changed) => format!("{} is asked for{with} (experimental): embrad loads it within seconds. {switch}", model.id),
        (false, Loaded::AsItWas) => format!("{} is asked for already{also}. {switch}", model.id),
        (leads, Loaded::Restarted) => format!(
            "{} is asked for again: its model server had ended three times before it answered and was no longer started. embrad starts it now{}",
            model.id,
            if leads { ", and your next message waits for it.".to_string() } else { format!(". {switch}") }
        ),
    }
}

/// Load, and say it; the status bar gets the new Brain when a native model
/// leads the session. `of_memory` is what the console is told of memory
/// after the load's own sentence, as a warning, when the machine is short
/// for the model (`native_model::ask`): a load that follows an install was
/// told when the install began, and one that was asked for twice was told
/// the first time.
async fn load_and_say(
    model: &'static NativeModel,
    window: Option<u32>,
    of_memory: Option<String>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
    hands: &NativeHands,
) {
    match load_native_model(model, window, db, &hands.env).await {
        Ok((cfg, loaded)) => {
            say(tx, loaded_words(&cfg, model, loaded, window), SystemMessageType::Info).await;
            if let Some(note) = of_memory {
                say(tx, note, SystemMessageType::Warning).await;
            }
            if loaded == Loaded::Changed && ProviderKind::from_str(&cfg.api_provider) == Some(ProviderKind::Native) {
                send_brain_status(tx, db, &cfg, &hands.session_mgr, model.id).await;
            }
        }
        Err(why) => say(tx, why.words(model), SystemMessageType::Error).await,
    }
}

/// Resolves when no turn is marked as running, looked at every second.
pub(super) async fn until_no_turn(in_turn: Arc<AtomicBool>) {
    while in_turn.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The pick of a native model, with a window of `window` tokens when one is
/// asked for with it (`/native use <model> <tokens>`); else with the window
/// the configuration keeps for the model, or its default. One whose file is
/// on the machine and checked is loaded now. Any other is installed first
/// by the updater (a file that is there is checked, a download that stopped
/// goes on, a missing one is downloaded), the console follows the job's
/// lines, and the model is loaded when the job is done: between turns, and
/// whether or not the console is still there.
///
/// A pick whose load takes more than the machine has free is told so and
/// changes nothing; the same pick once more is made (`native_model::ask`).
pub(super) async fn pick_native_model(
    model: &'static NativeModel,
    window: Option<u32>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
    hands: &NativeHands,
) {
    let env = &hands.env;
    // A model that comes with a policy on its use: its notice, and the way
    // to accept it, before anything is installed or loaded.
    if let Some(refusal) = native_model::terms_refusal(model, env, "loaded") {
        return say(tx, refusal, SystemMessageType::Error).await;
    }
    if let Some(tokens) = window
        && let Err(why) = model.context_ok(tokens)
    {
        return say(tx, format!("{why}. Nothing was changed."), SystemMessageType::Error).await;
    }
    let installed = contract::installed(model, &env.models) == Installed::Verified;
    let busy = |running: native_model::jobs::Running| {
        let how_far = running.last_line.map(|line| format!(" ({line})")).unwrap_or_default();
        format!(
            "{} was not installed: the {} of {} runs{how_far}, and one job runs at a time. Pick again when it is done.",
            model.id,
            running.kind.noun(),
            running.model.id
        )
    };
    // Before anything is said of memory: a pick that cannot begin is not
    // asked for twice.
    if !installed
        && let Some(running) = hands.jobs.running()
    {
        return say(tx, busy(running), SystemMessageType::Error).await;
    }
    // Read before anything is asked for: the model server that runs now
    // still holds what the next one gets.
    let machine = native_model::machine_memory(env);
    let context = match window {
        Some(tokens) => tokens,
        None => config::load_config(db).await.map(|cfg| cfg.openai_compat.native_context(model)).unwrap_or(model.default_context),
    };
    let images = native_model::would_read_images(model, env);
    // A model that is not installed is loaded when its install is done, so
    // its pick is a load as well. An ask the record makes already loads
    // nothing, and is told as it always was.
    let of_memory = if !installed || native_model::asks_for_a_load(env, model, context) {
        match native_model::ask(&hands.told, model, context, images, machine, native_model::Place::IN_A_SESSION) {
            native_model::Asked::Held(note) => return say(tx, note, SystemMessageType::Warning).await,
            native_model::Asked::Made(note) => note,
            native_model::Asked::MadeWhenAskedAgain => None,
        }
    } else {
        native_model::memory_note(model, context, images, machine, native_model::Place::InASession { kept_with: Some(context) }).map(|note| note.text)
    };
    if installed {
        return load_and_say(model, window, of_memory, tx, db, hands).await;
    }
    let events = match hands.jobs.start(env, JobKind::Install, model) {
        Ok(events) => events,
        Err(running) => return say(tx, busy(running), SystemMessageType::Error).await,
    };
    say(
        tx,
        format!(
            "{} is not ready on this machine: its files ({} MB, and {} MB to read images) are installed and checked first, and the lines below follow the updater. The session stays usable; the model is loaded when the job is done.",
            model.id,
            mb(model.bytes),
            mb(model.images.bytes)
        ),
        SystemMessageType::Info,
    )
    .await;
    // Said now, while the download can still be stopped (/native cancel),
    // and not again when it is done.
    if let Some(note) = of_memory {
        say(tx, note, SystemMessageType::Warning).await;
    }
    let (tx, db, hands) = (tx.clone(), db.clone(), hands.clone());
    tokio::spawn(async move { after_install(model, window, events, &tx, &db, &hands).await });
}

/// Follow an install to its end, then load the model or say why not.
async fn after_install(
    model: &'static NativeModel,
    window: Option<u32>,
    mut events: broadcast::Receiver<JobEvent>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
    hands: &NativeHands,
) {
    let end = loop {
        match events.recv().await {
            // A console that left gets none of it; the job goes on.
            Ok(JobEvent::Line(line)) => say(tx, line, SystemMessageType::Info).await,
            Ok(JobEvent::Ended(end)) => break end,
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => {
                break hands.jobs.last().map(|last| last.end).unwrap_or_else(|| JobEnd::Failed("its end was not heard".to_string()));
            }
        }
    };
    match end {
        JobEnd::Done | JobEnd::Nothing(_) => {
            until_no_turn(hands.in_turn.clone()).await;
            load_and_say(model, window, None, tx, db, hands).await;
        }
        JobEnd::Refused(why) | JobEnd::Failed(why) => {
            say(tx, format!("{} was not installed: {why}. The model in use is unchanged.", model.id), SystemMessageType::Error).await
        }
        JobEnd::Stopped => {
            say(
                tx,
                format!("The install of {} was stopped. What arrived is kept, and the next pick goes on from it. The model in use is unchanged.", model.id),
                SystemMessageType::Info,
            )
            .await
        }
    }
}

/// `/model` while a native model leads the session, and the model step of
/// `/provider --setup native`: no name opens the selector of the catalogue,
/// a name is the pick.
pub(super) async fn handle_native_model_command(
    wanted: &str,
    cfg: &config::SystemConfig,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
    pending: &Arc<Mutex<Option<OpenAiCompatSetupState>>>,
    hands: NativeHands,
) {
    if wanted.is_empty() {
        let (prompt, state) = native_model_selection(non_empty(&cfg.openai_compat.native_model).as_deref(), &cfg.openai_compat, hands);
        *pending.lock().await = Some(state);
        let _ = tx.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::Setup(prompt)) })).await;
        return;
    }
    match native_model_choice(wanted) {
        Ok(model) => pick_native_model(model, None, tx, db, &hands).await,
        Err(why) => say(tx, why, SystemMessageType::Error).await,
    }
}

/// What `/effort` does while a native model leads the session, and says:
/// the change, if any, is made in `oc`; `true` when there is one to save.
/// The words are the model's family's (`native::Dialect`): a family
/// without levels thinks or does not, and its stored word for "off" is the
/// level `low`, so that the one set of levels stays the configuration's; a
/// family with levels takes its own, and no other word reaches the server;
/// a family whose template has no switch is at its least level where the
/// others are off, and is told so. A family with levels carries its level
/// in its prompt, so the reply to a change says what the next message
/// reads again for it ([`takes_effect`]).
pub(super) fn apply_native_effort(args: &str, oc: &mut config::OpenAiCompatConfig) -> (bool, String, SystemMessageType) {
    let Some(model) = non_empty(&oc.native_model) else {
        return (false, config::PresetNotReady::NoModel(OpenAiCompatPreset::Native).to_string(), SystemMessageType::Error);
    };
    if let Some(stored) = oc.native_model_of_another_release() {
        return (false, native_model::not_of_this_release(stored), SystemMessageType::Error);
    }
    native_effort(crate::provider::openai_compat::native::family_of(&model), &model, args, oc)
}

/// What `/effort` says of the next message on a native model whose family
/// has levels: that the change takes effect there, and, when the level the
/// prompt carries is another than `before`, what the model server reads
/// again for it (`native::Rereads`). A setting that leaves the prompt as it
/// was (the family's own level by its name, `off` at the least level of a
/// family without a switch) costs no reading and is told none.
fn takes_effect(family: contract::Family, before: &'static str, oc: &config::OpenAiCompatConfig) -> &'static str {
    use crate::provider::openai_compat::native::{Rereads, dialect, prompt_level};
    let another = prompt_level(family, oc.effort_for_preset(OpenAiCompatPreset::Native)) != before;
    match dialect(family).rereads {
        Rereads::Prompt if another => {
            "Takes effect on your next message, which reads the whole prompt again, the tool list included: this model's level is part of its prompt."
        }
        Rereads::Conversation if another => {
            "Takes effect on your next message, which reads the conversation again, and the tool list too unless the session began with a short message: this model's level is part of its prompt."
        }
        Rereads::Nothing | Rereads::Conversation | Rereads::Prompt => "Takes effect on your next message.",
    }
}

/// What `/effort` alone says of a change, by what the family's server
/// reads again for one.
fn a_change_takes_effect(family: contract::Family) -> &'static str {
    use crate::provider::openai_compat::native::{Rereads, dialect};
    match dialect(family).rereads {
        Rereads::Nothing => "A change takes effect on your next message.",
        Rereads::Conversation => "A change takes effect on your next message, which then reads the conversation again.",
        Rereads::Prompt => "A change takes effect on your next message, which then reads the whole prompt again.",
    }
}

/// [`apply_native_effort`] for a model of `family`.
fn native_effort(family: contract::Family, model: &str, args: &str, oc: &mut config::OpenAiCompatConfig) -> (bool, String, SystemMessageType) {
    use crate::provider::openai_compat::native::{Thinks, dialect, prompt_level, thinking};
    let dialect = dialect(family);
    let word = args.trim().to_ascii_lowercase();
    let next = "Takes effect on your next message.";
    let Some(own) = dialect.own_level else {
        // On or off, and nothing between.
        let how = "A native model has no levels (experimental): /effort off answers without thinking first, /effort on thinks first.";
        return match word.as_str() {
            "" => {
                let now = if thinking(family, oc.effort_for_preset(OpenAiCompatPreset::Native)) == Thinks::Off { "off" } else { "on (the default)" };
                (false, format!("Thinking is {now} for {model}. {how} A change takes effect on your next message."), SystemMessageType::Info)
            }
            "off" | "low" => {
                oc.set_effort(OpenAiCompatPreset::Native, Some(dialect.off.to_string()));
                (
                    true,
                    format!("Thinking is off for {model}: it answers without thinking first. /effort on brings it back. {next}"),
                    SystemMessageType::Info,
                )
            }
            "on" | "reset" => {
                oc.set_effort(OpenAiCompatPreset::Native, None);
                (true, format!("Thinking is on for {model} (the default). {next}"), SystemMessageType::Info)
            }
            level if parse_effort_choice(level).is_some() => {
                oc.set_effort(OpenAiCompatPreset::Native, None);
                (
                    true,
                    format!("Thinking is on for {model}. A native model has no levels (experimental): any level but low is on, and low is off. {next}"),
                    SystemMessageType::Info,
                )
            }
            other => (false, format!("'{other}' is not on or off. {how}"), SystemMessageType::Error),
        };
    };
    // Levels of its own: the template refuses any other word, so none is stored.
    let levels = dialect.levels.join(", ");
    // The level the prompt carries now: a change of it is a change of the
    // prompt, and the reply says what the next message reads again for it.
    let before = prompt_level(family, oc.effort_for_preset(OpenAiCompatPreset::Native));
    // What off comes to: no thinking, or the least level of a family whose
    // template has no switch.
    let off_is = match dialect.least {
        None => "/effort off answers without thinking first".to_string(),
        Some(least) => format!("/effort off is its least ({least}): it has no switch, and thinks a little even then"),
    };
    let how = format!(
        "This native model (experimental) thinks at one of its levels ({levels}): /effort <level> sets one, /effort on is its own ({own}), and {off_is}."
    );
    match word.as_str() {
        "" => {
            let now = match (thinking(family, oc.effort_for_preset(OpenAiCompatPreset::Native)), dialect.least) {
                (Thinks::Off, None) => "off".to_string(),
                (Thinks::Off, Some(least)) => format!("at its least ({least})"),
                (Thinks::On(None), _) => format!("on at the model's own level, {own} (the default)"),
                (Thinks::On(Some(level)), _) => format!("on at {level}"),
            };
            (false, format!("Thinking is {now} for {model}. {how} {}", a_change_takes_effect(family)), SystemMessageType::Info)
        }
        off if off == "off" || off == dialect.off => {
            oc.set_effort(OpenAiCompatPreset::Native, Some(dialect.off.to_string()));
            let next = takes_effect(family, before, oc);
            let said = match dialect.least {
                None => format!("Thinking is off for {model}: it answers without thinking first. /effort on brings it back. {next}"),
                Some(least) => format!(
                    "Thinking is at its least ({least}) for {model}: it has no switch, and thinks a little before it answers even then. /effort on brings its own level back. {next}"
                ),
            };
            (true, said, SystemMessageType::Info)
        }
        "on" | "reset" => {
            oc.set_effort(OpenAiCompatPreset::Native, None);
            let next = takes_effect(family, before, oc);
            (true, format!("Thinking is on for {model} at its own level, {own} (the default). {next}"), SystemMessageType::Info)
        }
        level if dialect.levels.contains(&level) => {
            oc.set_effort(OpenAiCompatPreset::Native, Some(level.to_string()));
            let next = takes_effect(family, before, oc);
            (true, format!("Thinking is on for {model} at {level}. {next}"), SystemMessageType::Info)
        }
        level if parse_effort_choice(level).is_some() => {
            (false, format!("'{level}' is no level of {model}: it takes {levels}. Nothing was changed."), SystemMessageType::Error)
        }
        other => (false, format!("'{other}' is not on, off or a level. {how}"), SystemMessageType::Error),
    }
}

// ── /native ──────────────────────────────────────────────────────────────

/// The catalogue's ids, as a usage or a refusal names them.
fn catalogue_ids() -> String {
    contract::CATALOGUE.iter().map(|m| m.id).collect::<Vec<_>>().join(", ")
}

/// What a name that is no model answers.
fn not_a_model(name: &str) -> String {
    format!("'{name}' is not a native model; the catalogue: {}. /native help shows the forms.", catalogue_ids())
}

/// What `/native help` answers.
pub(super) fn native_usage() -> String {
    format!(
        "Usage: /native | /native install <model> | /native import | /native use <model> [<tokens>] | /native off | /native context [<tokens>|reset] | /native terms [<model>] | /native accept <model> | /native remove <model> | /native cancel\n  \
         A native model (experimental) runs on this machine; the catalogue: {}. /native shows the models, what is kept loaded, the model server and the job that runs. \
         install downloads a model's two files, the model file and the file it reads images through, and checks them; \
         import says how a file comes in through the web console, for a machine that cannot reach the source. \
         use loads a model, installing it first when it is not there, with a context window of its own when a number of tokens follows the model, whichever provider leads the session, \
         and off frees its memory, which is refused while a native model leads. /provider native switches to a loaded model, with no session open. \
         context is the window the loaded model is given. \
         A load that takes more memory than the machine has free is told so and changes nothing: asked for once more, it is made. \
         terms shows the licence each model keeps and the policy on its use a model comes with, and accept accepts such a policy on this machine: \
         a model that comes with one is installed, imported and loaded after that. \
         remove deletes a model's files, and the files of a model this release's catalogue does not have by the name /native lists them under. cancel stops the job that runs.",
        catalogue_ids()
    )
}

/// What `/native use`, `off` and `context` answer before a session: they
/// change the stored configuration, which the setup is still writing.
pub(super) const NATIVE_NOT_BEFORE_A_SESSION: &str = "Not run before setup is complete: /native use, off and context change the stored configuration, and the setup's own question chooses the model. /native, /native install, /native import, /native terms, /native accept, /native remove and /native cancel are answered now.";

/// What `/native import` answers. The upload itself is the web console's
/// (`PUT /api/models/<id>`, embra-web's `models.rs`): the brain holds
/// neither the file nor the console's token, and never prints the console's
/// URL. The source of each file is the catalogue's, where another machine
/// can fetch it.
pub(super) fn import_instructions() -> String {
    let files: Vec<String> = contract::CATALOGUE
        .iter()
        .map(|m| {
            format!(
                "for {}, {} ({} MB, from {}) and, to read images, {} ({} MB, from {})",
                m.id,
                m.file,
                mb(m.bytes),
                m.url(),
                m.images.file,
                mb(m.images.bytes),
                m.url_of(contract::Part::Images)
            )
        })
        .collect();
    format!(
        "A model's files come in through the web console, from a browser on another machine (experimental): in the sidebar, /native with the action import, then a file. \
         It is for a machine that cannot reach the catalogue's source. A model has two files, each sent by itself: {}. \
         The machine tells which file of which model it is by its size, checks it against the catalogue's sha256 while it arrives, and keeps nothing of a file that is not the catalogue's. \
         A model that comes with a policy on its use is taken after that policy is accepted on this machine (/native terms <model>, /native accept <model>). \
         A model runs once its model file is there and reads images once its image file is. /native use <model> loads it then.",
        files.join("; ")
    )
}

/// The forms of `/native` that work on the models' files and the jobs: the
/// machine's matters, answered before a session too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MachineAction {
    Show,
    Help,
    Install(&'static NativeModel),
    /// How a model's file comes in by upload: said, not done here.
    Import,
    /// The terms the models come with, or one model's in full.
    Terms(Option<&'static NativeModel>),
    /// The operator's acceptance of the policy a model comes with.
    Accept(&'static NativeModel),
    Remove(&'static NativeModel),
    Cancel,
}

/// The forms that change what the stored configuration keeps loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoredAction {
    /// A model, and the window it is loaded with when one follows it.
    Use(&'static NativeModel, Option<u32>),
    Off,
    Context(ContextAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContextAction {
    Show,
    Set(u32),
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NativeAction {
    Machine(MachineAction),
    Stored(StoredAction),
    /// Remove the files of a model this release's catalogue does not have:
    /// the name of its directory as it was typed (`/native` lists it in
    /// lower case, as every id is).
    RemoveOther(String),
    /// What was wrong with the command, in a sentence.
    Refused(String),
}

/// Read `/native`'s arguments; pure.
pub(super) fn parse_native(args: &str) -> NativeAction {
    let mut words = args.split_whitespace();
    let verb = words.next().unwrap_or("").to_ascii_lowercase();
    let (first, second) = (words.next(), words.next());
    // Whether more than one word follows the form's own, and more than two.
    let (more, still_more) = (second.is_some(), words.next().is_some());
    let refused = |what: String| NativeAction::Refused(format!("{what} /native help shows the forms."));
    // 65536, or 65,536 as a figure is written.
    let tokens_of = |word: &str| word.replace([',', '_'], "").parse::<u32>().map_err(|_| format!("'{}' is not a number of tokens.", word.chars().take(40).collect::<String>()));
    // A form that takes nothing after its word.
    let alone = |action: NativeAction| match first {
        None => action,
        Some(_) => refused(format!("/native {verb} takes nothing after it.")),
    };
    // A form that takes one model of the catalogue.
    let model = |action: fn(&'static NativeModel) -> NativeAction| match (first, more) {
        (Some(name), false) => match contract::CATALOGUE.iter().find(|m| m.id.eq_ignore_ascii_case(name)) {
            Some(model) => action(model),
            None => NativeAction::Refused(not_a_model(name)),
        },
        _ => refused(format!("/native {verb} takes one model: {}.", catalogue_ids())),
    };
    match verb.as_str() {
        "" | "status" | "list" => alone(NativeAction::Machine(MachineAction::Show)),
        "help" => alone(NativeAction::Machine(MachineAction::Help)),
        "import" => alone(NativeAction::Machine(MachineAction::Import)),
        "cancel" => alone(NativeAction::Machine(MachineAction::Cancel)),
        "off" => alone(NativeAction::Stored(StoredAction::Off)),
        "install" => model(|m| NativeAction::Machine(MachineAction::Install(m))),
        "accept" => model(|m| NativeAction::Machine(MachineAction::Accept(m))),
        // Every model's, or one model's in full.
        "terms" if first.is_none() => NativeAction::Machine(MachineAction::Terms(None)),
        "terms" => model(|m| NativeAction::Machine(MachineAction::Terms(Some(m)))),
        // A model of the catalogue, or the directory of one it does not
        // have, by the name `/native` lists it under. Whether such a
        // directory is there is looked at when the command runs.
        "remove" => match (first, more) {
            (Some(name), false) if contract::CATALOGUE.iter().all(|m| !m.id.eq_ignore_ascii_case(name)) && contract::id_shaped(&name.to_ascii_lowercase()) => {
                NativeAction::RemoveOther(name.to_string())
            }
            _ => model(|m| NativeAction::Machine(MachineAction::Remove(m))),
        },
        // One model, and after it the window it is loaded with, when the
        // model gets one of its own.
        "use" => match (second, still_more) {
            (None, _) => model(|m| NativeAction::Stored(StoredAction::Use(m, None))),
            (Some(word), false) => match (first.and_then(|name| contract::CATALOGUE.iter().find(|m| m.id.eq_ignore_ascii_case(name))), tokens_of(word)) {
                (None, _) => refused(format!("'{}' is not a native model; the catalogue: {}.", first.unwrap_or_default(), catalogue_ids())),
                (Some(_), Err(why)) => refused(why),
                (Some(model), Ok(tokens)) => NativeAction::Stored(StoredAction::Use(model, Some(tokens))),
            },
            (Some(_), true) => refused("/native use takes one model and, after it, one number of tokens.".to_string()),
        },
        "context" => match (first, more) {
            (None, _) => NativeAction::Stored(StoredAction::Context(ContextAction::Show)),
            (Some(word), false) if word.eq_ignore_ascii_case("reset") => NativeAction::Stored(StoredAction::Context(ContextAction::Reset)),
            (Some(word), false) => match tokens_of(word) {
                Ok(tokens) => NativeAction::Stored(StoredAction::Context(ContextAction::Set(tokens))),
                Err(why) => refused(why),
            },
            (Some(_), true) => refused("/native context takes one number of tokens, or reset.".to_string()),
        },
        other => refused(format!("'{}' is not a form of /native.", other.chars().take(40).collect::<String>())),
    }
}

/// How a job ended, for the line that shows the last one.
fn end_words(end: &JobEnd) -> String {
    match end {
        JobEnd::Done => "done".to_string(),
        JobEnd::Nothing(line) => line.clone(),
        JobEnd::Refused(why) | JobEnd::Failed(why) => format!("it did not finish ({why})"),
        JobEnd::Stopped => "stopped".to_string(),
    }
}

/// `/native`: the models' files as the updater lists them, what embrad is
/// asked to keep loaded, what it says of the model server, and the job that
/// runs or ran last. `cfg` is the stored configuration when there is one:
/// before a session there may be none, and the record says what is asked.
pub(super) async fn show_native(env: &Env, jobs: &Jobs, cfg: Option<&config::SystemConfig>) -> String {
    let mut lines = vec!["Native models (experimental): a model that runs on this machine.".to_string()];
    match native_model::jobs::list(env).await {
        Ok(listed) => lines.extend(listed.lines().map(|line| format!("  {line}"))),
        Err(why) => lines.push(format!("  The models' files could not be listed: {why}.")),
    }
    let (wanted, _) = env.records();
    lines.push(match wanted {
        Ok(Some(wanted)) => {
            let thinking = cfg.map(|cfg| {
                use crate::provider::openai_compat::native::{Thinks, dialect, thinking};
                let stored = cfg.openai_compat.native_effort_by_model.get(wanted.model.id).map(String::as_str);
                match (thinking(wanted.model.family, stored), dialect(wanted.model.family).least) {
                    (Thinks::Off, None) => ", thinking off".to_string(),
                    (Thinks::Off, Some(least)) => format!(", thinking at its least ({least})"),
                    (Thinks::On(None), _) => ", thinking on".to_string(),
                    (Thinks::On(Some(level)), _) => format!(", thinking on at {level}"),
                }
            });
            let leads = cfg.is_some_and(|cfg| ProviderKind::from_str(&cfg.api_provider) == Some(ProviderKind::Native));
            format!(
                "  Kept loaded: {}, context window {}{}.{}",
                wanted.model.id,
                wanted.context,
                thinking.unwrap_or_default(),
                if leads { " It leads the session." } else { "" }
            )
        }
        Ok(None) => "  Kept loaded: none. /native use <model> loads one.".to_string(),
        // Settings another release wrote for a model this one's catalogue
        // does not have: embrad takes none of them, and the record's own
        // refusal names the model (`model=<name>: …`).
        Err(why) => match native_model::stale_model(&why) {
            Some(model) => format!("  Kept loaded: none. The settings ask for {model}, which is no model of this release's catalogue: /native use <model> asks for one it has."),
            None => format!("  Kept loaded: the settings cannot be read ({why})."),
        },
    });
    if let Some(words) = native_model::server_words_with_backend(env) {
        lines.push(format!("  The model server: {words}."));
    }
    let removing = jobs.removing();
    match (jobs.running(), jobs.last()) {
        (Some(running), _) => {
            let how_far = running.last_line.map(|line| format!(": {line}")).unwrap_or_default();
            lines.push(format!("  The {} of {} runs{how_far}. /native cancel stops it.", running.kind.noun(), running.model.id));
        }
        (None, _) if removing.is_some() => {
            lines.push(format!("  The removal of {} runs: the files of a model this release's catalogue does not have.", removing.unwrap_or_default()));
        }
        (None, _) if contract::job_running(&env.models) => {
            lines.push("  A model job runs that this brain did not start: an upload through the web console.".to_string());
        }
        (None, Some(last)) => lines.push(format!("  The last job, the {} of {}: {}.", last.kind.noun(), last.model.id, end_words(&last.end))),
        (None, None) => {}
    }
    lines.push("  /native help shows the forms.".to_string());
    lines.join("\n")
}

/// Start a job on a model's file and follow it for the console that asked.
/// An install of a model whose terms are not accepted on this machine is
/// not started: the console is shown the policy's notice and the way to
/// accept it. (The updater would refuse the same install.)
async fn start_job(kind: JobKind, model: &'static NativeModel, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, env: &Env, jobs: &Jobs) {
    if kind == JobKind::Install
        && let Some(refusal) = native_model::terms_refusal(model, env, "installed")
    {
        return say(tx, refusal, SystemMessageType::Error).await;
    }
    let events = match jobs.start(env, kind, model) {
        Ok(events) => events,
        Err(running) => {
            let how_far = running.last_line.map(|line| format!(" ({line})")).unwrap_or_default();
            say(
                tx,
                format!(
                    "Not started: the {} of {} runs{how_far}, and one job runs at a time. /native cancel stops it.",
                    running.kind.noun(),
                    running.model.id
                ),
                SystemMessageType::Error,
            )
            .await;
            return;
        }
    };
    let started = match kind {
        JobKind::Install => format!(
            "Installing {}: its model file ({} MB) and its image file ({} MB) are downloaded and checked, a file that is there already is left alone, and the lines below follow the updater. The session stays usable; /native cancel stops it.",
            model.id,
            mb(model.bytes),
            mb(model.images.bytes)
        ),
        JobKind::Remove => format!("Removing the files of {}.", model.id),
    };
    say(tx, started, SystemMessageType::Info).await;
    let (tx, env) = (tx.clone(), env.clone());
    tokio::spawn(async move { follow_to_the_end(kind, model, events, &tx, &env).await });
}

/// A job's lines to the console that started it, then how it ended.
async fn follow_to_the_end(
    kind: JobKind,
    model: &'static NativeModel,
    mut events: broadcast::Receiver<JobEvent>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    env: &Env,
) {
    let end = loop {
        match events.recv().await {
            Ok(JobEvent::Line(line)) => say(tx, line, SystemMessageType::Info).await,
            Ok(JobEvent::Ended(end)) => break end,
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    };
    let (said, how) = match (kind, end) {
        // An install for the model that is kept loaded brought a file the
        // model server was started without (its image file): embrad sees it
        // and starts the server again.
        (JobKind::Install, JobEnd::Done) if env.records().0.is_ok_and(|wanted| wanted.is_some_and(|wanted| wanted.model.id == model.id)) => (
            format!(
                "{} is installed. It is the model kept loaded: the model server starts again with what the install brought, and a call that runs on it now is cut.",
                model.id
            ),
            SystemMessageType::Info,
        ),
        (JobKind::Install, JobEnd::Done) => (format!("{} is installed. /native use {} loads it.", model.id, model.id), SystemMessageType::Info),
        // The updater's own last line said it.
        (JobKind::Remove, JobEnd::Done) | (_, JobEnd::Nothing(_)) => return,
        (_, JobEnd::Refused(why) | JobEnd::Failed(why)) => {
            (format!("The {} of {} did not finish: {why}.", kind.noun(), model.id), SystemMessageType::Error)
        }
        (JobKind::Install, JobEnd::Stopped) => (
            format!("The download of {} was stopped. What arrived is kept, and the next install goes on from it.", model.id),
            SystemMessageType::Info,
        ),
        (JobKind::Remove, JobEnd::Stopped) => (format!("The removal of {} was stopped.", model.id), SystemMessageType::Info),
    };
    say(tx, said, how).await;
}

/// The forms of `/native` that need no stored configuration.
async fn machine_action(
    action: MachineAction,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    env: &Env,
    jobs: &Jobs,
    cfg: Option<&config::SystemConfig>,
) {
    match action {
        MachineAction::Show => say(tx, show_native(env, jobs, cfg).await, SystemMessageType::Info).await,
        MachineAction::Help => say(tx, native_usage(), SystemMessageType::Info).await,
        MachineAction::Import => say(tx, import_instructions(), SystemMessageType::Info).await,
        MachineAction::Terms(None) => say(tx, native_model::terms_of_all(env), SystemMessageType::Info).await,
        MachineAction::Terms(Some(model)) => say(tx, native_model::terms_of_one(model, env), SystemMessageType::Info).await,
        MachineAction::Accept(model) => match native_model::accept_by_command(model, env) {
            Ok(said) => {
                say(tx, said, SystemMessageType::Info).await;
                // embrad starts a model that waited for this at its next
                // look, and the provider's line follows it.
                crate::provider::health::request_probe();
            }
            Err(why) => say(tx, format!("Not accepted: {why}. Nothing was changed."), SystemMessageType::Error).await,
        },
        MachineAction::Install(model) => start_job(JobKind::Install, model, tx, env, jobs).await,
        MachineAction::Remove(model) => start_job(JobKind::Remove, model, tx, env, jobs).await,
        MachineAction::Cancel => {
            let said = match (jobs.stop(), jobs.removing()) {
                (Some(running), _) => format!("Stopping the {} of {}.", running.kind.noun(), running.model.id),
                (None, Some(name)) => format!("The removal of {name} is one run of the updater's and is not stopped: it ends by itself."),
                (None, None) if contract::job_running(&env.models) => {
                    "The model job that runs was not started by this brain (an upload through the web console): it ends with its upload.".to_string()
                }
                (None, None) => "No model job runs.".to_string(),
            };
            say(tx, said, SystemMessageType::Info).await;
        }
    }
}

/// `/native remove <name>` for a name that is no model of the catalogue: the
/// files a release whose catalogue has that model left on DATA. Only a
/// directory that is there is removed, and any other name is answered as a
/// name that is no model. One job at a time changes the models' directory:
/// while this brain's own job or another such removal runs nothing is
/// started, and the updater refuses under a job of anybody else's.
async fn remove_other(typed: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, env: &Env, jobs: &Jobs) {
    let name = &typed.to_ascii_lowercase();
    if !contract::others(&env.models).iter().any(|other| other == name) {
        return say(tx, not_a_model(typed), SystemMessageType::Error).await;
    }
    if let Some(running) = jobs.running() {
        let how_far = running.last_line.map(|line| format!(" ({line})")).unwrap_or_default();
        let said = format!("Not started: the {} of {} runs{how_far}, and one job runs at a time. /native cancel stops it.", running.kind.noun(), running.model.id);
        return say(tx, said, SystemMessageType::Error).await;
    }
    if let Some(other) = jobs.removing() {
        return say(tx, format!("Not started: the removal of {other} runs, and one job runs at a time."), SystemMessageType::Error).await;
    }
    say(tx, format!("Removing the files of {name}, a model this release's catalogue does not have."), SystemMessageType::Info).await;
    match native_model::jobs::remove_other(env, jobs, name).await {
        Ok(said) => say(tx, said, SystemMessageType::Info).await,
        Err(why) => say(tx, format!("The removal of {name} did not finish: {why}."), SystemMessageType::Error).await,
    }
}

/// `/native off`: no model is kept loaded any more. Refused while a native
/// model leads the session, which would be left without its model.
async fn native_off(tx: &mpsc::Sender<Result<ConversationResponse, Status>>, db: &Arc<WardsonDbClient>, env: &Env) {
    // The model that was kept loaded, and whether a native model leads.
    let freed = config::update(db, |cfg| {
        let model = non_empty(&cfg.openai_compat.native_model);
        let leads = ProviderKind::from_str(&cfg.api_provider) == Some(ProviderKind::Native);
        if !leads {
            cfg.openai_compat.native_model.clear();
        }
        (model, leads)
    })
    .await;
    let (cfg, (model, leads)) = match freed {
        Ok(freed) => freed,
        Err(why) => return say(tx, format!("/native off: {}. Nothing was changed.", not_changed(why)), SystemMessageType::Error).await,
    };
    if leads {
        // The model stored for it may be one this release's catalogue does
        // not have: then it has none to lose, and another model is a way on.
        let said = match model.filter(|stored| contract::by_id(stored).is_none()) {
            Some(stored) => format!(
                "Not changed: a native model leads the session, and the one stored for it, {stored}, is no model of this release's catalogue. /native use <model> asks for a model the catalogue has; or switch to another provider first (/provider <name>, with no session open), then /native off."
            ),
            None => "Not freed: a native model leads the session, and /native off would leave it without its model. Switch to another provider first (/provider <name>, with no session open), then /native off.".to_string(),
        };
        return say(tx, said, SystemMessageType::Error).await;
    }
    let Some(model) = model else {
        // A record that asks for one all the same is put right.
        let _ = native_model::follow(env, &cfg.openai_compat);
        return say(tx, "No native model is kept loaded.".to_string(), SystemMessageType::Info).await;
    };
    match native_model::follow(env, &cfg.openai_compat) {
        // A model an earlier release's catalogue had: this release loaded
        // nothing for it, and no command loads it again.
        Ok(_) if contract::by_id(&model).is_none() => {
            say(
                tx,
                format!("{model} is no longer asked for: it is no model of this release's catalogue, and nothing was loaded for it. /native use <model> asks for one the catalogue has."),
                SystemMessageType::Info,
            )
            .await
        }
        Ok(_) => {
            say(
                tx,
                format!(
                    "{model} is no longer kept loaded (experimental): embrad ends the model server within seconds, and its memory is free. /native use {model} loads it again."
                ),
                SystemMessageType::Info,
            )
            .await
        }
        Err(why) => say(tx, format!("/native off: {why}. The brain writes the record again at its next start."), SystemMessageType::Error).await,
    }
}

/// `/native context`: the window the model kept loaded is given. A change
/// is a new record: embrad ends the model server and starts it again. A
/// larger window whose load takes more than the machine has free is told so
/// and changes nothing; the same window once more is set
/// (`native_model::ask`). A smaller one takes less than what is kept loaded
/// now, and is set at once.
async fn native_context(action: ContextAction, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, db: &Arc<WardsonDbClient>, hands: &NativeHands) {
    let env = &hands.env;
    let cfg = match config::load_config(db).await {
        Ok(cfg) => cfg,
        Err(e) => return say(tx, format!("/native context: {}. Nothing was changed.", not_changed(config::UpdateError::Read(e))), SystemMessageType::Error).await,
    };
    let Some(model) = cfg.openai_compat.chosen_native_model() else {
        let why = match cfg.openai_compat.native_model_of_another_release() {
            Some(stored) => native_model::not_of_this_release(stored),
            None => config::PresetNotReady::NoModel(OpenAiCompatPreset::Native).to_string(),
        };
        return say(tx, why, SystemMessageType::Error).await;
    };
    let current = cfg.openai_compat.native_context(model);
    let stored = cfg.openai_compat.native_context_by_model.get(model.id).copied();
    // The window asked for, and the figure the configuration keeps for it:
    // none is the model's default.
    let (wanted, keep) = match action {
        ContextAction::Show => {
            let whose = if stored.is_some() { "set with /native context" } else { "the default" };
            return say(
                tx,
                format!(
                    "{} is kept loaded with a context window of {current} tokens ({whose}). {} takes {} to {} tokens. /native context <tokens> loads it again with another window; a larger one takes more memory. /native context reset goes back to {}.",
                    model.id,
                    model.label,
                    contract::SMALLEST_CONTEXT,
                    model.largest_context,
                    model.default_context
                ),
                SystemMessageType::Info,
            )
            .await;
        }
        ContextAction::Set(tokens) => match model.context_ok(tokens) {
            Ok(tokens) => (tokens, Some(tokens)),
            Err(why) => return say(tx, format!("{why}. Nothing was changed."), SystemMessageType::Error).await,
        },
        ContextAction::Reset => (model.default_context, None),
    };
    if keep == stored {
        return say(tx, format!("{} is kept loaded with a context window of {current} tokens already.", model.id), SystemMessageType::Info).await;
    }
    // Read before the record changes: the model server that runs now still
    // holds what the next one gets.
    let machine = native_model::machine_memory(env);
    let images = native_model::would_read_images(model, env);
    let place = native_model::Place::InASession { kept_with: Some(current) };
    let of_memory = if wanted > current {
        match native_model::ask(&hands.told, model, wanted, images, machine, place) {
            native_model::Asked::Held(note) => return say(tx, note, SystemMessageType::Warning).await,
            native_model::Asked::Made(note) => note,
            native_model::Asked::MadeWhenAskedAgain => None,
        }
    } else if wanted < current {
        native_model::memory_note(model, wanted, images, machine, place).map(|note| note.text)
    } else {
        None
    };
    let stored = config::update(db, |cfg| match keep {
        Some(tokens) => cfg.openai_compat.native_context_by_model.insert(model.id.to_string(), tokens),
        None => cfg.openai_compat.native_context_by_model.remove(model.id),
    })
    .await;
    let cfg = match stored {
        Ok((cfg, _)) => cfg,
        Err(why) => return say(tx, format!("/native context: {}. Nothing was changed.", not_changed(why)), SystemMessageType::Error).await,
    };
    if let Err(why) = native_model::follow(env, &cfg.openai_compat) {
        return say(tx, format!("/native context: {why}. The brain writes the record again at its next start."), SystemMessageType::Error).await;
    }
    crate::provider::health::request_probe();
    let said = if wanted == current {
        // The same window as before: only whose figure it is has changed.
        format!("{} keeps its context window of {current} tokens.", model.id)
    } else {
        format!(
            "{} gets a context window of {wanted} tokens (experimental): embrad ends the model server and loads the model again within seconds. A turn in flight on it is cut, and /continue sends its last call again.",
            model.id
        )
    };
    say(tx, said, SystemMessageType::Info).await;
    if let Some(note) = of_memory {
        say(tx, note, SystemMessageType::Warning).await;
    }
}

/// `/native use <model> [<tokens>]`. A window given for the model that is
/// kept loaded with another one is a change of its window, with that
/// change's own sentence (`native_context`); any other ask is a pick.
async fn use_native_model(
    model: &'static NativeModel,
    window: Option<u32>,
    tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
    db: &Arc<WardsonDbClient>,
    hands: &NativeHands,
) {
    if let Some(tokens) = window
        && model.context_ok(tokens).is_ok()
        && config::load_config(db).await.is_ok_and(|cfg| {
            cfg.openai_compat.chosen_native_model().is_some_and(|kept| kept.id == model.id) && cfg.openai_compat.native_context(model) != tokens
        })
    {
        return native_context(ContextAction::Set(tokens), tx, db, hands).await;
    }
    pick_native_model(model, window, tx, db, hands).await
}

/// `/native` in a session.
pub(super) async fn handle_native_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, db: &Arc<WardsonDbClient>, hands: &NativeHands) {
    match parse_native(args) {
        NativeAction::Refused(why) => say(tx, why, SystemMessageType::Error).await,
        NativeAction::Stored(StoredAction::Use(model, window)) => use_native_model(model, window, tx, db, hands).await,
        NativeAction::Stored(StoredAction::Off) => native_off(tx, db, &hands.env).await,
        NativeAction::Stored(StoredAction::Context(action)) => native_context(action, tx, db, hands).await,
        NativeAction::Machine(action) => {
            let cfg = config::load_config(db).await.ok();
            machine_action(action, tx, &hands.env, &hands.jobs, cfg.as_ref()).await
        }
        NativeAction::RemoveOther(name) => remove_other(&name, tx, &hands.env, &hands.jobs).await,
    }
}

/// `/native` before a session (the wizard, Learning Mode, the identity
/// import's dialogue): the models' files and the jobs are the machine's
/// matters and are answered; what the stored configuration keeps loaded is
/// the setup's to choose.
pub(super) async fn handle_native_before_a_session(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>, env: &Env, jobs: &Jobs) {
    match parse_native(args) {
        NativeAction::Refused(why) => say(tx, why, SystemMessageType::Error).await,
        NativeAction::Stored(_) => say(tx, NATIVE_NOT_BEFORE_A_SESSION.to_string(), SystemMessageType::Info).await,
        NativeAction::Machine(action) => machine_action(action, tx, env, jobs, None).await,
        NativeAction::RemoveOther(name) => remove_other(&name, tx, env, jobs).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_model::test_support::{install, machine, stand_in};
    use embra_boot::native_model::{Wanted, by_id};
    use std::ffi::OsString;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn q27() -> &'static NativeModel {
        by_id("qwen3.8-27b").unwrap()
    }

    fn q4() -> &'static NativeModel {
        by_id("qwen4-35b-a3b").unwrap()
    }

    /// The catalogue's model that comes with a policy on its use.
    fn inkling() -> &'static NativeModel {
        by_id("inkling-2-mini").unwrap()
    }

    /// The question a console is asked next.
    async fn asked(rx: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> SetupPrompt {
        let frame = tokio::time::timeout(Duration::from_secs(120), rx.recv()).await.expect("something is asked").expect("the console is attached").unwrap();
        match frame.response_type {
            Some(conversation_response::ResponseType::Setup(prompt)) => prompt,
            other => panic!("not a question: {other:?}"),
        }
    }

    const INKLING_OPEN: &str = "inkling-2-mini comes with its maker's Model Acceptable Use Policy, which is not accepted on this machine: /native terms inkling-2-mini shows it, and /native accept inkling-2-mini accepts it";

    /// A database that holds a sealed soul and a configuration on `provider`
    /// with `native_model` kept loaded, and takes its saves.
    async fn config_db(provider: &str, native_model: &str) -> MockServer {
        let server = MockServer::start().await;
        let mut cfg = serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase2",
            "created_at": "", "version": "test", "api_provider": provider,
        });
        if !native_model.is_empty() {
            cfg["openai_compat"] = serde_json::json!({"native_model": native_model});
        }
        let envelope = |data: serde_json::Value| ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": data}));
        Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(envelope(cfg)).mount(&server).await;
        Mock::given(method("GET")).and(path("/config.system")).respond_with(envelope(serde_json::json!({}))).mount(&server).await;
        Mock::given(method("POST")).and(path("/config.system/docs")).respond_with(envelope(serde_json::json!({"_id": "config"}))).mount(&server).await;
        Mock::given(method("GET")).and(path("/soul.invariant")).respond_with(envelope(serde_json::json!({}))).mount(&server).await;
        Mock::given(method("POST")).and(path("/soul.invariant/query")).respond_with(envelope(serde_json::json!([{"_id": "soul"}]))).mount(&server).await;
        server
    }

    /// The native model of each configuration saved, in order.
    async fn saved_models(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/config.system/docs")
            .map(|r| {
                let doc: serde_json::Value = serde_json::from_slice(&r.body).expect("a configuration");
                doc["openai_compat"]["native_model"].as_str().unwrap_or_default().to_string()
            })
            .collect()
    }

    fn hands(env: &Env) -> NativeHands {
        NativeHands {
            env: env.clone(),
            jobs: Jobs::default(),
            told: native_model::Told::default(),
            in_turn: Arc::new(AtomicBool::new(false)),
            session_mgr: Arc::new(RwLock::new(SessionManager::new(WardsonDbClient::from_url("http://127.0.0.1:1")))),
        }
    }

    /// What a console is told next, in two minutes at most: a deadline no
    /// loaded machine reaches when the job works.
    async fn told(rx: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> String {
        let frame = tokio::time::timeout(Duration::from_secs(120), rx.recv()).await.expect("something is said").expect("the console is attached").unwrap();
        match frame.response_type {
            Some(conversation_response::ResponseType::System(m)) => m.content,
            Some(conversation_response::ResponseType::ModeChange(m)) => format!("[status] {}", m.message),
            other => panic!("neither a message nor the status bar: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_selector_offers_the_whole_catalogue_with_the_model_kept_loaded_first() {
        let (_root, env) = machine("pick-selector");
        install(q27(), &env);
        let oc = config_of("anthropic", serde_json::json!({})).openai_compat;
        let (prompt, state) = native_model_selection(Some("qwen4-35b-a3b"), &oc, hands(&env));
        assert_eq!(prompt.field_type, SetupFieldType::Selector as i32);
        assert_eq!(prompt.options, ["qwen4-35b-a3b", "qwen3.8-27b", "qwen3.8-27b-bf16", "inkling-2-mini", "bonsai-2.5-27b", "muse-glimmer-1.5-30b", "muse-glimmer-1.5-30b-bf16"], "the model kept loaded first");
        assert_eq!(prompt.default_value, "qwen4-35b-a3b");
        // Each model with what it takes when it is loaded: the 27B as it
        // stands here, without its image file; the others as an install
        // brings them.
        assert_eq!(
            prompt.prompt,
            "Select a native model (experimental). qwen3.8-27b is Qwen3.8 27B (Q4_K_M, 16217 MB): installed, about 19.2 GB of memory when loaded; qwen3.8-27b-bf16 is Qwen3.8 27B BF16 (BF16, 52125 MB): not installed, downloaded first, about 52.9 GB of memory when loaded; inkling-2-mini is Inkling 2 Mini (Q4_K_M, 16668 MB, with its maker's Model Acceptable Use Policy): not installed, downloaded first, about 19.1 GB of memory when loaded; qwen4-35b-a3b is Qwen4 35B-A3B (Q4_K_M, 34406 MB): not installed, downloaded first, about 22.7 GB of memory when loaded; bonsai-2.5-27b is Ternary Bonsai 2.5 27B (Q2_0, 7545 MB): not installed, downloaded first, about 11.7 GB of memory when loaded; muse-glimmer-1.5-30b is Muse Glimmer 1.5 30B (Q4_K, 14959 MB, with its maker's Muse Glimmer Usage Policy): not installed, downloaded first, about 16.6 GB of memory when loaded; muse-glimmer-1.5-30b-bf16 is Muse Glimmer 1.5 30B BF16 (BF16, 53143 MB, with its maker's Muse Glimmer Usage Policy): not installed, downloaded first, about 54.1 GB of memory when loaded."
        );
        // The machine's memory beside them, when the kernel says it; and a
        // window stored for a model is the one its figure is for.
        native_model::test_support::memory(&env, 12_900, 11_800);
        let narrowed = config_of("anthropic", serde_json::json!({"native_context_by_model": {"qwen3.8-27b": 32768}})).openai_compat;
        let (with_machine, _) = native_model_selection(None, &narrowed, hands(&env));
        assert_eq!(
            with_machine.prompt,
            "Select a native model (experimental). qwen3.8-27b is Qwen3.8 27B (Q4_K_M, 16217 MB): installed, about 17.2 GB of memory when loaded; qwen3.8-27b-bf16 is Qwen3.8 27B BF16 (BF16, 52125 MB): not installed, downloaded first, about 52.9 GB of memory when loaded; inkling-2-mini is Inkling 2 Mini (Q4_K_M, 16668 MB, with its maker's Model Acceptable Use Policy): not installed, downloaded first, about 19.1 GB of memory when loaded; qwen4-35b-a3b is Qwen4 35B-A3B (Q4_K_M, 34406 MB): not installed, downloaded first, about 22.7 GB of memory when loaded; bonsai-2.5-27b is Ternary Bonsai 2.5 27B (Q2_0, 7545 MB): not installed, downloaded first, about 11.7 GB of memory when loaded; muse-glimmer-1.5-30b is Muse Glimmer 1.5 30B (Q4_K, 14959 MB, with its maker's Muse Glimmer Usage Policy): not installed, downloaded first, about 16.6 GB of memory when loaded; muse-glimmer-1.5-30b-bf16 is Muse Glimmer 1.5 30B BF16 (BF16, 53143 MB, with its maker's Muse Glimmer Usage Policy): not installed, downloaded first, about 54.1 GB of memory when loaded. This machine has 12.6 GB of memory, 11.5 GB of it free for a model now."
        );
        std::fs::remove_dir_all(&env.proc).unwrap();
        assert!(matches!(state.preset, OpenAiCompatPreset::Native) && state.model_only && state.native.is_some());
        assert!(matches!(&state.step, OpenAiCompatSetupStep::AwaitingModelSelection { models, .. } if models == &prompt.options));

        // None kept loaded: the catalogue's own order.
        let (prompt, _) = native_model_selection(None, &oc, hands(&env));
        assert_eq!(prompt.options, ["qwen3.8-27b", "qwen3.8-27b-bf16", "inkling-2-mini", "qwen4-35b-a3b", "bonsai-2.5-27b", "muse-glimmer-1.5-30b", "muse-glimmer-1.5-30b-bf16"]);
        // Every model of the catalogue is offered, and each is a name `/model` takes.
        for model in &contract::CATALOGUE {
            assert!(prompt.options.iter().any(|id| id == model.id), "{}", model.id);
            assert_eq!(native_model_choice(model.id).map(|m| m.id), Ok(model.id));
            assert_eq!(native_model_choice(&model.id.to_uppercase()).map(|m| m.id), Ok(model.id));
        }
        assert_eq!(
            native_model_choice("qwen3.8-9b").unwrap_err(),
            "'qwen3.8-9b' is not a native model. The catalogue (experimental): qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16. /model alone picks from the list."
        );

        // A download that stopped, and a file nobody checked.
        std::fs::create_dir_all(q4().dir(&env.models)).unwrap();
        std::fs::File::create(q4().partial_path(&env.models)).unwrap().set_len(1024 * 1024 * 1024).unwrap();
        assert_eq!(native_model::file_words(q4(), &env), "1024 of 34406 MB downloaded, the rest is downloaded first");
        std::fs::remove_file(q27().verified_path(&env.models)).unwrap();
        assert!(native_model::file_words(q27(), &env).starts_with("its file is checked first ("), "{}", native_model::file_words(q27(), &env));
    }

    /// A model whose file is installed is asked for at once: the stored
    /// configuration names it, the record embrad follows says it, and the
    /// console reads which way to go on.
    #[tokio::test]
    async fn a_pick_of_an_installed_model_is_loaded_now() {
        let (_root, env) = machine("pick-installed");
        install(q27(), &env);
        // Another provider leads the session.
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        let (tx, mut rx) = mpsc::channel(16);
        pick_native_model(q27(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(told(&mut rx).await, "qwen3.8-27b is asked for (experimental): embrad loads it within seconds. Switch to it with /provider native when ready.");
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q27()))));
        assert!(rx.try_recv().is_err(), "the status bar is another provider's");

        // A native model leads it: the next message uses the pick, and the status bar says so.
        install(q4(), &env);
        let db_server = config_db("native", "qwen3.8-27b").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        pick_native_model(q4(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(told(&mut rx).await, "Native model set to qwen4-35b-a3b (experimental). embrad loads it within seconds, and your next message waits for it.");
        assert_eq!(told(&mut rx).await, "[status] Operational — Name: Embra — Session: <none> — TZ: Etc/UTC — Brain: qwen4-35b-a3b");
        assert_eq!(saved_models(&db_server).await, ["qwen4-35b-a3b"]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q4()))));

        // The model it has already: nothing is saved, and a record that was lost is written again.
        std::fs::remove_file(&env.settings).unwrap();
        pick_native_model(q27(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(told(&mut rx).await, "qwen3.8-27b is the native model already.");
        assert_eq!(saved_models(&db_server).await, ["qwen4-35b-a3b"], "no second save");
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q27()))));
    }

    /// What a console was told last, and how: the kind and the words.
    fn heard(rx: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> (i32, String) {
        let frame = rx.try_recv().expect("something was said").unwrap();
        match frame.response_type {
            Some(conversation_response::ResponseType::System(m)) => (m.msg_type, m.content),
            other => panic!("not a message: {other:?}"),
        }
    }

    /// On a machine where a model fits at its load and its server may
    /// outgrow what is free, the load is made and says so after its own
    /// sentence, as a warning. With the room, and on a machine whose memory
    /// the kernel does not say, nothing is said.
    #[tokio::test]
    async fn a_load_whose_server_may_outgrow_the_machine_is_made_with_a_warning() {
        let (_root, env) = machine("pick-memory");
        install(q27(), &env);
        let (tx, mut rx) = mpsc::channel(16);
        // 31 GB: the 27B fits at its load (19.2 GB of 29.3 free) and may outgrow it.
        native_model::test_support::memory(&env, 31_900, 30_000);
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        pick_native_model(q27(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(heard(&mut rx).0, SystemMessageType::Info as i32);
        assert_eq!(heard(&mut rx), (SystemMessageType::Warning as i32, "Memory: Qwen3.8 27B with a context window of 65536 tokens takes about 19.2 GB when it is loaded, as measured, and its model server can grow by up to 13.6 GB as a session goes on: it keeps what it read of earlier prompts. For both this machine has 29.3 GB free for it (31.2 GB in all). When memory runs short the answers come slowly, or the kernel ends the model server and embrad starts it again. /native off and /native use free what it kept. A smaller window lowers both figures (/native context <tokens>).".to_string()));
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"], "it is asked for at once");
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q27()))));
        assert!(rx.try_recv().is_err());

        // A machine with the room, and one whose memory the kernel does not say: the sentence alone.
        for roomy in [true, false] {
            match roomy {
                true => native_model::test_support::memory(&env, 64_000, 60_000),
                false => std::fs::remove_dir_all(&env.proc).unwrap(),
            }
            let db_server = config_db("anthropic", "").await;
            pick_native_model(q27(), None, &tx, &Arc::new(WardsonDbClient::from_url(&db_server.uri())), &hands(&env)).await;
            assert_eq!(heard(&mut rx).0, SystemMessageType::Info as i32);
            assert!(rx.try_recv().is_err(), "nothing of memory: roomy {roomy}");
        }
    }

    /// A load that takes more when it is made than the machine has free is
    /// told so and changes nothing, and the same ask once more is made. So
    /// are a larger window, and the pick of a model that is installed
    /// first. A window given with the model loads it with that window; a
    /// smaller window is set at once; an ask the record makes already loads
    /// nothing, and is told as it always was.
    #[tokio::test]
    async fn a_load_that_takes_more_than_is_free_waits_until_it_is_asked_for_once_more() {
        const INFO: i32 = SystemMessageType::Info as i32;
        const WARNING: i32 = SystemMessageType::Warning as i32;
        let (root, mut env) = machine("use-held");
        install(q27(), &env);
        env.updater = stand_in(&root, "echo \"$2: installed and verified\"");
        // 19 GB: what the 27B takes at its default window is more than is free.
        native_model::test_support::memory(&env, 19_900, 17_000);
        let hands = hands(&env);
        let (tx, mut rx) = mpsc::channel(16);
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));

        handle_native_command("use qwen3.8-27b", &tx, &db, &hands).await;
        assert_eq!(
            heard(&mut rx),
            (
                WARNING,
                "Memory: Qwen3.8 27B with a context window of 65536 tokens takes about 19.2 GB when it is loaded, as measured, and this machine has 16.6 GB free for it (19.4 GB in all). Without the room the whole machine can stall while the model loads, its answers come very slowly, or the kernel ends the model server. A smaller window takes less, about 64 MB for every 1,024 tokens: with 16384 tokens about 16.2 GB (/native use qwen3.8-27b 16384). Nothing was changed. Ask once more to load it all the same."
                    .to_string()
            )
        );
        assert!(rx.try_recv().is_err(), "the warning alone");
        assert!(saved_models(&db_server).await.is_empty(), "the configuration is as it was");
        assert_eq!(contract::read_settings(&env.settings), Ok(None), "nothing is asked of embrad");
        // A look at the models in between ends nothing of it.
        handle_native_command("", &tx, &db, &hands).await;
        assert_eq!(heard(&mut rx).0, INFO);
        // The same once more: made, and nothing more is said of memory.
        handle_native_command("use qwen3.8-27b", &tx, &db, &hands).await;
        assert_eq!(
            heard(&mut rx),
            (INFO, "qwen3.8-27b is asked for (experimental): embrad loads it within seconds. Switch to it with /provider native when ready.".to_string())
        );
        assert!(rx.try_recv().is_err(), "it was told the first time");
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q27()))));

        // A window with the model: the one the note named fits at its load, and is made at once.
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        handle_native_command("use qwen3.8-27b 16384", &tx, &db, &hands).await;
        assert_eq!(
            heard(&mut rx),
            (
                INFO,
                "qwen3.8-27b is asked for with a context window of 16384 tokens (experimental): embrad loads it within seconds. Switch to it with /provider native when ready."
                    .to_string()
            )
        );
        let (kind, grows) = heard(&mut rx);
        assert_eq!(kind, WARNING);
        assert!(
            grows.starts_with("Memory: Qwen3.8 27B with a context window of 16384 tokens takes about 16.2 GB when it is loaded, as measured, and its model server can grow by up to ")
                && !grows.contains(native_model::HELD),
            "{grows}"
        );
        let with_window = saved(&db_server).await;
        assert_eq!(with_window.len(), 1);
        assert_eq!((&with_window[0]["native_model"], &with_window[0]["native_context_by_model"]["qwen3.8-27b"]), (&serde_json::json!("qwen3.8-27b"), &serde_json::json!(16384)));
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted { context: 16_384, ..Wanted::new(q27()) })));
        // A window the model does not take.
        handle_native_command("use qwen3.8-27b 12", &tx, &db, &hands).await;
        assert_eq!(heard(&mut rx).1, "12 is not a context window for Qwen3.8 27B: 1024 to 262144 tokens. Nothing was changed.");
        assert_eq!(saved(&db_server).await.len(), 1);

        // A larger window for the model kept loaded is a load as well. The
        // window it has now is the one that fits, and is not named as another.
        let narrowed = config_of("anthropic", serde_json::json!({"native_model": "qwen3.8-27b", "native_context_by_model": {"qwen3.8-27b": 16384}}));
        let server = db_with(&narrowed).await;
        let db = Arc::new(WardsonDbClient::from_url(&server.uri()));
        handle_native_command("context 32768", &tx, &db, &hands).await;
        assert_eq!(
            heard(&mut rx),
            (
                WARNING,
                "Memory: Qwen3.8 27B with a context window of 32768 tokens takes about 17.2 GB when it is loaded, as measured, and this machine has 16.6 GB free for it (19.4 GB in all). Without the room the whole machine can stall while the model loads, its answers come very slowly, or the kernel ends the model server. A smaller window takes less, about 64 MB for every 1,024 tokens (/native context <tokens>). Nothing was changed. Ask once more to load it all the same."
                    .to_string()
            )
        );
        assert!(rx.try_recv().is_err() && saved(&server).await.is_empty());
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted { context: 16_384, ..Wanted::new(q27()) })), "the window is as it was");
        // The same window asked for with the model is the same ask: made, with the window's own sentence.
        handle_native_command("use qwen3.8-27b 32768", &tx, &db, &hands).await;
        assert_eq!(
            heard(&mut rx),
            (
                INFO,
                "qwen3.8-27b gets a context window of 32768 tokens (experimental): embrad ends the model server and loads the model again within seconds. A turn in flight on it is cut, and /continue sends its last call again."
                    .to_string()
            )
        );
        assert!(rx.try_recv().is_err(), "it was told the first time");
        assert_eq!(saved(&server).await[0]["native_context_by_model"]["qwen3.8-27b"], 32768);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted { context: 32_768, ..Wanted::new(q27()) })));

        // A smaller window takes less than what is kept loaded now: set at
        // once, and told that it is still more than is free, without the wait.
        let at_default = config_of("anthropic", serde_json::json!({"native_model": "qwen3.8-27b"}));
        let server = db_with(&at_default).await;
        let db = Arc::new(WardsonDbClient::from_url(&server.uri()));
        handle_native_command("context 32768", &tx, &db, &hands).await;
        assert!(heard(&mut rx).1.starts_with("qwen3.8-27b gets a context window of 32768 tokens (experimental): "));
        let (kind, still_short) = heard(&mut rx);
        assert_eq!(kind, WARNING);
        assert!(
            still_short.ends_with("A smaller window takes less, about 64 MB for every 1,024 tokens: with 16384 tokens about 16.2 GB (/native use qwen3.8-27b 16384)."),
            "{still_short}"
        );
        assert_eq!(saved(&server).await.len(), 1, "set at once");

        // An ask the record makes already loads nothing and waits for nothing.
        contract::write_settings(&env.settings, Some(&Wanted::new(q27()))).unwrap();
        handle_native_command("use qwen3.8-27b", &tx, &db, &hands).await;
        assert_eq!(heard(&mut rx), (INFO, "qwen3.8-27b is asked for already. Switch to it with /provider native when ready.".to_string()));
        let (kind, as_always) = heard(&mut rx);
        assert_eq!(kind, WARNING);
        assert!(as_always.starts_with("Memory: Qwen3.8 27B with a context window of 65536 tokens takes about 19.2 GB ") && !as_always.contains(native_model::HELD), "{as_always}");
        assert!(rx.try_recv().is_err());

        // A model that is installed first is asked for twice before anything is downloaded.
        handle_native_command("use qwen4-35b-a3b", &tx, &db, &hands).await;
        let (kind, before_install) = heard(&mut rx);
        assert_eq!(kind, WARNING);
        assert!(
            before_install.ends_with(
                "No window makes it fit this machine: with the smallest, 1024 tokens, it takes about 21.2 GB. Nothing was changed. Ask once more to load it all the same."
            ),
            "{before_install}"
        );
        assert!(rx.try_recv().is_err() && hands.jobs.running().is_none(), "no install began");
        handle_native_command("use qwen4-35b-a3b", &tx, &db, &hands).await;
        assert!(told(&mut rx).await.starts_with("qwen4-35b-a3b is not ready on this machine: "));
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: installed and verified");
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b is asked for (experimental): embrad loads it within seconds. Switch to it with /provider native when ready.");
    }

    /// A model whose file is not on the machine is installed first: the
    /// console follows the updater's lines, and the model is asked for when
    /// the job is done. Until then nothing is changed.
    #[tokio::test]
    async fn a_pick_that_is_not_installed_installs_and_then_loads() {
        let (root, mut env) = machine("pick-installs");
        let gate = root.join("go-on");
        env.updater = stand_in(
            &root,
            &format!(
                "echo \"$2: downloading its file\"\necho \"$2: received 1720 of 34406 MB (5%)\"\nuntil [ -e '{}' ]; do sleep 0.02; done\necho \"$2: installed and verified\"",
                gate.display()
            ),
        );
        let db_server = config_db("native", "qwen3.8-27b").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        let hands = hands(&env);
        let (tx, mut rx) = mpsc::channel(16);
        pick_native_model(q4(), None, &tx, &db, &hands).await;
        assert_eq!(
            told(&mut rx).await,
            "qwen4-35b-a3b is not ready on this machine: its files (34406 MB, and 857 MB to read images) are installed and checked first, and the lines below follow the updater. The session stays usable; the model is loaded when the job is done."
        );
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: downloading its file");
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: received 1720 of 34406 MB (5%)");
        assert!(saved_models(&db_server).await.is_empty(), "the model in use stays until the file is there");
        assert_eq!(contract::read_settings(&env.settings), Ok(None));

        // A second pick while it runs: one job at a time, and how far that one is.
        let (other, mut other_rx) = mpsc::channel(4);
        pick_native_model(q4(), None, &other, &db, &hands).await;
        assert_eq!(
            told(&mut other_rx).await,
            "qwen4-35b-a3b was not installed: the download of qwen4-35b-a3b runs (qwen4-35b-a3b: received 1720 of 34406 MB (5%)), and one job runs at a time. Pick again when it is done."
        );

        std::fs::write(&gate, "").unwrap();
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: installed and verified");
        assert_eq!(told(&mut rx).await, "Native model set to qwen4-35b-a3b (experimental). embrad loads it within seconds, and your next message waits for it.");
        assert_eq!(told(&mut rx).await, "[status] Operational — Name: Embra — Session: <none> — TZ: Etc/UTC — Brain: qwen4-35b-a3b");
        assert_eq!(saved_models(&db_server).await, ["qwen4-35b-a3b"]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q4()))));
    }

    /// The console that picked may be gone when the download ends: the
    /// model is loaded all the same. A job that fails changes nothing and
    /// says why.
    #[tokio::test]
    async fn an_install_ends_without_its_console_and_a_failed_one_changes_nothing() {
        let (root, mut env) = machine("pick-ends");
        env.updater = stand_in(&root, "echo \"$2: installed and verified\"");
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        let hands = hands(&env);
        let (tx, rx) = mpsc::channel(16);
        drop(rx);
        pick_native_model(q27(), None, &tx, &db, &hands).await;
        // Nobody is told; the end is found in the brain's jobs, as a console that asks would.
        let mut follow = hands.jobs.follow();
        if let Some(events) = &mut follow {
            while !matches!(tokio::time::timeout(Duration::from_secs(120), events.recv()).await.expect("the job ends"), Ok(JobEvent::Ended(_)) | Err(_)) {}
        }
        // The load follows the job's end in the same task; its save is the sign.
        let saved = async {
            while saved_models(&db_server).await.is_empty() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(120), saved).await.expect("the model is asked for");
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"]);

        // The source did not have the file: nothing is changed.
        env.updater = stand_in(&root, "echo 'the source answered 404 for the file' >&2; exit 1");
        let failing = NativeHands { env: env.clone(), ..hands.clone() };
        let (tx, mut rx) = mpsc::channel(16);
        pick_native_model(q4(), None, &tx, &db, &failing).await;
        assert!(told(&mut rx).await.starts_with("qwen4-35b-a3b is not ready on this machine:"));
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b was not installed: the source answered 404 for the file. The model in use is unchanged.");
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"], "no save for the model that did not come");

        // The operator stopped it.
        let pid_file = root.join("pid");
        env.updater = stand_in(&root, &format!("echo $$ > '{}'\necho \"$2: received 1720 of 34406 MB (5%)\"\nwhile :; do sleep 0.02; done", pid_file.display()));
        let stopping = NativeHands { env: env.clone(), ..hands.clone() };
        pick_native_model(q4(), None, &tx, &db, &stopping).await;
        assert!(told(&mut rx).await.starts_with("qwen4-35b-a3b is not ready on this machine:"));
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: received 1720 of 34406 MB (5%)");
        assert!(stopping.jobs.stop().is_some());
        assert_eq!(
            told(&mut rx).await,
            "The install of qwen4-35b-a3b was stopped. What arrived is kept, and the next pick goes on from it. The model in use is unchanged."
        );
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"]);
    }

    /// A model that had to be downloaded first is asked for between turns:
    /// embrad ends the server of the model before it, and a turn on that
    /// one would be cut.
    #[tokio::test(start_paused = true)]
    async fn a_model_that_came_by_download_waits_for_the_turn_in_flight_to_end() {
        let in_turn = Arc::new(AtomicBool::new(true));
        let waiting = tokio::spawn(until_no_turn(in_turn.clone()));
        // An hour of the turn: the wait is still there.
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(!waiting.is_finished());
        in_turn.store(false, Ordering::SeqCst);
        let start = tokio::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(24 * 3600), waiting).await.expect("the wait ends with the turn").unwrap();
        assert!(start.elapsed() <= Duration::from_secs(1), "at its next look");
        // No turn: no wait.
        let start = tokio::time::Instant::now();
        until_no_turn(Arc::new(AtomicBool::new(false))).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[test]
    fn effort_on_a_native_model_is_thinking_on_or_off() {
        let mut oc = config::OpenAiCompatConfig::default();
        let (changed, said, kind) = apply_native_effort("", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Error));
        assert_eq!(said, "No native model is chosen. /native lists the models, and /native use <model> loads one (experimental).");

        // A model of another release's catalogue: it is not loaded, and
        // neither thinks nor does not.
        oc.set_model(OpenAiCompatPreset::Native, "not-of-the-catalogue");
        for args in ["", "off", "high", "reset"] {
            let (changed, said, kind) = apply_native_effort(args, &mut oc);
            assert_eq!((changed, kind), (false, SystemMessageType::Error), "{args}");
            assert_eq!(
                said,
                "not-of-the-catalogue, the native model that is stored, is not in this release's catalogue, and none is loaded. /native use <model> loads one the catalogue has (experimental)."
            );
        }

        // The first family had a switch and no levels: no model of the
        // catalogue is of it, and its words are held here.
        let apply_native_effort = |args: &str, oc: &mut config::OpenAiCompatConfig| native_effort(contract::Family::Qwen35, "not-of-the-catalogue", args, oc);
        let thinking = |oc: &config::OpenAiCompatConfig| crate::provider::openai_compat::native::thinks(contract::Family::Qwen35, oc.effort_for_preset(OpenAiCompatPreset::Native));
        assert!(thinking(&oc), "on by default");
        let (changed, said, kind) = apply_native_effort("", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Info));
        assert_eq!(
            said,
            "Thinking is on (the default) for not-of-the-catalogue. A native model has no levels (experimental): /effort off answers without thinking first, /effort on thinks first. A change takes effect on your next message."
        );

        for off in ["off", "OFF", "low", " low "] {
            oc.set_effort(OpenAiCompatPreset::Native, None);
            let (changed, said, kind) = apply_native_effort(off, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info), "{off}");
            assert_eq!(said, "Thinking is off for not-of-the-catalogue: it answers without thinking first. /effort on brings it back. Takes effect on your next message.");
            assert!(!thinking(&oc), "{off}");
            assert_eq!(oc.native_effort_by_model.get("not-of-the-catalogue").map(String::as_str), Some("low"), "stored as the level");
        }
        assert!(apply_native_effort("", &mut oc).1.starts_with("Thinking is off for not-of-the-catalogue. "));

        for on in ["on", "reset"] {
            oc.set_effort(OpenAiCompatPreset::Native, Some("low".into()));
            let (changed, said, _) = apply_native_effort(on, &mut oc);
            assert!(changed && thinking(&oc), "{on}");
            assert_eq!(said, "Thinking is on for not-of-the-catalogue (the default). Takes effect on your next message.");
            assert!(oc.native_effort_by_model.is_empty(), "nothing is stored for the default");
        }
        for level in ["medium", "high", "xhigh", "max"] {
            oc.set_effort(OpenAiCompatPreset::Native, Some("low".into()));
            let (changed, said, kind) = apply_native_effort(level, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info));
            assert!(thinking(&oc), "{level}");
            assert!(said.contains("any level but low is on"), "{said}");
        }
        let (changed, said, kind) = apply_native_effort("turbo", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Error));
        assert!(said.starts_with("'turbo' is not on or off. A native model has no levels"), "{said}");

        // The level is the model's own: the other model thinks, and the first keeps its.
        oc.set_effort(OpenAiCompatPreset::Native, Some("low".into()));
        oc.set_model(OpenAiCompatPreset::Native, "qwen3.8-27b");
        assert!(thinking(&oc));
        oc.set_model(OpenAiCompatPreset::Native, "not-of-the-catalogue");
        assert!(!thinking(&oc));
    }

    // ── /native ──────────────────────────────────────────────────────────

    /// What `/effort` says of the next message after a change of the level
    /// a model's prompt carries: the whole prompt is read again (Qwen3.8,
    /// Qwen4, Muse Glimmer 1.5), or the conversation (Inkling 2).
    const READS_PROMPT: &str =
        "Takes effect on your next message, which reads the whole prompt again, the tool list included: this model's level is part of its prompt.";
    const READS_CONVERSATION: &str = "Takes effect on your next message, which reads the conversation again, and the tool list too unless the session began with a short message: this model's level is part of its prompt.";

    /// The reply says what the next message reads again only when the level
    /// the prompt carries is another: the model's own level by its name,
    /// `off` at the least level of a model without a switch, and two words
    /// a template writes alike change no prompt, and neither does the
    /// switch of a model without levels, which stands at the prompt's end.
    #[test]
    fn effort_on_a_native_model_says_what_is_read_again_only_when_the_prompt_changes() {
        let plain = "Takes effect on your next message.";
        let mut oc = config::OpenAiCompatConfig::default();
        let said = |args: &str, oc: &mut config::OpenAiCompatConfig| apply_native_effort(args, oc).1;
        oc.set_model(OpenAiCompatPreset::Native, "qwen3.8-27b");
        assert!(said("", &mut oc).ends_with("A change takes effect on your next message, which then reads the whole prompt again."));
        assert!(said("xhigh", &mut oc).ends_with(&format!("at xhigh. {plain}")), "its own level by its name");
        assert!(said("low", &mut oc).ends_with(&format!("at low. {READS_PROMPT}")));
        assert!(said("low", &mut oc).ends_with(&format!("at low. {plain}")), "the same level again");
        assert!(said("off", &mut oc).ends_with(&format!("/effort on brings it back. {READS_PROMPT}")), "the switch is the prompt's first line too");
        oc.set_model(OpenAiCompatPreset::Native, "muse-glimmer-1.5-30b");
        assert!(said("low", &mut oc).ends_with(&format!("at low. {READS_PROMPT}")));
        assert!(said("off", &mut oc).ends_with(&format!("brings its own level back. {plain}")), "off is the level it was at");
        oc.set_model(OpenAiCompatPreset::Native, "inkling-2-mini");
        assert!(said("", &mut oc).ends_with("A change takes effect on your next message, which then reads the conversation again."));
        assert!(said("xhigh", &mut oc).ends_with(&format!("at xhigh. {READS_CONVERSATION}")));
        assert!(said("max", &mut oc).ends_with(&format!("at max. {plain}")), "its template writes max as xhigh");
        // The first family's, of which the catalogue has no model.
        let said = |args: &str, oc: &mut config::OpenAiCompatConfig| native_effort(contract::Family::Qwen35, "a-switch-alone", args, oc).1;
        oc.set_model(OpenAiCompatPreset::Native, "a-switch-alone");
        assert!(said("", &mut oc).ends_with("/effort on thinks first. A change takes effect on your next message."));
        assert!(said("off", &mut oc).ends_with(&format!("/effort on brings it back. {plain}")), "a switch at the prompt's end");
    }

    /// A model whose family has levels: `/effort` shows the level, takes
    /// each of the family's and no other, and `off` is its own word, since
    /// `low` is a level here. Nothing but the family's own words is stored.
    #[test]
    fn effort_on_a_native_model_with_levels_takes_its_own_levels_and_no_other() {
        let mut oc = config::OpenAiCompatConfig::default();
        oc.set_model(OpenAiCompatPreset::Native, "qwen3.8-27b");
        let stored = |oc: &config::OpenAiCompatConfig| oc.effort_for_preset(OpenAiCompatPreset::Native).map(str::to_string);
        let run = |args: &str, oc: &mut config::OpenAiCompatConfig| native_effort(contract::Family::Qwen38, "qwen3.8-27b", args, oc);

        let (changed, said, kind) = run("", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Info));
        assert_eq!(
            said,
            "Thinking is on at the model's own level, xhigh (the default) for qwen3.8-27b. This native model (experimental) thinks at one of its levels (low, medium, xhigh): /effort <level> sets one, /effort on is its own (xhigh), and /effort off answers without thinking first. A change takes effect on your next message, which then reads the whole prompt again."
        );
        for level in ["low", "medium", "xhigh"] {
            let (changed, said, kind) = run(level, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info));
            assert_eq!(said, format!("Thinking is on for qwen3.8-27b at {level}. {READS_PROMPT}"), "each is another level than the one before");
            assert_eq!(stored(&oc).as_deref(), Some(level));
        }
        assert!(run("", &mut oc).1.starts_with("Thinking is on at xhigh for qwen3.8-27b. "));
        // A level of other providers is none of this model's: refused, and what was stored stays.
        for no_level in ["high", "max", "HIGH"] {
            let (changed, said, kind) = run(no_level, &mut oc);
            assert_eq!((changed, kind), (false, SystemMessageType::Error), "{no_level}");
            assert_eq!(said, format!("'{}' is no level of qwen3.8-27b: it takes low, medium, xhigh. Nothing was changed.", no_level.to_ascii_lowercase()));
            assert_eq!(stored(&oc).as_deref(), Some("xhigh"));
        }
        let (changed, said, _) = run("off", &mut oc);
        assert!(changed && said.starts_with("Thinking is off for qwen3.8-27b: it answers without thinking first."), "{said}");
        assert_eq!(stored(&oc).as_deref(), Some("off"));
        assert!(run("", &mut oc).1.starts_with("Thinking is off for qwen3.8-27b. "));
        // Back on from off the prompt is another; `reset` after it leaves the prompt as it is.
        for (back, next) in [("on", READS_PROMPT), ("reset", "Takes effect on your next message.")] {
            let (changed, said, _) = run(back, &mut oc);
            assert!(changed);
            assert_eq!(said, format!("Thinking is on for qwen3.8-27b at its own level, xhigh (the default). {next}"));
            assert_eq!(stored(&oc), None);
        }
        let (changed, said, kind) = run("sometimes", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Error));
        assert!(said.starts_with("'sometimes' is not on, off or a level. "), "{said}");
        // The command finds the family by the model the configuration names.
        let (changed, said, _) = apply_native_effort("medium", &mut oc);
        assert!(changed && said == format!("Thinking is on for qwen3.8-27b at medium. {READS_PROMPT}"), "{said}");
        let (_, said, _) = native_effort(contract::Family::Qwen35, "a-switch-alone", "medium", &mut oc);
        assert!(said.starts_with("Thinking is on for a-switch-alone. A native model has no levels (experimental)"), "{said}");
    }

    /// The fourth family's levels are its own three, `high` the one it takes
    /// when none is named: `medium`, a level of Qwen3.8's, is refused here,
    /// and `high`, which Qwen3.8 refuses, is taken.
    #[test]
    fn effort_on_qwen4_takes_low_high_and_xhigh_and_refuses_medium() {
        let mut oc = config::OpenAiCompatConfig::default();
        oc.set_model(OpenAiCompatPreset::Native, "qwen4-35b-a3b");
        let stored = |oc: &config::OpenAiCompatConfig| oc.effort_for_preset(OpenAiCompatPreset::Native).map(str::to_string);
        let run = |args: &str, oc: &mut config::OpenAiCompatConfig| apply_native_effort(args, oc);

        let (changed, said, kind) = run("", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Info));
        assert_eq!(
            said,
            "Thinking is on at the model's own level, high (the default) for qwen4-35b-a3b. This native model (experimental) thinks at one of its levels (low, high, xhigh): /effort <level> sets one, /effort on is its own (high), and /effort off answers without thinking first. A change takes effect on your next message, which then reads the whole prompt again."
        );
        for level in ["low", "high", "xhigh"] {
            let (changed, said, kind) = run(level, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info));
            assert_eq!(said, format!("Thinking is on for qwen4-35b-a3b at {level}. {READS_PROMPT}"), "each is another level than the one before");
            assert_eq!(stored(&oc).as_deref(), Some(level));
        }
        for no_level in ["medium", "max"] {
            let (changed, said, kind) = run(no_level, &mut oc);
            assert_eq!((changed, kind), (false, SystemMessageType::Error), "{no_level}");
            assert_eq!(said, format!("'{no_level}' is no level of qwen4-35b-a3b: it takes low, high, xhigh. Nothing was changed."));
            assert_eq!(stored(&oc).as_deref(), Some("xhigh"));
        }
        let (changed, said, _) = run("off", &mut oc);
        assert!(changed && said.starts_with("Thinking is off for qwen4-35b-a3b: it answers without thinking first."), "{said}");
        assert_eq!(stored(&oc).as_deref(), Some("off"));
        for (back, next) in [("on", READS_PROMPT), ("reset", "Takes effect on your next message.")] {
            let (changed, said, _) = run(back, &mut oc);
            assert!(changed);
            assert_eq!(said, format!("Thinking is on for qwen4-35b-a3b at its own level, high (the default). {next}"));
            assert_eq!(stored(&oc), None);
        }
    }

    /// A model whose family has no switch for thinking: `/effort off` and the
    /// family's own word for its least level both store that level and say
    /// what it comes to; the levels of other providers are levels of its
    /// own, and nothing but the family's words is stored.
    #[test]
    fn effort_on_a_native_model_without_a_switch_says_what_its_least_comes_to() {
        let mut oc = config::OpenAiCompatConfig::default();
        oc.set_model(OpenAiCompatPreset::Native, "inkling-2-mini");
        let stored = |oc: &config::OpenAiCompatConfig| oc.effort_for_preset(OpenAiCompatPreset::Native).map(str::to_string);
        let run = |args: &str, oc: &mut config::OpenAiCompatConfig| native_effort(contract::Family::Inkling2, "inkling-2-mini", args, oc);

        let (changed, said, kind) = run("", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Info));
        assert_eq!(
            said,
            "Thinking is on at the model's own level, high (the default) for inkling-2-mini. This native model (experimental) thinks at one of its levels (minimal, low, medium, high, xhigh, max): /effort <level> sets one, /effort on is its own (high), and /effort off is its least (none): it has no switch, and thinks a little even then. A change takes effect on your next message, which then reads the conversation again."
        );
        // Each is another level than the one before but `max`, which the template writes as `xhigh`.
        let plain = "Takes effect on your next message.";
        for (level, next) in [("minimal", READS_CONVERSATION), ("low", READS_CONVERSATION), ("medium", READS_CONVERSATION), ("high", READS_CONVERSATION), ("xhigh", READS_CONVERSATION), ("max", plain)] {
            let (changed, said, kind) = run(level, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info));
            assert_eq!(said, format!("Thinking is on for inkling-2-mini at {level}. {next}"));
            assert_eq!(stored(&oc).as_deref(), Some(level));
        }
        for (off, next) in [("off", READS_CONVERSATION), ("none", plain), ("NONE", plain)] {
            let (changed, said, kind) = run(off, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info), "{off}");
            assert_eq!(
                said,
                format!("Thinking is at its least (none) for inkling-2-mini: it has no switch, and thinks a little before it answers even then. /effort on brings its own level back. {next}")
            );
            assert_eq!(stored(&oc).as_deref(), Some("none"));
        }
        assert!(run("", &mut oc).1.starts_with("Thinking is at its least (none) for inkling-2-mini. "));
        for (back, next) in [("on", READS_CONVERSATION), ("reset", plain)] {
            let (changed, said, _) = run(back, &mut oc);
            assert!(changed);
            assert_eq!(said, format!("Thinking is on for inkling-2-mini at its own level, high (the default). {next}"));
            assert_eq!(stored(&oc), None);
        }
        let (changed, said, kind) = run("sometimes", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Error));
        assert!(said.starts_with("'sometimes' is not on, off or a level. "), "{said}");
        assert_eq!(stored(&oc), None, "a word that is none of its own stores nothing");
    }

    /// A model without a switch whose least level is one of its levels
    /// (Muse Glimmer 1.5 30B): `/effort off` stores the family's word for off
    /// and says the least level it comes to, `/effort low` sets that level
    /// by its own name, and a level of another model is refused by name.
    #[test]
    fn effort_on_a_native_model_whose_least_is_one_of_its_levels_says_so_for_off_alone() {
        let mut oc = config::OpenAiCompatConfig::default();
        oc.set_model(OpenAiCompatPreset::Native, "muse-glimmer-1.5-30b");
        let stored = |oc: &config::OpenAiCompatConfig| oc.effort_for_preset(OpenAiCompatPreset::Native).map(str::to_string);
        let run = |args: &str, oc: &mut config::OpenAiCompatConfig| native_effort(contract::Family::Glimmer15, "muse-glimmer-1.5-30b", args, oc);

        let (changed, said, kind) = run("", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Info));
        assert_eq!(
            said,
            "Thinking is on at the model's own level, xhigh (the default) for muse-glimmer-1.5-30b. This native model (experimental) thinks at one of its levels (low, medium, high, xhigh): /effort <level> sets one, /effort on is its own (xhigh), and /effort off is its least (low): it has no switch, and thinks a little even then. A change takes effect on your next message, which then reads the whole prompt again."
        );
        for level in ["low", "medium", "high", "xhigh"] {
            let (changed, said, kind) = run(level, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info));
            assert_eq!(said, format!("Thinking is on for muse-glimmer-1.5-30b at {level}. {READS_PROMPT}"), "each is another level than the one before");
            assert_eq!(stored(&oc).as_deref(), Some(level));
        }
        for (off, next) in [("off", READS_PROMPT), ("OFF", "Takes effect on your next message.")] {
            let (changed, said, kind) = run(off, &mut oc);
            assert_eq!((changed, kind), (true, SystemMessageType::Info), "{off}");
            assert_eq!(
                said,
                format!("Thinking is at its least (low) for muse-glimmer-1.5-30b: it has no switch, and thinks a little before it answers even then. /effort on brings its own level back. {next}")
            );
            assert_eq!(stored(&oc).as_deref(), Some("off"));
        }
        assert!(run("", &mut oc).1.starts_with("Thinking is at its least (low) for muse-glimmer-1.5-30b. "));
        // Levels of other models, which the server would answer with an
        // error: `max`, a level of the providers', is refused by name, and
        // `minimal` and `none`, words of one other family alone, as words
        // that are none of this command's. Nothing is stored for either.
        let (changed, said, kind) = run("max", &mut oc);
        assert_eq!((changed, kind), (false, SystemMessageType::Error));
        assert_eq!(said, "'max' is no level of muse-glimmer-1.5-30b: it takes low, medium, high, xhigh. Nothing was changed.");
        for other in ["minimal", "none"] {
            let (changed, said, kind) = run(other, &mut oc);
            assert_eq!((changed, kind), (false, SystemMessageType::Error), "{other}");
            assert!(said.starts_with(&format!("'{other}' is not on, off or a level. This native model (experimental) thinks at one of its levels (low, medium, high, xhigh)")), "{said}");
        }
        assert_eq!(stored(&oc).as_deref(), Some("off"));
        for (back, next) in [("on", READS_PROMPT), ("reset", "Takes effect on your next message.")] {
            let (changed, said, _) = run(back, &mut oc);
            assert!(changed);
            assert_eq!(said, format!("Thinking is on for muse-glimmer-1.5-30b at its own level, xhigh (the default). {next}"));
            assert_eq!(stored(&oc), None);
        }
    }

    #[test]
    fn native_is_read_into_its_forms() {
        use {MachineAction as M, StoredAction as S};
        let machine = NativeAction::Machine;
        let stored = NativeAction::Stored;
        for show in ["", "   ", "status", "list", "LIST"] {
            assert_eq!(parse_native(show), machine(M::Show), "{show:?}");
        }
        assert_eq!(parse_native("help"), machine(M::Help));
        assert_eq!(parse_native("import"), machine(M::Import));
        assert_eq!(parse_native("import qwen3.8-27b"), NativeAction::Refused("/native import takes nothing after it. /native help shows the forms.".into()));
        assert_eq!(parse_native("install qwen3.8-27b"), machine(M::Install(q27())));
        assert_eq!(parse_native("terms"), machine(M::Terms(None)));
        assert_eq!(parse_native("Terms INKLING-2-MINI"), machine(M::Terms(Some(inkling()))));
        assert_eq!(parse_native("accept inkling-2-mini"), machine(M::Accept(inkling())));
        assert_eq!(parse_native("remove QWEN4-35B-A3B"), machine(M::Remove(q4())));
        // A name an id could be that is no model of the catalogue: the
        // directory of a model an earlier release had, looked for when the
        // command runs.
        assert_eq!(parse_native("remove qwen3.5-4b"), NativeAction::RemoveOther("qwen3.5-4b".into()));
        assert_eq!(parse_native("Remove QWEN3.5-9B"), NativeAction::RemoveOther("QWEN3.5-9B".into()));
        assert_eq!(parse_native("cancel"), machine(M::Cancel));
        assert_eq!(parse_native("use qwen4-35b-a3b"), stored(S::Use(q4(), None)));
        assert_eq!(parse_native("use qwen4-35b-a3b 32768"), stored(S::Use(q4(), Some(32_768))));
        assert_eq!(parse_native("USE Qwen4-35B-A3B 16,384"), stored(S::Use(q4(), Some(16_384))));
        assert_eq!(parse_native("off"), stored(S::Off));
        assert_eq!(parse_native("context"), stored(S::Context(ContextAction::Show)));
        assert_eq!(parse_native("context 32768"), stored(S::Context(ContextAction::Set(32_768))));
        assert_eq!(parse_native("context 65,536"), stored(S::Context(ContextAction::Set(65_536))));
        assert_eq!(parse_native("Context Reset"), stored(S::Context(ContextAction::Reset)));
        for (bad, why) in [
            ("install", "/native install takes one model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("use", "/native use takes one model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("use qwen3.8-27b qwen4-35b-a3b", "'qwen4-35b-a3b' is not a number of tokens."),
            ("use qwen3.8-9b 4096", "'qwen3.8-9b' is not a native model; the catalogue: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("use 4096", "'4096' is not a native model; the catalogue: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("use qwen3.8-27b 4096 now", "/native use takes one model and, after it, one number of tokens."),
            ("remove Not_A_Model", "'Not_A_Model' is not a native model; the catalogue: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("remove qwen3.5-4b qwen3.5-9b", "/native remove takes one model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("remove", "/native remove takes one model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("accept", "/native accept takes one model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("accept all", "'all' is not a native model; the catalogue: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("terms inkling-2-mini now", "/native terms takes one model: qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16."),
            ("off now", "/native off takes nothing after it."),
            ("list all", "/native list takes nothing after it."),
            ("context many", "'many' is not a number of tokens."),
            ("context 1 2", "/native context takes one number of tokens, or reset."),
            ("context -4", "'-4' is not a number of tokens."),
            ("frobnicate", "'frobnicate' is not a form of /native."),
        ] {
            assert_eq!(parse_native(bad), NativeAction::Refused(format!("{why} /native help shows the forms.")), "{bad}");
        }
        // Every model of the catalogue is a model each form takes, and the usage names it.
        for model in &contract::CATALOGUE {
            for verb in ["install", "use", "remove", "terms", "accept"] {
                assert!(!matches!(parse_native(&format!("{verb} {}", model.id)), NativeAction::Refused(_) | NativeAction::RemoveOther(_)), "{verb} {}", model.id);
            }
            assert_eq!(parse_native(&format!("remove {}", model.id.to_ascii_uppercase())), machine(M::Remove(model)), "{}", model.id);
            assert!(native_usage().contains(model.id), "{}", model.id);
        }
        assert!(native_usage().starts_with("Usage: /native | /native install <model> | /native import | /native use <model> [<tokens>] | /native off | /native context [<tokens>|reset] | /native terms [<model>] | /native accept <model> | /native remove <model> | /native cancel\n"));
    }

    /// `/native import` says how and where from, and prints no address of
    /// the console and no token: the brain holds neither.
    #[test]
    fn the_import_form_says_how_and_prints_no_address_or_token_of_its_own() {
        let said = import_instructions();
        assert!(said.starts_with("A model's files come in through the web console, from a browser on another machine (experimental): in the sidebar, /native with the action import, then a file."), "{said}");
        for model in &contract::CATALOGUE {
            // Both files of each model, each with its size and where another machine fetches it.
            let both = format!(
                "for {}, {} ({} MB, from {}) and, to read images, {} ({} MB, from {})",
                model.id,
                model.file,
                mb(model.bytes),
                model.url(),
                model.images.file,
                mb(model.images.bytes),
                model.url_of(contract::Part::Images)
            );
            assert!(said.contains(&both), "{}: {said}", model.id);
        }
        assert!(said.contains("keeps nothing of a file that is not the catalogue's") && said.ends_with("/native use <model> loads it then."), "{said}");
        for never in ["3345", "token", "/embraOS", "localhost", "127.0.0.1"] {
            assert!(!said.contains(never), "{never}: {said}");
        }
    }

    /// A stand-in for the updater that answers the three commands `/native`
    /// runs: the list, an install that waits for `gate`, and a removal the
    /// updater refuses.
    fn updater(root: &std::path::Path, gate: &std::path::Path) -> Vec<OsString> {
        stand_in(
            root,
            &format!(
                "case \"$1\" in\n\
                 model-list)\n  echo 'qwen3.8-27b  Qwen3.8 27B (Q4_K_M, 16217 MB, Apache-2.0): installed'\n  echo 'qwen4-35b-a3b  Qwen4 35B-A3B (Q4_K_M, 34406 MB, Apache-2.0): not installed'\n  echo 'DATA has 1840 MB free' ;;\n\
                 model-install)\n  echo \"$2: received 1720 of 34406 MB (5%)\"\n  until [ -e '{}' ]; do sleep 0.02; done\n  echo \"$2: installed and verified\" ;;\n\
                 model-remove)\n  echo \"refused: the settings ask for $2 to be kept loaded; free it first (/native off)\" >&2\n  exit 2 ;;\n\
                 esac",
                gate.display()
            ),
        )
    }

    fn config_of(provider: &str, openai_compat: serde_json::Value) -> config::SystemConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Embra", "api_key": "k", "timezone": "UTC", "deployment_mode": "phase2",
            "created_at": "", "version": "test", "api_provider": provider, "openai_compat": openai_compat,
        }))
        .expect("a configuration")
    }

    /// `/native remove <name>` for the directory a release with other models
    /// left on DATA: removed by the updater in one run where the directory
    /// is there, answered as a name that is no model where it is not, not
    /// started while this brain's own job runs, and the updater's refusal
    /// said in its words. Before a session too; a model of the catalogue
    /// beside it is untouched.
    #[tokio::test]
    async fn the_files_of_a_model_the_catalogue_does_not_have_are_removed_by_their_name() {
        let (root, mut env) = machine("native-remove-other");
        let (gate, lock, hold, go) = (root.join("go-on"), root.join("locked"), root.join("hold"), root.join("go"));
        env.updater = stand_in(
            &root,
            &format!(
                "case \"$1\" in\n\
                 model-install)\n  echo \"$2: received 1720 of 34406 MB (5%)\"\n  until [ -e '{}' ]; do sleep 0.02; done\n  echo \"$2: installed and verified\" ;;\n\
                 model-remove-other)\n  if [ -e '{}' ]; then echo 'refused: another model job is running' >&2; exit 2; fi\n  \
                 if [ -e '{}' ]; then until [ -e '{}' ]; do sleep 0.02; done; fi\n  rm -r '{}'/\"$2\"\n  echo \"$2: removed, 3326 MB freed\" ;;\n\
                 esac",
                gate.display(),
                lock.display(),
                hold.display(),
                go.display(),
                env.models.display()
            ),
        );
        let jobs = Jobs::default();
        let (tx, mut rx) = mpsc::channel(16);
        const INFO: i32 = SystemMessageType::Info as i32;
        let no_model = format!("'qwen3.5-4b' is not a native model; the catalogue: {}. /native help shows the forms.", catalogue_ids());

        // No such directory: the name is no model, as it was.
        handle_native_before_a_session("remove qwen3.5-4b", &tx, &env, &jobs).await;
        assert_eq!(heard(&mut rx), (SystemMessageType::Error as i32, no_model.clone()));

        let left = env.models.join("qwen3.5-4b");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("Qwen3.5-4B-Q4_K_M.gguf"), b"weights").unwrap();
        std::fs::create_dir_all(q27().dir(&env.models)).unwrap();

        // A job of somebody else's holds the models' lock: the updater's refusal, and nothing removed.
        std::fs::write(&lock, "").unwrap();
        handle_native_before_a_session("remove QWEN3.5-4B", &tx, &env, &jobs).await;
        assert_eq!(heard(&mut rx), (INFO, "Removing the files of qwen3.5-4b, a model this release's catalogue does not have.".to_string()));
        assert_eq!(heard(&mut rx), (SystemMessageType::Error as i32, "The removal of qwen3.5-4b did not finish: another model job is running.".to_string()));
        assert!(left.exists());
        std::fs::remove_file(&lock).unwrap();

        // This brain's own job runs: nothing is started.
        handle_native_before_a_session("install qwen4-35b-a3b", &tx, &env, &jobs).await;
        assert!(told(&mut rx).await.starts_with("Installing qwen4-35b-a3b: "));
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: received 1720 of 34406 MB (5%)");
        handle_native_before_a_session("remove qwen3.5-4b", &tx, &env, &jobs).await;
        assert_eq!(
            told(&mut rx).await,
            "Not started: the download of qwen4-35b-a3b runs (qwen4-35b-a3b: received 1720 of 34406 MB (5%)), and one job runs at a time. /native cancel stops it."
        );
        assert!(left.exists());
        std::fs::write(&gate, "").unwrap();
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: installed and verified");
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b is installed. /native use qwen4-35b-a3b loads it.");

        // While the updater's one run lasts, /native names the removal and
        // /native cancel leaves it; then it is removed, and the catalogue's
        // model beside it is as it was.
        std::fs::write(&hold, "").unwrap();
        let (tx2, env2, jobs2) = (tx.clone(), env.clone(), jobs.clone());
        let removal = tokio::spawn(async move { handle_native_before_a_session("remove qwen3.5-4b", &tx2, &env2, &jobs2).await });
        assert_eq!(told(&mut rx).await, "Removing the files of qwen3.5-4b, a model this release's catalogue does not have.");
        while jobs.removing().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let shown = show_native(&env, &jobs, None).await;
        assert!(shown.contains("\n  The removal of qwen3.5-4b runs: the files of a model this release's catalogue does not have.\n"), "{shown}");
        machine_action(MachineAction::Cancel, &tx, &env, &jobs, None).await;
        assert_eq!(told(&mut rx).await, "The removal of qwen3.5-4b is one run of the updater's and is not stopped: it ends by itself.");
        // A second such removal beside it is not started, and the first stays the one that is named.
        std::fs::create_dir_all(env.models.join("qwen3.5-9b")).unwrap();
        handle_native_before_a_session("remove qwen3.5-9b", &tx, &env, &jobs).await;
        assert_eq!(told(&mut rx).await, "Not started: the removal of qwen3.5-4b runs, and one job runs at a time.");
        assert_eq!(jobs.removing().as_deref(), Some("qwen3.5-4b"));
        assert!(env.models.join("qwen3.5-9b").exists());
        std::fs::write(&go, "").unwrap();
        removal.await.unwrap();
        assert_eq!(heard(&mut rx), (INFO, "qwen3.5-4b: removed, 3326 MB freed".to_string()));
        assert!(!left.exists() && q27().dir(&env.models).exists());
        assert_eq!(jobs.removing(), None);
        std::fs::remove_file(&hold).unwrap();
        // Gone: the name is no model again.
        handle_native_before_a_session("remove qwen3.5-4b", &tx, &env, &jobs).await;
        assert_eq!(heard(&mut rx), (SystemMessageType::Error as i32, no_model));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn native_shows_the_files_what_is_kept_loaded_the_server_and_the_job() {
        use crate::native_model::test_support::status;
        use embra_boot::native_model::ServiceState;
        let (root, mut env) = machine("native-show");
        let gate = root.join("go-on");
        env.updater = updater(&root, &gate);
        let jobs = Jobs::default();

        // Before a session, with nothing asked for and no embrad on the machine.
        assert_eq!(
            show_native(&env, &jobs, None).await,
            "Native models (experimental): a model that runs on this machine.\n  \
             qwen3.8-27b  Qwen3.8 27B (Q4_K_M, 16217 MB, Apache-2.0): installed\n  \
             qwen4-35b-a3b  Qwen4 35B-A3B (Q4_K_M, 34406 MB, Apache-2.0): not installed\n  \
             DATA has 1840 MB free\n  \
             Kept loaded: none. /native use <model> loads one.\n  \
             /native help shows the forms."
        );

        // A model kept loaded that leads the session, thinking off, its server ready.
        let wanted = Wanted::new(q27());
        contract::write_settings(&env.settings, Some(&wanted)).unwrap();
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(wanted), "")).unwrap();
        let cfg = config_of("native", serde_json::json!({"native_model": "qwen3.8-27b", "native_effort_by_model": {"qwen3.8-27b": "off"}}));
        let shown = show_native(&env, &jobs, Some(&cfg)).await;
        assert!(
            shown.contains("\n  Kept loaded: qwen3.8-27b, context window 65536, thinking off. It leads the session.\n  The model server: ready, context window 65536, reads text alone (its image file is not installed).\n  /native help"),
            "{shown}"
        );
        // Once embrad's status names the backend the processor is given, the same line says it.
        let mut named = status(ServiceState::Ready, Some(wanted), "");
        (named.images, named.backend) = (true, Some("haswell".to_string()));
        contract::write_status(&env.status, &named).unwrap();
        let shown = show_native(&env, &jobs, Some(&cfg)).await;
        assert!(shown.contains("\n  The model server: ready, context window 65536, reads images, processor backend haswell.\n  /native help"), "{shown}");
        contract::write_status(&env.status, &status(ServiceState::Ready, Some(wanted), "")).unwrap();
        // Another provider leads; the model thinks; before a session the thinking is not said.
        let cfg = config_of("anthropic", serde_json::json!({"native_model": "qwen3.8-27b"}));
        assert!(show_native(&env, &jobs, Some(&cfg)).await.contains("\n  Kept loaded: qwen3.8-27b, context window 65536, thinking on.\n"));
        assert!(show_native(&env, &jobs, None).await.contains("\n  Kept loaded: qwen3.8-27b, context window 65536.\n"));

        // A job that runs, with how far it is; then how it ended.
        let (tx, mut rx) = mpsc::channel(16);
        machine_action(MachineAction::Install(q4()), &tx, &env, &jobs, None).await;
        assert_eq!(
            told(&mut rx).await,
            "Installing qwen4-35b-a3b: its model file (34406 MB) and its image file (857 MB) are downloaded and checked, a file that is there already is left alone, and the lines below follow the updater. The session stays usable; /native cancel stops it."
        );
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: received 1720 of 34406 MB (5%)");
        assert!(show_native(&env, &jobs, None)
            .await
            .contains("\n  The download of qwen4-35b-a3b runs: qwen4-35b-a3b: received 1720 of 34406 MB (5%). /native cancel stops it.\n"));
        // One job at a time.
        machine_action(MachineAction::Remove(q27()), &tx, &env, &jobs, None).await;
        assert_eq!(
            told(&mut rx).await,
            "Not started: the download of qwen4-35b-a3b runs (qwen4-35b-a3b: received 1720 of 34406 MB (5%)), and one job runs at a time. /native cancel stops it."
        );
        std::fs::write(&gate, "").unwrap();
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: installed and verified");
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b is installed. /native use qwen4-35b-a3b loads it.");
        assert!(show_native(&env, &jobs, None).await.contains("\n  The last job, the download of qwen4-35b-a3b: done.\n"));

        // A removal the updater refuses is said in the updater's words.
        machine_action(MachineAction::Remove(q27()), &tx, &env, &jobs, None).await;
        assert_eq!(told(&mut rx).await, "Removing the files of qwen3.8-27b.");
        assert_eq!(
            told(&mut rx).await,
            "The removal of qwen3.8-27b did not finish: the settings ask for qwen3.8-27b to be kept loaded; free it first (/native off)."
        );

        // No updater on this machine: the rest is shown all the same.
        env.updater = vec![OsString::from(root.join("no-such-updater"))];
        let shown = show_native(&env, &jobs, None).await;
        assert!(shown.contains("\n  The models' files could not be listed: the updater could not be run ("), "{shown}");
        assert!(shown.contains("\n  Kept loaded: qwen3.8-27b, context window 65536.\n"), "{shown}");

        machine_action(MachineAction::Help, &tx, &env, &jobs, None).await;
        assert_eq!(told(&mut rx).await, native_usage());

        // Settings an earlier release wrote for a model this catalogue does
        // not have: none is kept loaded, and the stored configuration says
        // which model it was; before a session the record's own refusal.
        std::fs::write(&env.settings, "model=qwen3.5-4b\ncontext=65536\n").unwrap();
        let stale = config_of("anthropic", serde_json::json!({"native_model": "qwen3.5-4b"}));
        let shown = show_native(&env, &jobs, Some(&stale)).await;
        assert!(
            shown.contains("\n  Kept loaded: none. The settings ask for qwen3.5-4b, which is no model of this release's catalogue: /native use <model> asks for one it has.\n"),
            "{shown}"
        );
        // Before a session the record says it alone, and so it is said the same way.
        let shown = show_native(&env, &jobs, None).await;
        assert!(shown.contains("\n  Kept loaded: none. The settings ask for qwen3.5-4b, which is no model of this release's catalogue: /native use <model> asks for one it has.\n"), "{shown}");
        // A record that cannot be read for another reason says that reason.
        std::fs::write(&env.settings, "model=qwen3.8-27b\ncontext=many\n").unwrap();
        let shown = show_native(&env, &jobs, Some(&stale)).await;
        assert!(shown.contains("\n  Kept loaded: the settings cannot be read (context=many: not a number of tokens).\n"), "{shown}");
    }

    #[tokio::test]
    async fn native_cancel_stops_the_job_that_runs() {
        let (root, mut env) = machine("native-cancel");
        env.updater = updater(&root, &root.join("never"));
        let jobs = Jobs::default();
        let (tx, mut rx) = mpsc::channel(16);
        machine_action(MachineAction::Cancel, &tx, &env, &jobs, None).await;
        assert_eq!(told(&mut rx).await, "No model job runs.");

        machine_action(MachineAction::Install(q4()), &tx, &env, &jobs, None).await;
        assert!(told(&mut rx).await.starts_with("Installing qwen4-35b-a3b: "));
        assert_eq!(told(&mut rx).await, "qwen4-35b-a3b: received 1720 of 34406 MB (5%)");
        machine_action(MachineAction::Cancel, &tx, &env, &jobs, None).await;
        assert_eq!(told(&mut rx).await, "Stopping the download of qwen4-35b-a3b.");
        assert_eq!(told(&mut rx).await, "The download of qwen4-35b-a3b was stopped. What arrived is kept, and the next install goes on from it.");
        assert!(jobs.running().is_none());

        // A job this brain did not start holds the models' lock: an upload.
        let lock = contract::job_lock(&env.models).unwrap().expect("no job holds it");
        machine_action(MachineAction::Cancel, &tx, &env, &jobs, None).await;
        assert_eq!(
            told(&mut rx).await,
            "The model job that runs was not started by this brain (an upload through the web console): it ends with its upload."
        );
        assert!(show_native(&env, &jobs, None)
            .await
            .contains("\n  A model job runs that this brain did not start: an upload through the web console.\n"));
        drop(lock);
    }

    /// A database that holds `cfg` and takes its saves.
    async fn db_with(cfg: &config::SystemConfig) -> MockServer {
        let server = MockServer::start().await;
        let envelope = |data: serde_json::Value| ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "meta": {}, "data": data}));
        Mock::given(method("GET")).and(path("/config.system/docs/config")).respond_with(envelope(serde_json::to_value(cfg).unwrap())).mount(&server).await;
        Mock::given(method("GET")).and(path("/config.system")).respond_with(envelope(serde_json::json!({}))).mount(&server).await;
        Mock::given(method("POST")).and(path("/config.system/docs")).respond_with(envelope(serde_json::json!({"_id": "config"}))).mount(&server).await;
        server
    }

    /// The `openai_compat` block of each configuration saved, in order.
    async fn saved(server: &MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/config.system/docs")
            .map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).expect("a configuration")["openai_compat"].clone())
            .collect()
    }

    #[tokio::test]
    async fn native_off_frees_the_model_and_is_refused_while_one_leads_the_session() {
        let (_root, env) = machine("native-off");
        let wanted = Wanted::new(q27());
        contract::write_settings(&env.settings, Some(&wanted)).unwrap();
        let (tx, mut rx) = mpsc::channel(16);

        // A native model leads the session: refused, and nothing is touched.
        let server = db_with(&config_of("native", serde_json::json!({"native_model": "qwen3.8-27b"}))).await;
        native_off(&tx, &Arc::new(WardsonDbClient::from_url(&server.uri())), &env).await;
        assert_eq!(
            told(&mut rx).await,
            "Not freed: a native model leads the session, and /native off would leave it without its model. Switch to another provider first (/provider <name>, with no session open), then /native off."
        );
        assert!(saved(&server).await.is_empty());
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(wanted)));

        // Another provider leads: the configuration keeps none, and the record names none.
        let server = db_with(&config_of("anthropic", serde_json::json!({"native_model": "qwen3.8-27b", "native_context_by_model": {"qwen3.8-27b": 32768}}))).await;
        native_off(&tx, &Arc::new(WardsonDbClient::from_url(&server.uri())), &env).await;
        assert_eq!(
            told(&mut rx).await,
            "qwen3.8-27b is no longer kept loaded (experimental): embrad ends the model server within seconds, and its memory is free. /native use qwen3.8-27b loads it again."
        );
        let saved = saved(&server).await;
        assert_eq!(saved.len(), 1);
        assert!(saved[0].get("native_model").is_none(), "none is kept loaded: {}", saved[0]);
        assert_eq!(saved[0]["native_context_by_model"]["qwen3.8-27b"], 32768, "the model's window stays its own");
        assert_eq!(contract::read_settings(&env.settings), Ok(None));

        // A model an earlier release's catalogue had leads the session: it
        // has no model to lose, and another model is a way on as well.
        let server = db_with(&config_of("native", serde_json::json!({"native_model": "qwen3.5-4b"}))).await;
        native_off(&tx, &Arc::new(WardsonDbClient::from_url(&server.uri())), &env).await;
        assert_eq!(
            told(&mut rx).await,
            "Not changed: a native model leads the session, and the one stored for it, qwen3.5-4b, is no model of this release's catalogue. /native use <model> asks for a model the catalogue has; or switch to another provider first (/provider <name>, with no session open), then /native off."
        );
        assert!(self::saved(&server).await.is_empty());

        // A model an earlier release's catalogue had, its record still on
        // STATE: the configuration keeps none, the record is written anew,
        // and nothing is said of loading that model again.
        std::fs::write(&env.settings, "model=qwen3.5-4b\ncontext=65536\n").unwrap();
        assert!(contract::read_settings(&env.settings).is_err());
        let server = db_with(&config_of("anthropic", serde_json::json!({"native_model": "qwen3.5-4b"}))).await;
        native_off(&tx, &Arc::new(WardsonDbClient::from_url(&server.uri())), &env).await;
        assert_eq!(
            told(&mut rx).await,
            "qwen3.5-4b is no longer asked for: it is no model of this release's catalogue, and nothing was loaded for it. /native use <model> asks for one the catalogue has."
        );
        assert_eq!(contract::read_settings(&env.settings), Ok(None));
        let kept = self::saved(&server).await;
        assert!(kept.len() == 1 && kept[0].get("native_model").is_none(), "the configuration keeps none: {kept:?}");

        // None is kept loaded.
        let server = db_with(&config_of("anthropic", serde_json::json!({}))).await;
        native_off(&tx, &Arc::new(WardsonDbClient::from_url(&server.uri())), &env).await;
        assert_eq!(told(&mut rx).await, "No native model is kept loaded.");
    }

    #[tokio::test]
    async fn native_context_shows_sets_and_resets_the_loaded_models_window() {
        let (_root, env) = machine("native-context");
        contract::write_settings(&env.settings, Some(&Wanted::new(q27()))).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let hands = hands(&env);
        let run = |cfg: config::SystemConfig, action: ContextAction| {
            let (tx, hands) = (tx.clone(), hands.clone());
            async move {
                let server = db_with(&cfg).await;
                native_context(action, &tx, &Arc::new(WardsonDbClient::from_url(&server.uri())), &hands).await;
                saved(&server).await
            }
        };
        let default = || config_of("native", serde_json::json!({"native_model": "qwen3.8-27b"}));
        let narrowed = || config_of("native", serde_json::json!({"native_model": "qwen3.8-27b", "native_context_by_model": {"qwen3.8-27b": 32768}}));

        assert!(run(default(), ContextAction::Show).await.is_empty());
        assert_eq!(
            told(&mut rx).await,
            "qwen3.8-27b is kept loaded with a context window of 65536 tokens (the default). Qwen3.8 27B takes 1024 to 262144 tokens. /native context <tokens> loads it again with another window; a larger one takes more memory. /native context reset goes back to 65536."
        );
        assert!(run(narrowed(), ContextAction::Show).await.is_empty());
        assert!(told(&mut rx).await.starts_with("qwen3.8-27b is kept loaded with a context window of 32768 tokens (set with /native context). "));

        // A window: stored for the model, and the record asks for it.
        let saved_set = run(default(), ContextAction::Set(32_768)).await;
        assert_eq!(
            told(&mut rx).await,
            "qwen3.8-27b gets a context window of 32768 tokens (experimental): embrad ends the model server and loads the model again within seconds. A turn in flight on it is cut, and /continue sends its last call again."
        );
        assert_eq!(saved_set.len(), 1);
        assert_eq!(saved_set[0]["native_context_by_model"]["qwen3.8-27b"], 32768);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted { context: 32_768, ..Wanted::new(q27()) })));

        // The same window again: nothing to do.
        assert!(run(narrowed(), ContextAction::Set(32_768)).await.is_empty());
        assert_eq!(told(&mut rx).await, "qwen3.8-27b is kept loaded with a context window of 32768 tokens already.");
        assert!(run(default(), ContextAction::Reset).await.is_empty());
        assert_eq!(told(&mut rx).await, "qwen3.8-27b is kept loaded with a context window of 65536 tokens already.");

        // Back to the default.
        let saved_reset = run(narrowed(), ContextAction::Reset).await;
        assert!(told(&mut rx).await.starts_with("qwen3.8-27b gets a context window of 65536 tokens (experimental): "));
        assert!(saved_reset[0].get("native_context_by_model").is_none(), "{}", saved_reset[0]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(q27()))));
        // The default's own figure, set as the model's: the window stays.
        let saved_same = run(default(), ContextAction::Set(65_536)).await;
        assert_eq!(told(&mut rx).await, "qwen3.8-27b keeps its context window of 65536 tokens.");
        assert_eq!(saved_same[0]["native_context_by_model"]["qwen3.8-27b"], 65536);

        // A window the model cannot be given, and no model kept loaded.
        assert!(run(default(), ContextAction::Set(12)).await.is_empty());
        assert_eq!(told(&mut rx).await, "12 is not a context window for Qwen3.8 27B: 1024 to 262144 tokens. Nothing was changed.");
        assert!(run(config_of("anthropic", serde_json::json!({})), ContextAction::Set(32_768)).await.is_empty());
        assert_eq!(told(&mut rx).await, "No native model is chosen. /native lists the models, and /native use <model> loads one (experimental).");
    }

    /// `/native use` on the model kept loaded whose server embrad no longer
    /// starts: the load asks for it again, and the reply says so.
    #[test]
    fn a_load_says_when_a_halted_server_is_started_again() {
        let leads = config_of("native", serde_json::json!({"native_model": "qwen3.8-27b"}));
        assert_eq!(
            loaded_words(&leads, q27(), Loaded::Restarted, None),
            "qwen3.8-27b is asked for again: its model server had ended three times before it answered and was no longer started. embrad starts it now, and your next message waits for it."
        );
        let other = config_of("gemini", serde_json::json!({"native_model": "qwen3.8-27b"}));
        assert_eq!(
            loaded_words(&other, q27(), Loaded::Restarted, None),
            "qwen3.8-27b is asked for again: its model server had ended three times before it answered and was no longer started. embrad starts it now. Switch to it with /provider native when ready."
        );
        assert_eq!(loaded_words(&leads, q27(), Loaded::AsItWas, None), "qwen3.8-27b is the native model already.");
    }

    /// In a session every form is answered; before one, the forms that
    /// change the stored configuration are told to wait.
    #[tokio::test]
    async fn native_before_a_session_answers_the_machines_forms_alone() {
        let (root, mut env) = machine("native-before");
        env.updater = updater(&root, &root.join("never"));
        let jobs = Jobs::default();
        let (tx, mut rx) = mpsc::channel(16);
        for stored in ["use qwen3.8-27b", "off", "context", "context 32768", "context reset"] {
            handle_native_before_a_session(stored, &tx, &env, &jobs).await;
            assert_eq!(told(&mut rx).await, NATIVE_NOT_BEFORE_A_SESSION, "{stored}");
        }
        assert!(!env.settings.exists(), "nothing was asked of embrad");
        handle_native_before_a_session("", &tx, &env, &jobs).await;
        assert!(told(&mut rx).await.starts_with("Native models (experimental): a model that runs on this machine.\n  qwen3.8-27b  "));
        handle_native_before_a_session("frobnicate", &tx, &env, &jobs).await;
        assert_eq!(told(&mut rx).await, "'frobnicate' is not a form of /native. /native help shows the forms.");
        handle_native_before_a_session("cancel", &tx, &env, &jobs).await;
        assert_eq!(told(&mut rx).await, "No model job runs.");
        handle_native_before_a_session("import", &tx, &env, &jobs).await;
        assert_eq!(told(&mut rx).await, import_instructions());
    }

    /// The terms a model comes with are the machine's matter, shown and
    /// accepted before a session too. A model that comes with a policy on
    /// its use is not installed before the policy is accepted here: the
    /// console is shown the policy's notice word for word and the command
    /// that accepts it, and no job is started. `/native accept` records the
    /// acceptance with the policy's date; a model with its licence alone
    /// has nothing to accept, and nothing is written for it.
    #[tokio::test]
    async fn a_models_terms_are_shown_and_accepted_with_a_command_before_a_session_too() {
        let (root, mut env) = machine("native-terms");
        env.updater = updater(&root, &root.join("never"));
        let jobs = Jobs::default();
        let (tx, mut rx) = mpsc::channel(16);
        let notice = inkling().use_policy.expect("it comes with a policy").notice;

        handle_native_before_a_session("terms", &tx, &env, &jobs).await;
        assert_eq!(
            told(&mut rx).await,
            "The licences and terms of the native models (experimental):\n  \
             qwen3.8-27b  Qwen3.8 27B: Apache-2.0; nothing beside its licence.\n  \
             qwen3.8-27b-bf16  Qwen3.8 27B BF16: Apache-2.0; nothing beside its licence.\n  \
             inkling-2-mini  Inkling 2 Mini: Apache-2.0, with its maker's Model Acceptable Use Policy (https://thinkingmachines.ai/model-acceptable-use-policy/, of July 15, 2026): \
             not accepted on this machine. /native terms inkling-2-mini shows it, and /native accept inkling-2-mini accepts it.\n  \
             qwen4-35b-a3b  Qwen4 35B-A3B: Apache-2.0; nothing beside its licence.\n  \
             bonsai-2.5-27b  Ternary Bonsai 2.5 27B: Apache-2.0; nothing beside its licence.\n  \
             muse-glimmer-1.5-30b  Muse Glimmer 1.5 30B: Apache-2.0, with its maker's Muse Glimmer Usage Policy (https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B/blob/main/USAGE_POLICY.md, of December 18, 2026): \
             not accepted on this machine. /native terms muse-glimmer-1.5-30b shows it, and /native accept muse-glimmer-1.5-30b accepts it.\n  \
             muse-glimmer-1.5-30b-bf16  Muse Glimmer 1.5 30B BF16: Apache-2.0, with its maker's Muse Glimmer Usage Policy (https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B/blob/main/USAGE_POLICY.md, of December 18, 2026): \
             not accepted on this machine. /native terms muse-glimmer-1.5-30b-bf16 shows it, and /native accept muse-glimmer-1.5-30b-bf16 accepts it."
        );
        handle_native_before_a_session("terms inkling-2-mini", &tx, &env, &jobs).await;
        assert_eq!(
            told(&mut rx).await,
            format!(
                "{notice}\n\nOn this machine the Model Acceptable Use Policy of July 15, 2026 is not accepted: /native accept inkling-2-mini accepts it, and until then inkling-2-mini is neither installed, imported nor loaded here."
            )
        );
        handle_native_before_a_session("terms qwen3.8-27b", &tx, &env, &jobs).await;
        let alone = "qwen3.8-27b (Qwen3.8 27B) comes with its licence alone, Apache-2.0: there is nothing to accept.";
        assert_eq!(told(&mut rx).await, alone);

        // Not installed, and no job: the notice, and the way.
        handle_native_before_a_session("install inkling-2-mini", &tx, &env, &jobs).await;
        assert_eq!(told(&mut rx).await, format!("{notice}\n\nNot installed: {INKLING_OPEN}. Nothing was changed."));
        assert!(jobs.running().is_none() && jobs.last().is_none(), "no job was started");

        // Accepted with the command: recorded, with the notice that was accepted.
        handle_native_before_a_session("accept inkling-2-mini", &tx, &env, &jobs).await;
        assert_eq!(
            told(&mut rx).await,
            format!(
                "{notice}\n\nAccepted on this machine and recorded: the Model Acceptable Use Policy of July 15, 2026, which Inkling 2 Mini comes with. /native install inkling-2-mini downloads the model, /native use inkling-2-mini loads it, and an upload of its files is taken."
            )
        );
        let contract::Terms::Accepted(accepted) = contract::terms_of(inkling(), &env.terms()) else { panic!("the acceptance was recorded") };
        assert_eq!((accepted.policy.as_str(), accepted.reviewed.as_str(), accepted.by.as_str()), ("Model Acceptable Use Policy", "July 15, 2026", "command"));
        assert!(accepted.at > 1_700_000_000, "the time it was given: {}", accepted.at);
        // Again: nothing is written a second time.
        handle_native_before_a_session("accept inkling-2-mini", &tx, &env, &jobs).await;
        let again = told(&mut rx).await;
        assert!(
            again.starts_with("The Model Acceptable Use Policy that inkling-2-mini comes with is accepted on this machine already (20") && again.ends_with(" UTC, with /native accept). Nothing was changed."),
            "{again}"
        );
        assert_eq!(contract::terms_of(inkling(), &env.terms()), contract::Terms::Accepted(accepted));
        handle_native_before_a_session("terms inkling-2-mini", &tx, &env, &jobs).await;
        let stands = told(&mut rx).await;
        assert!(
            stands.starts_with(&format!("{notice}\n\nOn this machine the Model Acceptable Use Policy of July 15, 2026 is accepted (20")) && stands.ends_with(" UTC, with /native accept)."),
            "{stands}"
        );
        handle_native_before_a_session("terms", &tx, &env, &jobs).await;
        assert!(told(&mut rx).await.contains(", of July 15, 2026): accepted on this machine (20"));

        // The licence alone: nothing to accept, and nothing written.
        handle_native_before_a_session("accept qwen3.8-27b", &tx, &env, &jobs).await;
        assert_eq!(told(&mut rx).await, alone);
        assert!(!contract::terms_path(&env.terms(), q27()).exists());

        // The install is started now.
        handle_native_before_a_session("install inkling-2-mini", &tx, &env, &jobs).await;
        assert!(told(&mut rx).await.starts_with("Installing inkling-2-mini: its model file (16668 MB) and its image file (609 MB) are downloaded and checked"));
        jobs.stop();
    }

    /// A command that would load a model whose terms are not accepted on
    /// this machine (`/native use`, `/model <name>`) loads nothing: no
    /// configuration names the model and embrad is asked for nothing,
    /// whatever stands on DATA. A record that does not count is said. With
    /// the acceptance the model is loaded as any other.
    #[tokio::test]
    async fn a_command_loads_no_model_whose_terms_are_not_accepted() {
        let (_root, env) = machine("terms-load");
        // Its files are there: a STATE from before the acceptance.
        install(inkling(), &env);
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        let (tx, mut rx) = mpsc::channel(16);
        let notice = inkling().use_policy.expect("it comes with a policy").notice;

        pick_native_model(inkling(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(told(&mut rx).await, format!("{notice}\n\nNot loaded: {INKLING_OPEN}. Nothing was changed."));
        // Whatever led there: the load itself names no such model.
        assert_eq!(load_native_model(inkling(), None, &db, &env).await.unwrap_err(), NotLoaded::Refused(INKLING_OPEN.to_string()));
        // What a refusal names as the way on is what helps there.
        let ways = [NotLoaded::Unrecorded("STATE is full".into()), NotLoaded::StillHalted("embrad did not let go".into())].map(|why| why.words(inkling()));
        assert!(ways[0].contains("at its next start") && ways[1].contains(&format!("/native use {}", inkling().id)) && !ways[1].contains("next start"), "{ways:?}");
        assert!(saved_models(&db_server).await.is_empty(), "no configuration was saved");
        assert!(!env.settings.exists(), "nothing was asked of embrad");

        // An acceptance of another date of the policy is not this release's, and is said.
        std::fs::create_dir_all(env.terms()).unwrap();
        std::fs::write(contract::terms_path(&env.terms(), inkling()), "policy=Model Acceptable Use Policy\nreviewed=March 1, 2026\nat=5\nby=command\n").unwrap();
        pick_native_model(inkling(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(
            told(&mut rx).await,
            format!(
                "{notice}\n\nNot loaded: {INKLING_OPEN}. Its record: the acceptance recorded is of the Model Acceptable Use Policy of March 1, 2026, and this release read the Model Acceptable Use Policy of July 15, 2026. Nothing was changed."
            )
        );
        assert!(saved_models(&db_server).await.is_empty());

        // Accepted: loaded as any installed model.
        native_model::accept_terms(inkling(), &env, native_model::ACCEPTED_BY_COMMAND).unwrap().expect("a record");
        pick_native_model(inkling(), None, &tx, &db, &hands(&env)).await;
        assert_eq!(told(&mut rx).await, "inkling-2-mini is asked for (experimental): embrad loads it within seconds. Switch to it with /provider native when ready.");
        assert_eq!(saved_models(&db_server).await, ["inkling-2-mini"]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(inkling()))));
        // A model with its licence alone never meets the question.
        assert_eq!(native_model::terms_refusal(q27(), &env, "loaded"), None);
        assert_eq!(native_model::terms_question(q27(), &env), None);
    }

    /// The configuration is saved before the record that embrad follows is
    /// written. Where only the second fails, the model is asked for all the
    /// same, and the operator is told so and not that nothing was changed.
    #[tokio::test]
    async fn a_record_that_cannot_be_written_leaves_the_model_asked_for_and_says_so() {
        let (_root, env) = machine("record-lost");
        install(q27(), &env);
        // Nothing can be written where a directory stands.
        std::fs::create_dir_all(env.settings.join("in-the-way")).unwrap();
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        let (tx, mut rx) = mpsc::channel(16);
        load_and_say(q27(), None, None, &tx, &db, &hands(&env)).await;
        let said = told(&mut rx).await;
        assert!(said.starts_with("qwen3.8-27b is the model the configuration asks for now, and it was not loaded: the native model's settings could not be written to "), "{said}");
        assert!(said.ends_with(". The brain writes the record that embrad follows again at its next start.") && !said.contains("Nothing was changed"), "{said}");
        assert_eq!(saved_models(&db_server).await, ["qwen3.8-27b"]);
    }

    /// The model question (`/model`, `/provider --setup native`): a pick of
    /// a model that comes with a policy on its use is followed by the
    /// policy's notice and a question. The refusing answer is the first
    /// option, which Enter sends; it, an empty answer and a word of the
    /// operator's own end the flow with nothing changed. The accepting
    /// option's own words are recorded, and the pick goes on.
    #[tokio::test]
    async fn the_model_question_asks_for_a_models_terms_and_goes_on_only_when_they_are_accepted() {
        let (_root, env) = machine("terms-question");
        install(inkling(), &env);
        install(q27(), &env);
        let db_server = config_db("anthropic", "").await;
        let db = Arc::new(WardsonDbClient::from_url(&db_server.uri()));
        let pending = Arc::new(Mutex::new(None));
        let (tx, mut rx) = mpsc::channel(16);
        let oc = config_of("anthropic", serde_json::json!({})).openai_compat;
        let policy = inkling().use_policy.expect("it comes with a policy");

        for answer in ["I do not accept", "", "yes", "accept", "I accept"] {
            let (_, mut state) = native_model_selection(None, &oc, hands(&env));
            let outcome = handle_pending_openai_compat_step(&mut state, "inkling-2-mini", &tx, &db, &pending).await;
            assert!(matches!(outcome, SetupStepOutcome::Advance), "{answer:?}: the flow waits for the answer");
            let question = asked(&mut rx).await;
            assert_eq!(question.field_type, SetupFieldType::Selector as i32);
            assert_eq!(question.prompt, format!("{}\n\nDo you accept the Model Acceptable Use Policy for Inkling 2 Mini on this machine?", policy.notice));
            assert_eq!(question.options, ["I do not accept", "I accept the Model Acceptable Use Policy"], "the refusing answer first: Enter alone accepts nothing");
            assert_eq!(question.default_value, "", "no default");
            assert!(matches!(&state.step, OpenAiCompatSetupStep::AwaitingNativeTerms { model } if model == "inkling-2-mini"));

            let outcome = handle_pending_openai_compat_step(&mut state, answer, &tx, &db, &pending).await;
            assert!(matches!(outcome, SetupStepOutcome::Error), "{answer:?}: the flow ends");
            assert_eq!(
                told(&mut rx).await,
                "Not accepted: inkling-2-mini was neither installed nor loaded, and nothing was changed. /native terms inkling-2-mini shows its terms again.",
                "{answer:?}"
            );
            assert!(!contract::terms_settled(inkling(), &env.terms()), "{answer:?}");
            assert!(saved_models(&db_server).await.is_empty() && !env.settings.exists(), "{answer:?}");
        }

        // A command where the answer was awaited ends the flow, and says that nothing was accepted.
        let (_, mut state) = native_model_selection(None, &oc, hands(&env));
        assert!(matches!(handle_pending_openai_compat_step(&mut state, "inkling-2-mini", &tx, &db, &pending).await, SetupStepOutcome::Advance));
        asked(&mut rx).await;
        assert_eq!(
            setup_cancelled_words(&state.step),
            "The question about the terms of inkling-2-mini was left for a command: nothing was accepted, and nothing was changed."
        );
        assert_eq!(setup_cancelled_words(&OpenAiCompatSetupStep::AwaitingEndpoint), "OpenAI-compat setup cancelled.");

        // Accepted: recorded where it was given, and the pick goes on.
        let (_, mut state) = native_model_selection(None, &oc, hands(&env));
        assert!(matches!(handle_pending_openai_compat_step(&mut state, "inkling-2-mini", &tx, &db, &pending).await, SetupStepOutcome::Advance));
        asked(&mut rx).await;
        let outcome = handle_pending_openai_compat_step(&mut state, "I accept the Model Acceptable Use Policy", &tx, &db, &pending).await;
        assert!(matches!(outcome, SetupStepOutcome::Complete));
        assert_eq!(told(&mut rx).await, "Accepted on this machine and recorded, for inkling-2-mini.");
        assert_eq!(told(&mut rx).await, "inkling-2-mini is asked for (experimental): embrad loads it within seconds. Switch to it with /provider native when ready.");
        let contract::Terms::Accepted(accepted) = contract::terms_of(inkling(), &env.terms()) else { panic!("the acceptance was recorded") };
        assert_eq!((accepted.reviewed.as_str(), accepted.by.as_str()), ("July 15, 2026", "question"));
        assert_eq!(saved_models(&db_server).await, ["inkling-2-mini"]);
        assert_eq!(contract::read_settings(&env.settings), Ok(Some(Wanted::new(inkling()))));

        // Accepted once: the next pick of it is asked nothing.
        let (_, mut state) = native_model_selection(None, &oc, hands(&env));
        assert!(matches!(handle_pending_openai_compat_step(&mut state, "inkling-2-mini", &tx, &db, &pending).await, SetupStepOutcome::Complete));
        assert!(told(&mut rx).await.starts_with("inkling-2-mini is asked for"));
        // And a model with its licence alone never is.
        let (_, mut state) = native_model_selection(None, &oc, hands(&env));
        assert!(matches!(handle_pending_openai_compat_step(&mut state, "qwen3.8-27b", &tx, &db, &pending).await, SetupStepOutcome::Complete));
        assert!(told(&mut rx).await.starts_with("qwen3.8-27b is asked for"));
    }
}
