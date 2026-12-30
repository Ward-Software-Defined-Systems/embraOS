//! The questions a console is asked: a provider's setup steps
//! (`/provider --setup`, the model step of `/model`), a restore's
//! confirmation (`/backup restore`), a session's deletion that waits for
//! its reason (`/sessions delete`).
//!
//! A question is its console's. Each stream of the service has slots of its
//! own ([`Slots`]): only that console was shown the question, so only its
//! next message answers it and only its next command sets it aside; another
//! console's message is a message, and its command sets nothing aside here.
//! The slots go with the stream: a console that left took its questions
//! with it.
//!
//! The service keeps every stream's slots on a list it holds weakly
//! ([`Asked`]), for what concerns every console: the swarm's turns wait
//! while any console is being asked, and a move of the session, which takes
//! every console, ends every deletion that waits (its turn would run in the
//! session the consoles moved to).

use std::sync::{Arc, Mutex as StdMutex, Weak};

use tokio::sync::Mutex;

use super::attach::PendingSessionDelete;
use super::mirror::MirrorBus;
use super::provider_setup::{KeySetupStep, OpenAiCompatSetupState};
use super::update::PendingBackupRestore;
use embra_common::proto::brain::{ConversationRequest, ConversationResponse, SetupEnded, SetupPrompt, SystemMessage, SystemMessageType, conversation_request, conversation_response};

type Slot<T> = Arc<Mutex<Option<T>>>;
type Tx = tokio::sync::mpsc::Sender<Result<ConversationResponse, tonic::Status>>;

/// Tells the console that the question it was asked last is over without
/// its answer: it takes away what it shows of it, the mask of a secret
/// among it. Said where a command ends the flow that asked, before the
/// command's own words.
pub(super) async fn say_ended(tx: &Tx) {
    let _ = tx.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::SetupEnded(SetupEnded {})) })).await;
}

/// The question a console was sent last and has not answered, noted as the
/// frames leave for it ([`Self::note`]). A console shows one question. The
/// stages before a session ask one at a time, and a command typed there can
/// ask another over it, which takes its options and its mask away: that one
/// over, the stage's is asked again (`SetupCommands::take`).
#[derive(Clone, Default)]
pub(crate) struct LastAsked(Arc<StdMutex<Option<SetupPrompt>>>);

impl LastAsked {
    fn held(&self) -> std::sync::MutexGuard<'_, Option<SetupPrompt>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn note(&self, frame: &Result<ConversationResponse, tonic::Status>) {
        if let Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::Setup(prompt)) }) = frame {
            *self.held() = Some(prompt.clone());
        }
    }

    pub(super) fn standing(&self) -> Option<SetupPrompt> {
        self.held().clone()
    }

    pub(super) fn answered(&self) {
        *self.held() = None;
    }
}

/// A command as the brain says it back where it is not run: its name, if it
/// has the form of one. A client can send a token there, by itself (one that
/// begins with a slash) or as one word with the command.
pub(crate) fn said_back(command: &str) -> &str {
    embra_tools_core::command_word(embra_tools_core::split_command(command.trim()).0).unwrap_or("that command")
}

/// What a console is told of a secret that no question waited for.
pub(crate) const SECRET_NOT_SENT: &str = "That was typed for a question that is over (a key, a token or a passphrase): it was not sent to the model, and nothing was stored. The command that asked for it asks again: /provider --setup <name>, /login set.";

/// Whether a request is what an operator typed under a mask
/// (`UserMessage.secret_answer`).
pub(crate) fn is_a_secret(req: &ConversationRequest) -> bool {
    matches!(&req.request_type, Some(conversation_request::RequestType::UserMessage(m)) if m.secret_answer)
}

/// Refuses it, where nothing asked for one: no model is sent it, whatever
/// the console still showed.
pub(crate) async fn refuse_a_secret(tx: &Tx) {
    let line = SystemMessage { content: SECRET_NOT_SENT.to_string(), msg_type: SystemMessageType::Warning as i32 };
    let _ = tx.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::System(line)) })).await;
}

