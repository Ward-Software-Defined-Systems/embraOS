mod phases;
mod soul;

pub use phases::*;
pub use soul::*;

use serde::{Deserialize, Serialize};

use crate::brain::Message;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LearningPhase {
    UserConfiguration,
    IdentityFormation,
    SoulDefinition,
    InitialToolset,
    Confirmation,
    Complete,
}

/// Where the seal stands with the operator. embraOS asks them itself: that the
/// model calls the phase complete is the model's word, and what it wrote last
/// can be a change they turned down. `words` is what they type to seal what
/// they were shown ([`words_that_seal`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Agreement {
    /// They were not asked about the soul as it stands, or gave another answer.
    #[default]
    None,
    /// They are asked about this soul.
    Asked { soul: serde_json::Value, words: String },
    /// They typed the words.
    Given { soul: serde_json::Value, words: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningState {
    pub phase: LearningPhase,
    pub user_profile: Option<serde_json::Value>,
    pub identity: Option<serde_json::Value>,
    pub soul: Option<serde_json::Value>,
    pub tools_config: Option<serde_json::Value>,
    pub conversation_history: Vec<Message>,
    /// Where the current phase's own messages begin in the conversation.
    pub phase_began: usize,
    /// The model called the phase complete, and it stays open: what it reads
    /// of that in front of the operator's next message ([`NoDocument::note`],
    /// [`NOT_AGREED`]).
    pub stays_open: Option<String>,
    /// What the operator said to the seal.
    pub agreement: Agreement,
    /// They were asked about a soul of this conversation. From then on it waits
    /// for the next console as it stands (`learning_loop::Unanswered`).
    pub asked: bool,
    /// The last answer was cut for what was said in the phase, and its notice
    /// offered to begin it anew: `/provider` does so behind it, and behind no
    /// other.
    pub begins_anew: bool,
    /// They went back to the identity from the question before the seal
    /// ([`reopen_the_identity`]). `identity` is the one that stands, until
    /// this phase ends with another.
    pub reopened: bool,
    /// The soul they went back from: the next one has every part that it had.
    pub soul_before: Option<serde_json::Value>,
    /// When this console handed its soul to the database: what tells its
    /// seal from another console's (`seal_soul`).
    pub made_at: Option<String>,
}

impl LearningState {
    pub fn new() -> Self {
        Self {
            phase: LearningPhase::UserConfiguration,
            user_profile: None,
            identity: None,
            soul: None,
            tools_config: None,
            conversation_history: Vec::new(),
            phase_began: 0,
            stays_open: None,
            agreement: Agreement::None,
            asked: false,
            begins_anew: false,
            reopened: false,
            soul_before: None,
            made_at: None,
        }
    }

    /// The current phase begins, with what it opens on: only what the model
    /// writes from here on is the phase's.
    pub fn begin_phase(&mut self, kickoff: &str) {
        self.phase_began = self.conversation_history.len();
        self.stays_open = None;
        self.agreement = Agreement::None;
        self.conversation_history.push(Message::user(kickoff));
    }

    /// The operator typed the words that seal what they were shown.
    pub fn agreed(&mut self) {
        if let Agreement::Asked { soul, words } = std::mem::take(&mut self.agreement) {
            self.agreement = Agreement::Given { soul, words };
        }
    }

    /// They wrote something else: the phase goes on, and the model is told.
    pub fn not_agreed(&mut self) {
        self.agreement = Agreement::None;
        self.stays_open = Some(NOT_AGREED.to_string());
    }

    /// The operator's message joins the conversation, behind the note of why
    /// the phase is open still.
    pub fn operator_says(&mut self, text: &str) {
        let message = self.stays_open.take().map_or_else(|| text.to_string(), |note| format!("{note}\n\n{text}"));
        self.conversation_history.push(Message::user(message));
    }
}
