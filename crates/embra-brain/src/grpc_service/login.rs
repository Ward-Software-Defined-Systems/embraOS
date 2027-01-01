//! The console login at a console: the first boot's question, the question
//! once a boot on a configured machine that has no record, `/login` and
//! `/lock`.
//!
//! The record and its writes are `crate::login`'s. Here is what a console
//! is asked and told. A question's state is the stream's own (`Flow`, a
//! field of `ServiceCtx`, and of the door before a session): two consoles
//! answer two questions, and an answer reads the record again first, so a
//! passphrase set at another console meanwhile is kept and said. A
//! passphrase is always a secret prompt's answer, never a command's
//! argument, and no reply shows it or its hash.
//!
//! The question on a configured machine holds nothing back: it follows the
//! first attach of a boot after the licence is settled, and the console is
//! free for anything else at once (a command ends the question).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use embra_boot::console_login::{DEFAULT_IDLE_MINUTES, Idle, Standing};
use embra_tools_core::login as passphrase;
use tokio::sync::mpsc;
use tonic::Status;

use embra_common::proto::brain::{
    ConversationRequest, ConversationResponse, SetupFieldType, SetupPrompt, SystemMessage, SystemMessageType, conversation_request, conversation_response,
};

use crate::login::{Checked, Login, idle_words, summary};

type Tx = mpsc::Sender<Result<ConversationResponse, Status>>;

/// The question: what a console passphrase is, before the choice.
pub(crate) const QUESTION: &str = "Console login: a passphrase that every console asks for (the display, a browser, the serial line), beside the URL's token. A console locks after 30 minutes without input, and /lock locks every console at once.";
/// The choice that sets one.
pub(crate) const SET_ONE: &str = "Set a passphrase";
/// The choice that turns the login off.
pub(crate) const NO_LOGIN: &str = "No login on this machine";
/// The choice that leaves it for the next boot (a configured machine's
/// question alone).
pub(crate) const LATER: &str = "Ask me at the next boot";
/// The new passphrase's prompt. No console sends an empty line, so the way
/// back is a word ([`BACK`]), too short to be a passphrase.
pub(crate) const NEW_PROMPT: &str = "The console passphrase: at least 8 characters, not beginning with /. The word back goes back.";
/// The answer to [`NEW_PROMPT`] that sets none.
const BACK: &str = "back";
/// The prompt that asks for it again.
pub(crate) const AGAIN_PROMPT: &str = "The same passphrase again:";
/// The current passphrase's prompt, before a change, a longer idle time or
/// turning it off.
pub(crate) const CURRENT_PROMPT: &str = "The current console passphrase:";

const DIFFER: &str = "The two passphrases differ: nothing was set. Type it again.";
const LEFT: &str = "The console login's question is closed: nothing was changed.";
const WRONG: &str = "That is not the console passphrase: nothing was changed. Type it again; a command ends the question.";
const KEPT: &str = "The console login was settled at another console meanwhile: it is kept, and nothing was changed here.";

/// Whether this boot's question on a configured machine was asked, at any
/// console: it is asked once a boot.
static ASKED_THIS_BOOT: AtomicBool = AtomicBool::new(false);

async fn say(tx: &Tx, content: String, kind: SystemMessageType) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: kind as i32 })),
        }))
        .await;
}

async fn prompt(tx: &Tx, field_type: SetupFieldType, prompt: &str, options: Vec<String>) {
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Setup(SetupPrompt {
                field_type: field_type as i32,
                prompt: prompt.to_string(),
                options,
                default_value: String::new(),
            })),
        }))
        .await;
}

async fn ask_choice(tx: &Tx, first_boot: bool) {
    let mut options = vec![SET_ONE.to_string(), NO_LOGIN.to_string()];
    if !first_boot {
        options.push(LATER.to_string());
    }
    prompt(tx, SetupFieldType::Selector, QUESTION, options).await;
}