/// One stream's questions, each at most once.
#[derive(Clone, Default)]
pub(super) struct Slots {
    pub(super) key_setup: Slot<KeySetupStep>,
    pub(super) openai_compat_setup: Slot<OpenAiCompatSetupState>,
    pub(super) backup_restore: Slot<PendingBackupRestore>,
    pub(super) session_delete: Slot<PendingSessionDelete>,
}

/// A stream's slots as the list holds them: gone once the stream is.
struct Held {
    key_setup: Weak<Mutex<Option<KeySetupStep>>>,
    openai_compat_setup: Weak<Mutex<Option<OpenAiCompatSetupState>>>,
    backup_restore: Weak<Mutex<Option<PendingBackupRestore>>>,
    session_delete: Weak<Mutex<Option<PendingSessionDelete>>>,
}

impl Held {
    fn of(slots: &Slots) -> Self {
        Held {
            key_setup: Arc::downgrade(&slots.key_setup),
            openai_compat_setup: Arc::downgrade(&slots.openai_compat_setup),
            backup_restore: Arc::downgrade(&slots.backup_restore),
            session_delete: Arc::downgrade(&slots.session_delete),
        }
    }

    /// The slots, while their stream holds any of them.
    fn slots(&self) -> Option<Slots> {
        Some(Slots {
            key_setup: self.key_setup.upgrade()?,
            openai_compat_setup: self.openai_compat_setup.upgrade()?,
            backup_restore: self.backup_restore.upgrade()?,
            session_delete: self.session_delete.upgrade()?,
        })
    }
}

/// The slots of every console's stream: the service's one list.
#[derive(Clone, Default)]
pub(crate) struct Asked(Arc<StdMutex<Vec<Held>>>);

impl Asked {
    /// A new stream's slots, on the list for as long as the stream holds
    /// them.
    pub(super) fn slots(&self) -> Slots {
        let slots = Slots::default();
        self.enlist(&slots);
        slots
    }

    /// Puts slots a stream holds on the list (a test's own stream).
    pub(super) fn enlist(&self, slots: &Slots) {
        let mut held = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        held.retain(|one| one.key_setup.strong_count() > 0);
        held.push(Held::of(slots));
    }

    /// Every stream's slots that are still held.
    fn live(&self) -> Vec<Slots> {
        let mut held = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        held.retain(|one| one.key_setup.strong_count() > 0);
        held.iter().filter_map(Held::slots).collect()
    }

    /// What a console is being asked now, as the reason a turn the brain
    /// would start by itself waits: none while no console is asked
    /// anything.
    pub(super) async fn waiting(&self) -> Option<&'static str> {
        for slots in self.live() {
            if slots.key_setup.lock().await.is_some() || slots.openai_compat_setup.lock().await.is_some() {
                return Some("a provider setup is waiting for your answer");
            }
            if slots.session_delete.lock().await.is_some() {
                return Some("a session delete is waiting for your answer");
            }
            if slots.backup_restore.lock().await.is_some() {
                return Some("a backup restore is waiting for your answer");
            }
        }
        None
    }

    /// Whether a console is being asked a question now.
    pub(super) async fn any(&self) -> bool {
        self.waiting().await.is_some()
    }

    /// Ends every deletion that waits, at whichever console: the consoles
    /// moved to another session, together, and a deletion's turn would run
    /// there. Each one ended is said to every console, `because` after its
    /// name; the move is published first, so that no console's replay of
    /// the session it moved to takes the line away.
    pub(super) async fn end_the_deletions(&self, bus: &MirrorBus, because: &str) {
        for slots in self.live() {
            let ended = slots.session_delete.lock().await.take();
            if let Some(flow) = ended {
                bus.notice(SystemMessageType::Info, format!("Session delete flow for '{}' cancelled: {because}", flow.name));
            }
        }
    }
}

