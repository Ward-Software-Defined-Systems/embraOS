use serde::{Deserialize, Serialize};

/// Legacy on-disk message shape — `SessionHistory` wraps `Vec<Message>`.
/// Used by sessions persistence and the gRPC conversation save path.
/// In-flight conversation now flows through `crate::provider::ir::ApiMessage`
/// (neutral) and `provider/anthropic/wire.rs::AnthropicWireMessage` (wire).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// Images on this turn, by reference into the MEDIA store. Serde-
    /// additive (`None` = absent on the wire, so pre-media history docs
    /// serialize byte-identically; `CURRENT_SESSION_FORMAT` stays 2 — this
    /// is an optional field, not typed-block persistence). User turns:
    /// operator attachments, replayed inline to the model under the
    /// replay ceiling (`media::replay`). Assistant turns: images the
    /// turn's tools produced/viewed — display + transcript only (the APIs
    /// reject image blocks on assistant turns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<AttachmentRef>>,
    /// What the model reasoned in the turn before it wrote `content`, on an
    /// assistant turn led by a model whose chat template writes the
    /// reasoning of earlier turns into its prompt
    /// (`openai_compat::keeps_reasoning`: a native model by its family, a
    /// model of Ollama or LM Studio by its name):
    /// each model call's reasoning, a blank line between two, as the turn's
    /// text is joined. Serde-additive: absent for every other turn, which
    /// serializes as before. It goes back to such a model in front of the
    /// answer (`media::replay::put_back_reasoning`) and to no other; no
    /// console and no session tool shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

/// Persisted pointer to one attachment. An image: `id` names it in the
/// MEDIA store and `bytes` is the stored (normalized) size, which the
/// replay budget uses without touching disk. A text file (`media_type`
/// outside `image/`): `id` is empty, the dimensions are zero and `path`
/// is the handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub id: String,
    pub name: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub path: String,
}

impl AttachmentRef {
    /// An image ref, as opposed to a text file's.
    pub fn is_image(&self) -> bool {
        self.media_type.starts_with("image/")
    }
}

impl Message {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            attachments: None,
            reasoning: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            attachments: None,
            reasoning: None,
        }
    }

    pub fn user_with_attachments(content: impl Into<String>, refs: Vec<AttachmentRef>) -> Self {
        let mut m = Self::user(content);
        m.attachments = if refs.is_empty() { None } else { Some(refs) };
        m
    }

    pub fn assistant_with_attachments(content: impl Into<String>, refs: Vec<AttachmentRef>) -> Self {
        let mut m = Self::assistant(content);
        m.attachments = if refs.is_empty() { None } else { Some(refs) };
        m
    }

    pub fn attachment_refs(&self) -> &[AttachmentRef] {
        self.attachments.as_deref().unwrap_or(&[])
    }

    /// The turn's reasoning beside its answer; none when there was none.
    pub fn with_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.reasoning = reasoning.filter(|r| !r.trim().is_empty());
        self
    }
}

#[cfg(test)]
mod attachment_serde_tests {
    use super::*;

    #[test]
    fn message_without_attachments_serializes_byte_identically() {
        // The pre-media on-disk shape: exactly two keys, no `attachments`.
        let m = Message::user("hi");
        assert_eq!(serde_json::to_string(&m).unwrap(), r#"{"role":"user","content":"hi"}"#);
        let m = Message::user_with_attachments("hi", vec![]);
        assert_eq!(serde_json::to_string(&m).unwrap(), r#"{"role":"user","content":"hi"}"#);
    }

    #[test]
    fn legacy_history_doc_without_attachments_deserializes() {
        let m: Message = serde_json::from_str(r#"{"role":"assistant","content":"ok"}"#).unwrap();
        assert!(m.attachments.is_none());
        assert!(m.attachment_refs().is_empty());
        let m: Message = serde_json::from_str(
            r#"{"role":"user","content":"","attachments":[{"id":"att-20260820T153012Z-1a2b3c4d","name":"a.png","media_type":"image/png","width":2,"height":2,"bytes":70,"path":"/embra/workspace/MEDIA/att-20260820T153012Z-1a2b3c4d.png"}]}"#,
        )
        .unwrap();
        assert_eq!(m.attachment_refs().len(), 1);
        assert_eq!(m.attachment_refs()[0].name, "a.png");
    }

    #[test]
    fn a_turn_without_reasoning_is_stored_as_before_and_one_with_it_carries_it() {
        // No key for a turn that kept none: every history document written
        // before the field, and every turn of another provider, is the same
        // bytes.
        let plain = Message::assistant("ok").with_reasoning(None);
        assert_eq!(serde_json::to_string(&plain).unwrap(), r#"{"role":"assistant","content":"ok"}"#);
        let blank = Message::assistant("ok").with_reasoning(Some("  \n".into()));
        assert_eq!(serde_json::to_string(&blank).unwrap(), r#"{"role":"assistant","content":"ok"}"#);
        let kept = Message::assistant("391").with_reasoning(Some("17 times 23 is 391.".into()));
        assert_eq!(serde_json::to_string(&kept).unwrap(), r#"{"role":"assistant","content":"391","reasoning":"17 times 23 is 391."}"#);
        let back: Message = serde_json::from_str(r#"{"role":"assistant","content":"391","reasoning":"17 times 23 is 391."}"#).unwrap();
        assert_eq!(back.reasoning.as_deref(), Some("17 times 23 is 391."));
        let old: Message = serde_json::from_str(r#"{"role":"assistant","content":"ok"}"#).unwrap();
        assert!(old.reasoning.is_none());
    }
}