async fn ask_secret(tx: &Tx, text: &str) {
    prompt(tx, SetupFieldType::Secret, text, Vec::new()).await;
}

/// Where a console's login question stands. No `Debug`: a step holds the
/// first of two passphrases until the second arrives.
#[derive(Default)]
enum Step {
    #[default]
    Idle,
    /// Set one, none on this machine, or (a configured machine's) later.
    Choice { first_boot: bool },
    /// A new passphrase, and what it is set over.
    New { first_boot: bool, over: Over },
    /// The same again.
    Again { first_boot: bool, over: Over, first: String },
    /// The current passphrase, before a change, a longer idle time or
    /// turning the login off.
    Current { then: Then },
}

/// How the login stood when a new passphrase was asked for.
#[derive(PartialEq)]
enum Over {
    /// Nothing was settled. What is settled by the time the passphrase is
    /// typed, "no login" too, is another console's answer, and is kept.
    Unset,
    /// No login on this machine, which `/login set` is there to change.
    Off,
    /// The passphrase that was typed first, by its record: its idle time
    /// stays, and another one that was set since is kept.
    Passphrase { idle: Idle, hash: Option<String> },
}

impl Over {
    /// The passphrase `standing` holds.
    fn the_one_that_stands(standing: &Standing) -> Over {
        let hash = if let Standing::Set { hash, .. } = standing { Some(hash.clone()) } else { None };
        Over::Passphrase { idle: standing.idle().unwrap_or(Idle::After(DEFAULT_IDLE_MINUTES)), hash }
    }

    /// Whether that one stands still.
    fn stands(&self, now: &Standing) -> bool {
        matches!((self, now), (Over::Passphrase { hash: Some(was), .. }, Standing::Set { hash, .. }) if was == hash)
    }
}

#[derive(Clone, Copy, Debug)]
enum Then {
    Change,
    Longer(Idle),
    Off,
}

/// The idle time of the passphrase that is set, and what the console is told.
async fn set_idle(login: &Login, idle: Idle, tx: &Tx) {
    match login.set_idle(idle) {
        Ok(()) => say(tx, format!("The consoles lock {}.", idle_words(idle)), SystemMessageType::Info).await,
        Err(why) => say(tx, format!("Not changed: {why}."), SystemMessageType::Error).await,
    }
}