/// Why the deletions that waited ended, for a move of the consoles into
/// `session` (into none for `None`).
pub(super) fn moved_to(session: Option<&str>) -> String {
    match session {
        Some(session) => format!("the consoles moved to session '{session}'."),
        None => "the consoles are in no session now.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc_service::attach::DeleteFlowPhase;
    use crate::provider::ProviderKind;

    fn deletion(name: &str) -> PendingSessionDelete {
        PendingSessionDelete { name: name.to_string(), phase: DeleteFlowPhase::AwaitingReason }
    }

    fn endpoint_step() -> OpenAiCompatSetupState {
        OpenAiCompatSetupState {
            preset: crate::provider::openai_compat::OpenAiCompatPreset::Ollama,
            current_endpoint: None,
            current_bearer: None,
            current_model: None,
            step: super::super::provider_setup::OpenAiCompatSetupStep::AwaitingEndpoint,
            model_only: false,
            gateway: None,
            native: None,
        }
    }

    /// A console is being asked while one of its stream's slots holds a
    /// question, and no longer once the stream is gone: a console that left
    /// took its questions with it.
    #[tokio::test]
    async fn a_console_is_asked_while_its_stream_holds_a_question_and_not_after_it_left() {
        let asked = Asked::default();
        let (one, other) = (asked.slots(), asked.slots());
        assert!(!asked.any().await);
        for set in [0, 1, 2, 3] {
            match set {
                0 => *other.key_setup.lock().await = Some(KeySetupStep::Key(ProviderKind::Gemini)),
                1 => *other.openai_compat_setup.lock().await = Some(endpoint_step()),
                2 => *other.backup_restore.lock().await = Some(PendingBackupRestore { name: "nightly".to_string() }),
                _ => *other.session_delete.lock().await = Some(deletion("notes")),
            }
            assert!(asked.any().await, "question {set}");
            *other.key_setup.lock().await = None;
            *other.openai_compat_setup.lock().await = None;
            *other.backup_restore.lock().await = None;
            *other.session_delete.lock().await = None;
            assert!(!asked.any().await);
        }
        *other.key_setup.lock().await = Some(KeySetupStep::Key(ProviderKind::Gemini));
        drop(other);
        assert!(!asked.any().await, "the console that was asked left");
        assert_eq!(asked.0.lock().unwrap().len(), 1, "and its stream is off the list");
        drop(one);
        let _third = asked.slots();
        assert_eq!(asked.0.lock().unwrap().len(), 1, "a stream that is gone is taken off at the next one's start");
    }

    /// A move of the consoles ends the deletion that waits at every console,
    /// and says each, after the name, why; no other question ends.
    #[tokio::test]
    async fn a_move_ends_every_consoles_deletion_and_says_each() {
        let asked = Asked::default();
        let (one, other, quiet) = (asked.slots(), asked.slots(), asked.slots());
        *one.session_delete.lock().await = Some(deletion("notes"));
        *other.session_delete.lock().await = Some(deletion("drafts"));
        *quiet.backup_restore.lock().await = Some(PendingBackupRestore { name: "nightly".to_string() });
        let bus = MirrorBus::new();
        let mut told = bus.subscribe();
        asked.end_the_deletions(&bus, &moved_to(Some("research"))).await;
        let mut lines = Vec::new();
        while let Ok(event) = told.try_recv() {
            if let super::super::mirror::BusEvent::Notice { kind, text } = event {
                assert_eq!(kind, SystemMessageType::Info);
                lines.push(text);
            }
        }
        assert_eq!(
            lines,
            [
                "Session delete flow for 'notes' cancelled: the consoles moved to session 'research'.",
                "Session delete flow for 'drafts' cancelled: the consoles moved to session 'research'."
            ]
        );
        assert!(one.session_delete.lock().await.is_none() && other.session_delete.lock().await.is_none());
        assert!(quiet.backup_restore.lock().await.is_some(), "a restore's confirmation is no session's");
        assert_eq!(moved_to(None), "the consoles are in no session now.");
    }
}
