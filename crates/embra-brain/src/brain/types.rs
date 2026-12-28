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
    /// What the model was sent in this user message's place, where that is
    /// more than `content`: the operator's words with the turn's context
    /// (what was recalled for them, the events since the last turn, the
    /// note of a turn that was cut, the leader's line), a briefing's or a
    /// trigger's wrapper, or the block of a swarm turn. The model reads the
    /// turn as it was sent at every later turn
    /// (`media::replay::history_to_api`): a history the model is shown
    /// again as it was is one a model server resumes from its cache of the
    /// conversation, where one rewritten at its save is read again from
    /// the change. Every other reader (the consoles' replay, the session
    /// tools, the summaries, retrieval's topic) reads `content`.
    /// Serde-additive: absent where nothing was added, and on every turn
    /// saved before it, which reads as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<Sent>,
    /// An assistant turn that ran tools, as it was sent: every model call
    /// of the turn and every answer of its tools, in order, the last call's
    /// text at the end. The model reads the turn as these at every later
    /// turn (`media::replay::history_to_api`), which is what the turn's own
    /// requests carried: a turn saved as its joined text alone shows the
    /// model a report with no read behind it, and reads differently from
    /// the request a model server kept. Every other reader (the consoles'
    /// replay, the session tools, the summaries) reads `content`, which
    /// stays the turn's text. Serde-additive: absent on a turn that ran no
    /// tool, on one that did not run to its end, and on every turn saved
    /// before it, each of which reads as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<Step>>,
}

/// One message of a turn after the operator's, as the turn's next request
/// carried it (`sessions::steps`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// What the model wrote in one call.
    Model(ModelStep),
    /// What its tools answered: one answer a call, in the order they were
    /// sent.
    Tools(Vec<ToolAnswer>),
}

/// One model call of a turn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelStep {
    /// What the call reasoned, for a model that is sent the reasoning of
    /// earlier turns back (`openai_compat::keeps_reasoning`); absent for
    /// every other, and for a call that reasoned nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Its text and its tool calls, in the order it wrote them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

/// One block of a model call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Text(String),
    /// A tool call: the id the model's server gave it, the tool and the
    /// arguments. What a provider attached to the call for itself (a
    /// thinking block, a signature) is not kept: it is that provider's,
    /// for the turn it was made in.
    Call { id: String, name: String, args: serde_json::Value },
}

/// What a tool answered to one call, as the model was sent it: after the
/// stored secrets were taken out, with the mark of a failed call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAnswer {
    /// The call's id.
    pub id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

/// A user message as it was sent, around the turn's attached files: when
/// the turn is read back the files stand between the two parts, where they
/// stood, from their references and under the same budget as before
/// (`media::replay`). `media::replay::model_text` joins the
/// three, for the turn that is sent and for every later reading of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    /// What stood before the files: the note of a turn that was cut, the
    /// events since the last turn.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub before: String,
    /// What stood after them: the leader's line, the words with what was
    /// recalled for them, a wrapper, or a swarm turn's block.
    pub after: String,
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
    /// What the turn showed of a text file, at most
    /// `media::text::TEXT_INLINE_MAX` of it: a later reading of the turn
    /// shows the same, and reads no file. What stands at the path by then
    /// can be another file, or a link the model's tools or a repository put
    /// there. None for an image, for a document (its block holds none of its
    /// text), for a file a tool offered, and in a turn saved before the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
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
            sent: None,
            steps: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            attachments: None,
            reasoning: None,
            sent: None,
            steps: None,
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

    /// The turn's steps as they were sent; none for a turn that ran no
    /// tool. Each step carries its own reasoning, so the turn's joined
    /// reasoning is not kept a second time beside them.
    pub fn with_steps(mut self, steps: Option<Vec<Step>>) -> Self {
        if steps.is_some() {
            self.reasoning = None;
        }
        self.steps = steps;
        self
    }

    /// The message as it was sent; none where that was its `content` and
    /// nothing more, with no attachment, which the model then reads. A
    /// message with attachments keeps it, so its files read back named as
    /// they were sent (`media::replay::history_to_api`).
    pub fn with_sent(mut self, sent: Option<Sent>) -> Self {
        let words_alone = |sent: &Sent| sent.before.is_empty() && sent.after == self.content && self.attachments.is_none();
        self.sent = sent.filter(|sent| !words_alone(sent));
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

    /// A turn is saved with what it was sent where that was more than its
    /// words, and with nothing more where it was not: such a message keeps
    /// the shape it had before. The sent text reads back, an older release
    /// reads the message's words past it, and a turn saved before it reads
    /// with none.
    #[test]
    fn a_message_keeps_what_it_was_sent_only_where_that_was_more_than_its_words() {
        let words = Message::user("Map the archives.").with_sent(Some(Sent { before: String::new(), after: "Map the archives.".into() }));
        assert_eq!(serde_json::to_string(&words).unwrap(), r#"{"role":"user","content":"Map the archives."}"#, "nothing was added");
        let sent = Sent { before: "<events_since_last_turn>a reminder fired</events_since_last_turn>".into(), after: "<retrieved_context>…</retrieved_context>\n\nMap the archives.".into() };
        let more = Message::user("Map the archives.").with_sent(Some(sent.clone()));
        let json = serde_json::to_string(&more).unwrap();
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap().sent, Some(sent));
        let row = Message::user("[Swarm task 1.4 from atlas] Map it.").with_sent(Some(Sent { before: String::new(), after: "<swarm_work>…</swarm_work>".into() }));
        assert_eq!(serde_json::to_value(&row).unwrap()["sent"], serde_json::json!({"after": "<swarm_work>…</swarm_work>"}), "an empty part is left out");
        #[derive(serde::Deserialize)]
        struct Earlier {
            content: String,
        }
        assert_eq!(serde_json::from_str::<Earlier>(&json).unwrap().content, "Map the archives.", "a release before it reads the words");
        assert_eq!(serde_json::from_str::<Message>(r#"{"role":"user","content":"hi"}"#).unwrap().sent, None);
        let file = AttachmentRef { id: String::new(), name: "map.md".into(), media_type: "text/markdown".into(), width: 0, height: 0, bytes: 7, path: "/embra/workspace/map.md".into(), text: None };
        let with_a_file = Message::user_with_attachments("read it", vec![file]).with_sent(Some(Sent { before: String::new(), after: "read it".into() }));
        assert!(with_a_file.sent.is_some(), "a message with a file keeps it: its file reads back named as it was sent");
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