/// One answer to the question that stands: what the console is told and
/// asked next, and where the question then stands (`Step::Idle` when it is
/// settled). An answer that would set a passphrase reads the record again
/// first: one settled at another console meanwhile is kept.
async fn answer(step: Step, text: &str, login: &Login, tx: &Tx) -> Step {
    match step {
        Step::Idle => Step::Idle,
        Step::Choice { first_boot } => {
            if login.standing() != Standing::Unset {
                say(tx, KEPT.to_string(), SystemMessageType::Info).await;
                return Step::Idle;
            }
            match text.trim() {
                SET_ONE => {
                    ask_secret(tx, NEW_PROMPT).await;
                    Step::New { first_boot, over: Over::Unset }
                }
                NO_LOGIN => {
                    match login.turn_off() {
                        Ok(()) => say(tx, "No console login on this machine: the consoles ask for the URL's token alone. /login set sets a passphrase.".to_string(), SystemMessageType::Info).await,
                        Err(why) => say(tx, format!("Nothing was set: {why}."), SystemMessageType::Error).await,
                    }
                    Step::Idle
                }
                LATER if !first_boot => {
                    say(tx, "Nothing was set: the question comes again at the next boot, and /login set sets a passphrase before then.".to_string(), SystemMessageType::Info).await;
                    Step::Idle
                }
                _ => {
                    ask_choice(tx, first_boot).await;
                    Step::Choice { first_boot }
                }
            }
        }
        Step::New { first_boot, over } => {
            if text.trim().is_empty() || text.trim().eq_ignore_ascii_case(BACK) {
                if over == Over::Unset && login.standing() == Standing::Unset {
                    ask_choice(tx, first_boot).await;
                    return Step::Choice { first_boot };
                }
                say(tx, "Nothing was changed.".to_string(), SystemMessageType::Info).await;
                return Step::Idle;
            }
            if let Some(why) = passphrase::refusal(text) {
                say(tx, format!("Not set: {why}."), SystemMessageType::Error).await;
                ask_secret(tx, NEW_PROMPT).await;
                return Step::New { first_boot, over };
            }
            ask_secret(tx, AGAIN_PROMPT).await;
            Step::Again { first_boot, over, first: text.to_string() }
        }
        Step::Again { first_boot, over, first } => {
            if passphrase::trimmed(text) != passphrase::trimmed(&first) {
                say(tx, DIFFER.to_string(), SystemMessageType::Error).await;
                ask_secret(tx, NEW_PROMPT).await;
                return Step::New { first_boot, over };
            }
            let was_off = over == Over::Off;
            match over {
                Over::Unset | Over::Off => {
                    let idle = Idle::After(DEFAULT_IDLE_MINUTES);
                    let as_it_was = |now: &Standing| match now {
                        Standing::Unset => true,
                        Standing::Off { .. } => was_off,
                        Standing::Set { .. } | Standing::Unreadable(_) => false,
                    };
                    match login.set_over(&first, |now| as_it_was(now).then_some(idle)).await {
                        Ok(false) => say(tx, KEPT.to_string(), SystemMessageType::Info).await,
                        Ok(true) => {
                            say(
                                tx,
                                format!(
                                    "The console passphrase is set. Every console asks for it now, and locks {}: /lock locks them at once, /lock after <minutes>|never changes the time, /login says how the login stands.",
                                    idle_words(idle)
                                ),
                                SystemMessageType::Info,
                            )
                            .await
                        }
                        Err(why) => say(tx, format!("Not set: {why}."), SystemMessageType::Error).await,
                    }
                }
                // The idle time is the one that stands by then. A login that
                // was turned off at another console in between stays off, and
                // a passphrase that was set there is kept; over a record that
                // does not read this one is written, as the current one was
                // right a moment ago.
                Over::Passphrase { idle, hash: was } => match login
                    .set_over(&first, |now| match now {
                        Standing::Off { .. } => None,
                        Standing::Set { hash, .. } if was.as_ref().is_some_and(|was| was != hash) => None,
                        now => Some(now.idle().unwrap_or(idle)),
                    })
                    .await
                {
                    Ok(true) => say(tx, "The console passphrase is changed: every console asks for the new one.".to_string(), SystemMessageType::Info).await,
                    Ok(false) => say(tx, KEPT.to_string(), SystemMessageType::Info).await,
                    Err(why) => say(tx, format!("Not changed: {why}."), SystemMessageType::Error).await,
                },
            }
            Step::Idle
        }
        Step::Current { then } => match current(text, login).await {
            // Right a moment ago: another console set one, or turned the login off, while the hash was made.
            (Checked::Right, over) if !over.stands(&login.standing()) => {
                say(tx, KEPT.to_string(), SystemMessageType::Info).await;
                Step::Idle
            }
            (Checked::Right, over) => match then {
                Then::Change => {
                    ask_secret(tx, NEW_PROMPT).await;
                    Step::New { first_boot: false, over }
                }
                Then::Longer(idle) => {
                    set_idle(login, idle, tx).await;
                    Step::Idle
                }
                Then::Off => {
                    match login.turn_off() {
                        Ok(()) => say(tx, "The console login is off: no console asks for a passphrase. /login set sets one again.".to_string(), SystemMessageType::Info).await,
                        Err(why) => say(tx, format!("Not turned off: {why}."), SystemMessageType::Error).await,
                    }
                    Step::Idle
                }
            },
            // Asked for again, as every refused secret is: the console masks
            // the answer to a question and nothing else, and a second try
            // without one would go to the model.
            (Checked::Wrong, _) => {
                say(tx, WRONG.to_string(), SystemMessageType::Error).await;
                ask_secret(tx, CURRENT_PROMPT).await;
                Step::Current { then }
            }
            (Checked::NoneSet, _) => {
                say(tx, format!("Nothing was changed: {}.", summary(&login.standing())), SystemMessageType::Info).await;
                Step::Idle
            }
        },
    }
}

