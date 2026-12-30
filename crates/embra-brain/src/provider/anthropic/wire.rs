//! Anthropic-specific wire types.
//!
//! These shapes mirror the `/v1/messages` request and SSE streaming
//! response. They are private to the Anthropic provider — the loop
//! driver works exclusively with `crate::provider::ir` (neutral IR).

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// A structural content block on a native-tool-use conversation turn.
///
/// Thinking blocks carry the model's extended-thinking signature. Per
/// the Anthropic spec, thinking blocks (including their signatures)
/// MUST be re-sent verbatim in every follow-up request that carries
/// tool_result blocks — the API rejects altered or reordered thinking
/// sequences.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageBlock {
    /// Plain text. Used for user input and assistant prose.
    Text { text: String },
    /// Extended-thinking block. `thinking` is empty under
    /// `display: omitted`, but `signature` is always populated and
    /// must round-trip unchanged.
    Thinking {
        #[serde(default)]
        thinking: String,
        signature: String,
    },
    /// A thinking block whose text the provider withheld: `data` is its
    /// content, encrypted. It goes back verbatim and in its place like any
    /// other thinking block.
    RedactedThinking { data: String },
    /// Assistant-emitted tool invocation. `input` is structured JSON
    /// matching the tool's input_schema.
    ToolUse {
        id: String,
        name: String,
        input: JsonValue,
    },
    /// Tool-result block sent back on a user turn, correlated by id.
    /// `content` is the bare string for text-only results (the historical
    /// wire form, byte-identical) and a block array only when a media tool
    /// returned images.
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
    },
    /// Image block on a user turn (operator attachment) or inside a
    /// `tool_result` content array. Only the base64 source is modeled —
    /// embraOS never sends `url`/`file` sources.
    Image { source: ImageSource },
}

/// `tool_result.content`: string OR array of `text`/`image` blocks.
/// Untagged so the text form serializes as a plain JSON string.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<MessageBlock>),
}

impl ToolResultContent {
    /// The text portion regardless of form (images are dropped).
    pub fn text(&self) -> String {
        match self {
            ToolResultContent::Text(s) => s.clone(),
            ToolResultContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    MessageBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// In-flight conversation message in the Anthropic wire shape.
/// Used internally by the Anthropic provider; the loop driver consumes
/// `crate::provider::ir::ApiMessage` instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum AnthropicWireMessage {
    User { content: Vec<MessageBlock> },
    Assistant { content: Vec<MessageBlock> },
}

/// Reasons the model stopped producing tokens on a turn.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    Refusal,
    PauseTurn,
    /// Generation stopped because the conversation plus the reply no
    /// longer fits the model's context window.
    ModelContextWindowExceeded,
    /// A reason this build does not know. The reply is whole: the model
    /// said that it stopped. The word itself is the response's
    /// `stop_details.category`.
    #[serde(skip)]
    Other,
    /// No value of the wire: the stream closed with no `message_delta` to
    /// say why the model stopped, so the reply is whatever had arrived.
    /// The parser sets it at the end of such a stream.
    #[serde(skip)]
    StreamEnded,
}

/// Structured detail accompanying `stop_reason: "refusal"` in the final
/// `message_delta`. The API populates it ONLY on refusals; `category` can
/// be null (values seen: `cyber`, `bio`, `reasoning_extraction`,
/// `frontier_llm`) and `explanation` is not guaranteed — every read must
/// be Option-guarded. The wire `type` field (always `"refusal"`) is
/// deliberately not modeled.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct StopDetails {
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub explanation: Option<String>,
}

/// Fully assembled assistant response from a single API call.
#[derive(Debug, Clone, Deserialize)]
pub struct AssistantResponse {
    pub content: Vec<MessageBlock>,
    pub stop_reason: StopReason,
    /// Present only when `stop_reason` is `Refusal`.
    #[serde(default)]
    pub stop_details: Option<StopDetails>,
}

/// Internal-only event type used between the SSE parser and the
/// `LlmProvider` adapter. The neutral `crate::provider::StreamEvent`
/// is what callers see.
#[derive(Debug, Clone)]
pub enum AnthropicStreamEvent {
    /// Text token from `text_delta` — forwarded to the TUI for live UX.
    Token(String),
    /// Thinking-summary token from `thinking_delta` (only emitted when
    /// the request body sets `display: "summarized"`). Translated to the
    /// neutral `StreamEvent::ReasoningDelta` for live panel rendering;
    /// signatures (`signature_delta`) are NOT carried here — they ride
    /// on `BlockAccumulator::signature` and round-trip via
    /// `Block::ProviderOpaque`.
    ThinkingDelta(String),
    Error(String),
    /// One block finalized. No payload: the blocks arrive together in
    /// `Complete`. The event is still sent, because the send is where the
    /// parser learns that the receiver is gone (operator `/stop`).
    BlockComplete,
    /// Stream end with full typed response ready for IR conversion.
    Complete { response: AssistantResponse },
}
