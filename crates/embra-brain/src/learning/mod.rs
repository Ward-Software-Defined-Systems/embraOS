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
    /// The model called the phase complete without its document
    /// ([`NoDocument`]) and is told so in front of the operator's next
    /// message.
    pub document_missing: bool,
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
            document_missing: false,
            made_at: None,
        }
    }

    /// The current phase begins, with what it opens on: only what the model
    /// writes from here on is the phase's.
    pub fn begin_phase(&mut self, kickoff: &str) {
        self.phase_began = self.conversation_history.len();
        self.document_missing = false;
        self.conversation_history.push(Message::user(kickoff));
    }

    /// The operator's message joins the conversation, behind the note of a
    /// document that is still missing.
    pub fn operator_says(&mut self, text: &str) {
        let message = if std::mem::take(&mut self.document_missing) { format!("{DOCUMENT_MISSING_NOTE}\n\n{text}") } else { text.to_string() };
        self.conversation_history.push(Message::user(message));
    }
}