/// Whether `text` is the passphrase, and the one it was held against. That one
/// is read first: what is set while the hash is made is another.
async fn current(text: &str, login: &Login) -> (Checked, Over) {
    let over = Over::the_one_that_stands(&login.standing());
    (login.check(text).await, over)
}

/// The first boot's question, after the licence and before the name, on
/// the wizard's own stream of answers. Nothing is asked where STATE is not
/// (a test of the production entry, a development stack), nor where a
/// record is there already (a wizard that started again, an instance
/// restored during the setup).
pub(crate) async fn first_boot(tx: &Tx, answers: &mut mpsc::Receiver<String>, login: &Login) -> anyhow::Result<()> {
    if !login.state_present() || login.standing() != Standing::Unset {
        return Ok(());
    }
    ask_choice(tx, true).await;
    let mut step = Step::Choice { first_boot: true };
    while !matches!(step, Step::Idle) {
        let text = answers.recv().await.ok_or_else(|| anyhow::anyhow!("setup channel closed during the console login step"))?;
        step = answer(step, &text, login, tx).await;
    }
    Ok(())
}

/// The console login on one console's stream.
pub(crate) struct Flow {
    login: Arc<Login>,
    step: tokio::sync::Mutex<Step>,
    /// Whether this boot's question was asked: the machine's one flag, a
    /// test's own.
    asked_this_boot: &'static AtomicBool,
}

impl Flow {
    /// The machine's.
    pub(crate) fn machine() -> Flow {
        Flow { login: Arc::new(Login::machine()), step: tokio::sync::Mutex::new(Step::Idle), asked_this_boot: &ASKED_THIS_BOOT }
    }

    /// A test's, with a boot of its own.
    #[cfg(test)]
    pub(crate) fn of(login: Login) -> Flow {
        Flow { login: Arc::new(login), step: tokio::sync::Mutex::new(Step::Idle), asked_this_boot: Box::leak(Box::new(AtomicBool::new(false))) }
    }

    /// A machine without STATE: nothing is asked, and the commands say how
    /// the login stands.
    #[cfg(test)]
    pub(crate) fn nowhere() -> Flow {
        Flow::of(Login::at("/nonexistent/embra-console-login", "/nonexistent/embra-console-lock"))
    }

    /// Ends the question that is open, where the console no longer shows it.
    pub(crate) async fn leave(&self, tx: &Tx) {
        if !matches!(std::mem::take(&mut *self.step.lock().await), Step::Idle) {
            say(tx, LEFT.to_string(), SystemMessageType::Info).await;
        }
    }

    /// Whether a question waits for its answer on this stream.
    pub(crate) async fn is_open(&self) -> bool {
        !matches!(*self.step.lock().await, Step::Idle)
    }

    /// A message while a question is open is its answer, and is taken here
    /// (`true`); a command ends the question first, since it is no answer.
    pub(crate) async fn take(&self, req: &ConversationRequest, tx: &Tx) -> bool {
        let mut step = self.step.lock().await;
        if matches!(*step, Step::Idle) {
            return false;
        }
        match &req.request_type {
            Some(conversation_request::RequestType::UserMessage(message)) => {
                let open = std::mem::take(&mut *step);
                *step = answer(open, &message.content, &self.login, tx).await;
                true
            }
            Some(conversation_request::RequestType::SlashCommand(_)) => {
                *step = Step::Idle;
                super::questions::say_ended(tx).await;
                say(tx, LEFT.to_string(), SystemMessageType::Info).await;
                false
            }
            _ => false,
        }
    }

    /// After a console's attach on a configured machine: the question, once
    /// a boot, where no record is and the licence is settled.
    pub(crate) async fn after_attach(&self, tx: &Tx, license_open: bool) {
        if license_open || !self.login.state_present() || self.login.standing() != Standing::Unset {
            return;
        }
        if self.asked_this_boot.swap(true, Ordering::Relaxed) {
            return;
        }
        let mut step = self.step.lock().await;
        if matches!(*step, Step::Idle) {
            ask_choice(tx, false).await;
            *step = Step::Choice { first_boot: false };
        }
    }

    /// `/login` and `/lock`, in a session and before one.
    pub(crate) async fn command(&self, command: &str, args: &str, tx: &Tx) {
        let standing = self.login.standing();
        let set = matches!(standing, Standing::Set { .. });
        let args = args.trim();
        match (command.trim(), args) {
            ("/login", "") => say(tx, format!("Console login: {}.", summary(&standing)), SystemMessageType::Info).await,
            ("/login", "set") => {
                if !self.login.state_present() {
                    say(tx, "Not set: this machine has no STATE to keep a passphrase on.".to_string(), SystemMessageType::Error).await;
                } else if set {
                    say(tx, "A console passphrase is set already: /login passphrase changes it.".to_string(), SystemMessageType::Info).await;
                } else if let Standing::Unreadable(_) = standing {
                    say(tx, format!("Not set: {}.", summary(&standing)), SystemMessageType::Error).await;
                } else {
                    ask_secret(tx, NEW_PROMPT).await;
                    let over = if standing == Standing::Unset { Over::Unset } else { Over::Off };
                    *self.step.lock().await = Step::New { first_boot: false, over };
                }
            }
            ("/login", "passphrase") | ("/login", "off") => {
                if !set {
                    say(tx, format!("Nothing to change: {}.", summary(&standing)), SystemMessageType::Info).await;
                } else {
                    ask_secret(tx, CURRENT_PROMPT).await;
                    let then = if args == "off" { Then::Off } else { Then::Change };
                    *self.step.lock().await = Step::Current { then };
                }
            }
            ("/lock", "") => {
                if !set {
                    say(tx, format!("Nothing to lock with: {}. /login set sets a passphrase.", summary(&standing)), SystemMessageType::Info).await;
                } else {
                    match self.login.lock() {
                        Ok(()) => say(tx, "Every console is locked: each asks for the console passphrase.".to_string(), SystemMessageType::Info).await,
                        Err(why) => say(tx, format!("Not locked: {why}."), SystemMessageType::Error).await,
                    }
                }
            }
            ("/lock", rest) if rest.starts_with("after") => {
                let value = rest.trim_start_matches("after").trim();
                let idle = match value {
                    "never" => Some(Idle::Never),
                    minutes => minutes.parse::<u32>().ok().filter(|m| *m > 0).map(Idle::After),
                };
                match (idle, standing.idle()) {
                    (None, _) => say(tx, "Usage: /lock after <minutes>|never. The minutes are a whole number, one or more.".to_string(), SystemMessageType::Error).await,
                    (Some(_), None) => say(tx, format!("Nothing to change: {}.", summary(&standing)), SystemMessageType::Info).await,
                    // Whoever finds an open console may close it sooner, and
                    // not keep it open for longer.
                    (Some(idle), Some(now)) if idle.longer_than(now) => {
                        ask_secret(tx, CURRENT_PROMPT).await;
                        *self.step.lock().await = Step::Current { then: Then::Longer(idle) };
                    }
                    (Some(idle), Some(_)) => set_idle(&self.login, idle, tx).await,
                }
            }
            ("/login", _) => say(tx, "Usage: /login [set|passphrase|off]. A passphrase is asked for, never typed after the command.".to_string(), SystemMessageType::Error).await,
            _ => say(tx, "Usage: /lock, or /lock after <minutes>|never.".to_string(), SystemMessageType::Error).await,
        }
    }
}

#[cfg(test)]
mod tests;
