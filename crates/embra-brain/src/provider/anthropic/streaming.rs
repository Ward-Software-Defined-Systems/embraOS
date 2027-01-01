//! Anthropic SSE stream parser.
//!
//! Accumulates per-block state across `content_block_start`,
//! `content_block_delta`, and `content_block_stop` events to
//! reconstruct structured [`MessageBlock`]s. At `message_stop`, emits
//! a [`AnthropicStreamEvent::Complete`] carrying the full typed
//! [`AssistantResponse`].
//!
//! This module is internal to the Anthropic provider. The provider's
//! `stream_turn` translates these wire events into the neutral
//! [`crate::provider::StreamEvent`].

use anyhow::Result;
use futures::Stream;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

use super::wire::{AnthropicStreamEvent, AssistantResponse, MessageBlock, StopDetails, StopReason};
use crate::provider::sse::{LineBuffer, Next, next_chunk};

#[derive(Debug)]
enum BlockKind {
    Text,
    Thinking,
    RedactedThinking,
    ToolUse,
    /// Any `content_block` type we don't explicitly handle. Finalized
    /// as Text with whatever body arrived so we never drop silently.
    Unknown,
}

#[derive(Debug)]
struct BlockAccumulator {
    kind: BlockKind,
    text: String,
    thinking: String,
    signature: Option<String>,
    /// A redacted thinking block's content, whole in its start event.
    data: String,
    id: Option<String>,
    name: Option<String>,
    /// Partial JSON for tool_use input. Assembled across
    /// `input_json_delta` events and parsed on block_stop.
    input_json: String,
}

impl BlockAccumulator {
    fn new(kind: BlockKind) -> Self {
        Self {
            kind,
            text: String::new(),
            thinking: String::new(),
            signature: None,
            data: String::new(),
            id: None,
            name: None,
            input_json: String::new(),
        }
    }

    fn finalize(self) -> MessageBlock {
        match self.kind {
            BlockKind::Text | BlockKind::Unknown => MessageBlock::Text { text: self.text },
            BlockKind::Thinking => MessageBlock::Thinking {
                thinking: self.thinking,
                // A thinking block without a signature would be
                // rejected by the API on the follow-up request. We
                // preserve whatever we got; if it's empty the
                // downstream request will fail and produce a clear
                // error.
                signature: self.signature.unwrap_or_default(),
            },
            BlockKind::RedactedThinking => MessageBlock::RedactedThinking { data: self.data },
            BlockKind::ToolUse => {
                let input = if self.input_json.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_str(&self.input_json).unwrap_or(serde_json::json!({}))
                };
                MessageBlock::ToolUse {
                    id: self.id.unwrap_or_default(),
                    name: self.name.unwrap_or_default(),
                    input,
                }
            }
        }
    }

    /// Rehydrate an accumulator from an already-finalized block so we
    /// can re-emit it as part of the final `Complete` event without
    /// cloning the finalization logic.
    fn from_finalized(block: MessageBlock) -> Self {
        let mut acc = Self::new(BlockKind::Text);
        match block {
            MessageBlock::Text { text } => {
                acc.kind = BlockKind::Text;
                acc.text = text;
            }
            MessageBlock::Thinking { thinking, signature } => {
                acc.kind = BlockKind::Thinking;
                acc.thinking = thinking;
                acc.signature = Some(signature);
            }
            MessageBlock::RedactedThinking { data } => {
                acc.kind = BlockKind::RedactedThinking;
                acc.data = data;
            }
            MessageBlock::ToolUse { id, name, input } => {
                acc.kind = BlockKind::ToolUse;
                acc.id = Some(id);
                acc.name = Some(name);
                acc.input_json = serde_json::to_string(&input).unwrap_or_default();
            }
            MessageBlock::ToolResult { .. } | MessageBlock::Image { .. } => {
                // Tool results and images are client-originated; they
                // should never appear in an assistant stream. Fall back
                // to Text.
                acc.kind = BlockKind::Text;
            }
        }
        acc
    }
}

/// Who is told what the request's input came to, as soon as the stream says
/// it (`message_start`, before the first block).
pub type InputNoted = Box<dyn Fn(InputUsage) + Send + Sync>;

/// The input of one model call in the three parts Anthropic's `usage` names,
/// each apart from the others. A part it does not name is `None`, which is
/// not a count of zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputUsage {
    /// `input_tokens`: what was neither read from a cache nor written to one.
    pub uncached: u64,
    /// `cache_read_input_tokens`: the part a cache served.
    pub cached: Option<u64>,
    /// `cache_creation_input_tokens`: the part written to the cache.
    pub cache_write: Option<u64>,
}

impl InputUsage {
    /// `None` for a usage that names no `input_tokens`, as a
    /// `message_delta`'s need not.
    pub fn from_json(usage: &serde_json::Value) -> Option<Self> {
        let count = |name: &str| usage.get(name).and_then(serde_json::Value::as_u64);
        Some(Self {
            uncached: count("input_tokens")?,
            cached: count("cache_read_input_tokens"),
            cache_write: count("cache_creation_input_tokens"),
        })
    }

    /// The whole input ("total_input_tokens = cache_read_input_tokens +
    /// cache_creation_input_tokens + input_tokens", Anthropic's
    /// prompt-caching guide, read 2026-12-25).
    pub fn total(&self) -> u64 {
        self.uncached + self.cached.unwrap_or(0) + self.cache_write.unwrap_or(0)
    }
}

pub async fn process_sse_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<AnthropicStreamEvent>,
    noted: InputNoted,
) -> Result<()> {
    pump_noting(response.bytes_stream(), tx, Some(noted)).await
}

/// The parser, over any stream of byte chunks: the response body in
/// production, a list of byte vectors in the tests. The tests run this
/// function; there is no second copy of it for them to drift from.
#[cfg(test)]
async fn pump<S, B, E>(stream: S, tx: mpsc::Sender<AnthropicStreamEvent>) -> Result<()>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: Into<anyhow::Error>,
{
    pump_noting(stream, tx, None).await
}

/// [`pump`] with whoever is told the request's size, when the caller has
/// one. The one loop: `pump` is this without anybody to tell.
async fn pump_noting<S, B, E>(mut stream: S, tx: mpsc::Sender<AnthropicStreamEvent>, noted: Option<InputNoted>) -> Result<()>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: Into<anyhow::Error>,
{
    let mut lines = LineBuffer::default();
    let mut blocks: BTreeMap<usize, BlockAccumulator> = BTreeMap::new();
    let mut stop_reason: Option<StopReason> = None;
    let mut stop_details: Option<StopDetails> = None;

    loop {
        let chunk = match next_chunk(&mut stream, &tx).await {
            Next::Chunk(chunk) => chunk.map_err(Into::into)?,
            Next::Ended => break,
            Next::Unheard => {
                // Nobody is listening (the turn dropped the stream: an
                // operator's stop). Returning drops the response, which
                // closes the connection and stops the server's reply.
                tracing::debug!(target: "provider::anthropic::streaming", "receiver dropped; the parser ends");
                return Ok(());
            }
        };
        lines.push(chunk.as_ref())?;

        while let Some(line) = lines.next_line() {
            if line.is_empty() || line.starts_with(':') {
                continue;
            }

            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            if data == "[DONE]" {
                emit_complete(&tx, &mut blocks, stop_reason, stop_details).await;
                return Ok(());
            }

            let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            let event_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
            // An error ends the call, by the type the API gives it or by an
            // `error` at the frame's top without one, as what stands in front
            // of the API may write it. Passed over, it left a reply that read
            // as cut for no reason. Behind the model's reason to stop a
            // frame without the type is not the reply's any more.
            let error = crate::provider::sse::in_stream_error(&event).filter(|_| event_type == "error" || stop_reason.is_none());
            if event_type == "error" || error.is_some() {
                let msg = error.unwrap_or_else(|| "Unknown stream error".to_string());
                // The one kind of send whose result is not read: the
                // pump returns on the next line, receiver or no receiver.
                let _ = tx.send(AnthropicStreamEvent::Error(msg)).await;
                return Ok(());
            }

            match event_type {
                "content_block_start" => {
                    let index = event
                        .get("index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    if let Some(cb) = event.get("content_block") {
                        let btype = cb.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                        let kind = match btype {
                            "text" => BlockKind::Text,
                            "thinking" => BlockKind::Thinking,
                            "redacted_thinking" => BlockKind::RedactedThinking,
                            "tool_use" => BlockKind::ToolUse,
                            _ => BlockKind::Unknown,
                        };
                        let mut acc = BlockAccumulator::new(kind);
                        acc.id = cb
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        acc.name = cb
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        // Thinking blocks may carry the signature on
                        // the initial block or via signature_delta —
                        // capture both paths.
                        if let Some(sig) = cb.get("signature").and_then(|v| v.as_str()) {
                            acc.signature = Some(sig.to_string());
                        }
                        if let Some(data) = cb.get("data").and_then(|v| v.as_str()) {
                            acc.data = data.to_string();
                        }
                        // Initial tool_use input may arrive inline as
                        // `{}`; only seed when non-empty so the delta
                        // accumulator path doesn't have to undo it.
                        if let Some(input) = cb.get("input")
                            && let Ok(s) = serde_json::to_string(input)
                            && s != "{}"
                        {
                            acc.input_json = s;
                        }
                        blocks.insert(index, acc);
                    }
                }
                "content_block_delta" => {
                    let index = event
                        .get("index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    let Some(delta) = event.get("delta") else {
                        continue;
                    };
                    let delta_type = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let Some(acc) = blocks.get_mut(&index) else {
                        continue;
                    };
                    match delta_type {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(|v| v.as_str()) {
                                acc.text.push_str(t);
                                // Receiver dropped = consumer aborted the
                                // turn (operator /stop): exit so `stream`
                                // (and the connection) drop. Load-bearing
                                // — never downgrade to fire-and-forget.
                                if tx.send(AnthropicStreamEvent::Token(t.to_string())).await.is_err() {
                                    return Ok(());
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(|v| v.as_str()) {
                                acc.thinking.push_str(t);
                                if tx
                                    .send(AnthropicStreamEvent::ThinkingDelta(t.to_string()))
                                    .await
                                    .is_err()
                                {
                                    return Ok(());
                                }
                            }
                        }
                        "signature_delta" => {
                            if let Some(s) = delta.get("signature").and_then(|v| v.as_str()) {
                                match acc.signature.as_mut() {
                                    Some(existing) => existing.push_str(s),
                                    None => acc.signature = Some(s.to_string()),
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(s) = delta.get("partial_json").and_then(|v| v.as_str()) {
                                acc.input_json.push_str(s);
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    let index = event
                        .get("index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    if let Some(acc) = blocks.remove(&index) {
                        let block = acc.finalize();
                        // A /stop checkpoint: the event has no payload,
                        // the send is what notices a dropped receiver.
                        if tx.send(AnthropicStreamEvent::BlockComplete).await.is_err() {
                            return Ok(());
                        }
                        // Reinsert the finalized block so the final
                        // Complete event carries every block in order.
                        blocks.insert(index, BlockAccumulator::from_finalized(block));
                    }
                }
                // What the request came to is said first, before any
                // block: told at once, so a turn that is stopped or cut
                // later has been counted all the same.
                "message_start" => {
                    if let (Some(input), Some(noted)) = (event.get("message").and_then(|message| message.get("usage")).and_then(InputUsage::from_json), noted.as_ref()) {
                        noted(input);
                    }
                }
                "message_delta" => {
                    // Its usage is cumulative, and names the input again
                    // only where that moved.
                    if let (Some(input), Some(noted)) = (event.get("usage").and_then(InputUsage::from_json), noted.as_ref()) {
                        noted(input);
                    }
                    if let Some(delta) = event.get("delta") {
                        if let Some(sr) = delta.get("stop_reason").and_then(|v| v.as_str()) {
                            let known = parse_stop_reason(sr);
                            if known == StopReason::Other {
                                tracing::warn!(target: "streaming", reason = ?crate::provider::ir::reason_shown(sr), "the model stopped for a reason this build does not know");
                                stop_details = Some(StopDetails { category: crate::provider::ir::reason_shown(sr), explanation: None });
                            }
                            stop_reason = Some(known);
                        }
                        if let Some(sd) = parse_stop_details(delta) {
                            stop_details = Some(sd);
                        }
                    }
                }
                "message_stop" => {
                    emit_complete(&tx, &mut blocks, stop_reason, stop_details).await;
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    // The body ended without `message_stop`. With a `message_delta` before
    // it the model's reason to stop is known and the reply is whole; with
    // none the reply is cut (`emit_complete`).
    emit_complete(&tx, &mut blocks, stop_reason, stop_details).await;
    Ok(())
}

async fn emit_complete(
    tx: &mpsc::Sender<AnthropicStreamEvent>,
    blocks: &mut BTreeMap<usize, BlockAccumulator>,
    stop_reason: Option<StopReason>,
    stop_details: Option<StopDetails>,
) {
    let content: Vec<MessageBlock> = std::mem::take(blocks)
        .into_values()
        .map(|acc| acc.finalize())
        .collect();
    let effective_stop = stop_reason.unwrap_or_else(|| {
        // No `message_delta`: the stream ended without the pair that
        // closes a message (a connection that a proxy closed cleanly, a
        // truncated response). The reply is not known to be whole, and
        // was read as a finished turn until this said otherwise: the turn
        // loop takes `StreamEnded` as a cut turn.
        tracing::warn!(
            target: "streaming",
            "stream closed without message_delta: the reply is cut short"
        );
        StopReason::StreamEnded
    });
    let response = AssistantResponse {
        content,
        stop_reason: effective_stop,
        stop_details,
    };
    // The last send of the stream; nothing follows that a dropped receiver
    // would have to stop.
    let _ = tx
        .send(AnthropicStreamEvent::Complete { response })
        .await;
}

/// The model's reason to stop. One this build does not know is a reason all
/// the same, and no stream that was cut: that is the lack of one.
fn parse_stop_reason(s: &str) -> StopReason {
    match s {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "tool_use" => StopReason::ToolUse,
        "refusal" => StopReason::Refusal,
        "pause_turn" => StopReason::PauseTurn,
        "model_context_window_exceeded" => StopReason::ModelContextWindowExceeded,
        _ => StopReason::Other,
    }
}

/// Extract `stop_details` from a `message_delta`'s `delta` object. The
/// API includes it only alongside `stop_reason: "refusal"`; absent,
/// null, or malformed → `None`.
fn parse_stop_details(delta: &serde_json::Value) -> Option<StopDetails> {
    delta
        .get("stop_details")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn sse_body(events: &[&str]) -> Vec<u8> {
        let mut body = String::new();
        for e in events {
            body.push_str("data: ");
            body.push_str(e);
            body.push_str("\n\n");
        }
        body.into_bytes()
    }

    /// The events as one SSE body, arriving in one chunk.
    async fn run_stream(events: &[&str]) -> Vec<AnthropicStreamEvent> {
        run_chunks(vec![sse_body(events)]).await
    }

    /// Run the parser over the chunks and collect what it emits.
    async fn run_chunks(chunks: Vec<Vec<u8>>) -> Vec<AnthropicStreamEvent> {
        let (tx, mut rx) = mpsc::channel(128);
        let stream = futures::stream::iter(
            chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
        );
        let parser = tokio::spawn(pump(stream, tx));
        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            out.push(ev);
        }
        parser.await.expect("parser task").expect("parser result");
        out
    }

    /// The size of a request is told as the stream says it, at its start:
    /// `message_start`'s usage, the part a cache served, the part it took
    /// and the rest, each by itself, with Anthropic's sum of the three. A
    /// part the usage does not name is told as not named, never as zero. A
    /// `message_delta` that names the input again tells it again; one that
    /// names the output alone tells nothing, and a start without a usage
    /// tells nothing either. The reply is the same whoever is told.
    #[tokio::test]
    async fn the_size_of_a_request_is_told_from_the_streams_usage_with_its_cached_parts() {
        use std::sync::{Arc, Mutex};
        async fn told_by(events: &[&str]) -> (Vec<InputUsage>, Vec<AnthropicStreamEvent>) {
            let told = Arc::new(Mutex::new(Vec::new()));
            let sink = told.clone();
            let noted: InputNoted = Box::new(move |input| sink.lock().unwrap().push(input));
            let (tx, mut rx) = mpsc::channel(128);
            let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(sse_body(events))]);
            pump_noting(stream, tx, Some(noted)).await.expect("the parser");
            let mut out = Vec::new();
            while let Some(ev) = rx.recv().await {
                out.push(ev);
            }
            let told = told.lock().unwrap().clone();
            (told, out)
        }
        /// The parts as told, with their sum.
        fn parts(told: &[InputUsage]) -> Vec<(u64, Option<u64>, Option<u64>, u64)> {
            told.iter().map(|input| (input.uncached, input.cached, input.cache_write, input.total())).collect()
        }
        let start = r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5-6","usage":{"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":41000,"output_tokens":1}}}"#;
        let text = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi."}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
        ];
        let end = [r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#, r#"{"type":"message_stop"}"#];
        let events: Vec<&str> = [start].into_iter().chain(text).chain(end).collect();
        let (told, out) = told_by(&events).await;
        assert_eq!(parts(&told), [(12, Some(41_000), Some(300), 41_312)], "the cached parts and the rest, once");
        assert_eq!(tokens(&out), ["Hi."]);
        assert!(complete(&out).is_some());

        // A write to the cache that lives an hour is named a second time, by its lifetime, in an
        // object of its own (Anthropic's `cache_creation`): the sum is of the three counts alone.
        let by_lifetime = r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":41000,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":300},"output_tokens":1}}}"#;
        let events: Vec<&str> = [by_lifetime].into_iter().chain(text).chain(end).collect();
        assert_eq!(parts(&told_by(&events).await.0), [(12, Some(41_000), Some(300), 41_312)]);

        // The cache's first write, and a request it did not serve: nothing read is a count.
        let written = r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_creation_input_tokens":41300,"cache_read_input_tokens":0,"output_tokens":1}}}"#;
        let events: Vec<&str> = [written].into_iter().chain(text).chain(end).collect();
        assert_eq!(parts(&told_by(&events).await.0), [(12, Some(0), Some(41_300), 41_312)]);

        // No cache named: the input alone, and the two parts are not named.
        let plain = r#"{"type":"message_start","message":{"usage":{"input_tokens":2095,"output_tokens":1}}}"#;
        let events: Vec<&str> = [plain].into_iter().chain(text).chain(end).collect();
        assert_eq!(parts(&told_by(&events).await.0), [(2095, None, None, 2095)]);

        // A `message_delta` whose usage names the input again is the later word.
        let again = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":20,"cache_read_input_tokens":41500,"output_tokens":9}}"#;
        let events: Vec<&str> = [start].into_iter().chain(text).chain([again, r#"{"type":"message_stop"}"#]).collect();
        assert_eq!(parts(&told_by(&events).await.0), [(12, Some(41_000), Some(300), 41_312), (20, Some(41_500), None, 41_520)]);

        // A start that names no usage, or one of another shape: nothing is told, and the reply is whole.
        for bare in [r#"{"type":"message_start","message":{"id":"msg_1"}}"#, r#"{"type":"message_start","message":{"usage":{"input_tokens":"many"}}}"#, r#"{"type":"message_start"}"#] {
            let events: Vec<&str> = [bare].into_iter().chain(text).chain(end).collect();
            let (told, out) = told_by(&events).await;
            assert!(told.is_empty(), "{bare}: {told:?}");
            assert_eq!(tokens(&out), ["Hi."], "{bare}");
        }
        // The parser of the tests about the reply tells nobody, and reads the same reply.
        assert_eq!(tokens(&run_stream(&events).await), ["Hi."]);
    }

    fn tokens(out: &[AnthropicStreamEvent]) -> Vec<&str> {
        out.iter()
            .filter_map(|e| match e {
                AnthropicStreamEvent::Token(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    fn complete(out: &[AnthropicStreamEvent]) -> Option<AssistantResponse> {
        out.iter().find_map(|e| match e {
            AnthropicStreamEvent::Complete { response } => Some(response.clone()),
            _ => None,
        })
    }

    #[tokio::test]
    async fn text_only_stream_produces_text_block() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" world"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let tokens: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                AnthropicStreamEvent::Token(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(tokens, vec!["Hello", " world"]);

        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.stop_reason, StopReason::EndTurn);
        assert_eq!(complete.content.len(), 1);
        match &complete.content[0] {
            MessageBlock::Text { text } => assert_eq!(text, "Hello world"),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn thinking_delta_emits_thinking_delta_wire_event() {
        // Verify the parser emits an `AnthropicStreamEvent::ThinkingDelta`
        // for every `thinking_delta` SSE event in order — these become
        // `StreamEvent::ReasoningDelta` for the live expression panel.
        // Signature-deltas must NOT emit a wire event (they ride only on
        // `BlockAccumulator::signature` for IR round-trip).
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"First thought."}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" More."}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-abc"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let deltas: Vec<&str> = out
            .iter()
            .filter_map(|e| match e {
                AnthropicStreamEvent::ThinkingDelta(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            deltas,
            vec!["First thought.", " More."],
            "expected one ThinkingDelta per thinking_delta event"
        );
        // No ThinkingDelta events leak from signature_delta.
        assert!(
            !out.iter().any(|e| matches!(
                e,
                AnthropicStreamEvent::ThinkingDelta(s) if s.contains("sig")
            )),
            "signatures must not be emitted as ThinkingDelta wire events"
        );
    }

    /// Every thinking block of a step goes back as it came and in its
    /// place, one whose text the provider withheld (`redacted_thinking`,
    /// whole in its `content_block_start`) and one whose text is empty
    /// among them: Anthropic wants all of a turn's back while its tools
    /// run, and refuses a run with one left out.
    #[tokio::test]
    async fn every_thinking_block_goes_back_in_its_place_a_redacted_one_too() {
        use crate::provider::anthropic::conv::{ir_blocks_to_wire, wire_blocks_to_ir};
        let block = |index: u32, block: serde_json::Value| serde_json::json!({"type": "content_block_start", "index": index, "content_block": block}).to_string();
        let delta = |index: u32, delta: serde_json::Value| serde_json::json!({"type": "content_block_delta", "index": index, "delta": delta}).to_string();
        let stop = |index: u32| serde_json::json!({"type": "content_block_stop", "index": index}).to_string();
        let events = [
            block(0, serde_json::json!({"type": "thinking", "thinking": "", "signature": ""})),
            // What the API sends while Opus 5.6 thinks: events with no text, then the summary.
            delta(0, serde_json::json!({"type": "thinking_delta", "thinking": ""})),
            delta(0, serde_json::json!({"type": "thinking_delta", "thinking": ""})),
            delta(0, serde_json::json!({"type": "thinking_delta", "thinking": "The clock is wanted."})),
            delta(0, serde_json::json!({"type": "signature_delta", "signature": "sig-one"})),
            stop(0),
            block(1, serde_json::json!({"type": "redacted_thinking", "data": "withheld-by-the-provider"})),
            stop(1),
            block(2, serde_json::json!({"type": "thinking", "thinking": "", "signature": ""})),
            delta(2, serde_json::json!({"type": "signature_delta", "signature": "sig-two"})),
            stop(2),
            block(3, serde_json::json!({"type": "tool_use", "id": "toolu_1", "name": "time", "input": {}})),
            stop(3),
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}).to_string(),
            serde_json::json!({"type": "message_stop"}).to_string(),
        ];
        let events: Vec<&str> = events.iter().map(String::as_str).collect();
        let out = run_stream(&events).await;
        let response = complete(&out).expect("the step");
        // Into the turn and out again, as the request with the tool's result carries it.
        let sent = serde_json::to_value(ir_blocks_to_wire(&wire_blocks_to_ir(response.content.clone()))).unwrap();
        assert_eq!(
            sent,
            serde_json::json!([
                {"type": "thinking", "thinking": "The clock is wanted.", "signature": "sig-one"},
                {"type": "redacted_thinking", "data": "withheld-by-the-provider"},
                {"type": "thinking", "thinking": "", "signature": "sig-two"},
                {"type": "tool_use", "id": "toolu_1", "name": "time", "input": {}},
            ])
        );
    }

    #[tokio::test]
    async fn thinking_block_preserves_signature() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me reason..."}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-abc"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"-xyz"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.content.len(), 1);
        match &complete.content[0] {
            MessageBlock::Thinking { thinking, signature } => {
                assert_eq!(thinking, "Let me reason...");
                assert_eq!(signature, "sig-abc-xyz");
            }
            other => panic!("expected Thinking, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tool_use_block_assembles_input_json() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"recall","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":":\"alerts\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.stop_reason, StopReason::ToolUse);
        assert_eq!(complete.content.len(), 1);
        match &complete.content[0] {
            MessageBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "toolu_1");
                assert_eq!(name, "recall");
                assert_eq!(input["query"], "alerts");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }


    /// A tool call cut off mid-arguments (max_tokens) or with no arguments
    /// at all finalizes as `{}`, so the tool's own required-field check
    /// refuses the call instead of a side-effectful tool running on a
    /// corrupted input (#56; the OpenAI-compat parser has the same rule).
    #[tokio::test]
    async fn a_truncated_or_empty_tool_input_finalizes_as_an_empty_object() {
        let truncated = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"file_delete","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\""}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let empty = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_2","name":"file_delete","input":{}}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        for events in [&truncated[..], &empty[..]] {
            let out = run_stream(events).await;
            let complete = out
                .iter()
                .find_map(|e| match e {
                    AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                    _ => None,
                })
                .expect("Complete event");
            match &complete.content[0] {
                MessageBlock::ToolUse { input, .. } => {
                    assert_eq!(input, &serde_json::json!({}), "{events:?}");
                }
                other => panic!("expected ToolUse, got {other:?}"),
            }
        }
    }
    #[tokio::test]
    async fn multiple_blocks_preserve_order() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"I'll check."}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"time"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.content.len(), 3);
        assert!(matches!(complete.content[0], MessageBlock::Thinking { .. }));
        assert!(matches!(complete.content[1], MessageBlock::Text { .. }));
        assert!(matches!(complete.content[2], MessageBlock::ToolUse { .. }));
    }

    /// A reason this build does not know ends a whole reply: it is no cut
    /// one, which `/continue` would send again, and the turn says the word.
    #[tokio::test]
    async fn a_stop_reason_of_a_later_api_ends_a_whole_reply_and_is_named() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"All of it."}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"something_new"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let response = complete(&run_stream(&events).await).expect("Complete event");
        assert_eq!((response.stop_reason, response.stop_details.and_then(|d| d.category).as_deref()), (StopReason::Other, Some("something_new")));
        use crate::provider::ir::{EarlyStopReason, TurnOutcome};
        assert_eq!(super::super::conv::stop_reason_to_outcome(StopReason::Other), TurnOutcome::EarlyStop(EarlyStopReason::Other));
        assert!(serde_json::from_str::<StopReason>("\"other\"").is_err(), "no value of the wire names it");
    }

    /// The reply that met the end of the model's context window has a reason
    /// of its own: it once ended a turn as if it were whole.
    #[tokio::test]
    async fn context_window_stop_reason_is_not_folded_into_end_turn() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.stop_reason, StopReason::ModelContextWindowExceeded);
        assert!(complete.stop_details.is_none());
    }

    #[tokio::test]
    async fn refusal_message_delta_carries_stop_details() {
        // A pre-output refusal: HTTP 200, no content blocks, final
        // message_delta carries stop_reason + stop_details.
        let events = [
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":"Request declined by safety classifier."}}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.stop_reason, StopReason::Refusal);
        assert!(complete.content.is_empty());
        let details = complete.stop_details.expect("stop_details parsed");
        assert_eq!(details.category.as_deref(), Some("cyber"));
        assert_eq!(
            details.explanation.as_deref(),
            Some("Request declined by safety classifier.")
        );
    }

    #[tokio::test]
    async fn refusal_stop_details_with_null_category_and_missing_explanation_parses() {
        // category is nullable and explanation is not guaranteed —
        // both must parse without erroring (guarded reads downstream).
        let events = [
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":null}}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.stop_reason, StopReason::Refusal);
        let details = complete.stop_details.expect("stop_details parsed");
        assert_eq!(details.category, None);
        assert_eq!(details.explanation, None);

        // And a plain non-refusal delta leaves stop_details None.
        let events = [
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        let complete = out
            .iter()
            .find_map(|e| match e {
                AnthropicStreamEvent::Complete { response } => Some(response.clone()),
                _ => None,
            })
            .expect("Complete event");
        assert_eq!(complete.stop_details, None);
    }

    // What follows had no test while the tests ran a copy of the parser:
    // the copy had none of these paths.

    #[tokio::test]
    async fn tool_input_given_whole_at_block_start_is_kept() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"recall","input":{"query":"alerts"}}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let response = complete(&run_stream(&events).await).expect("Complete event");
        match &response.content[0] {
            MessageBlock::ToolUse { input, .. } => assert_eq!(input["query"], "alerts"),
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn error_event_is_reported_and_ends_the_stream() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}"#,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" never read"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let out = run_stream(&events).await;
        assert_eq!(tokens(&out), ["partial"]);
        assert!(
            matches!(out.last(), Some(AnthropicStreamEvent::Error(m)) if m == "Overloaded"),
            "the error is the last event: {out:?}"
        );
        // No Complete: a turn that ended in an error is not a finished turn.
        assert!(complete(&out).is_none());
        // One without the type is an error as well: what stands between this machine and the API may write it so.
        for (bare, said) in [(r#"{"error":{"message":"upstream closed"}}"#, "upstream closed"), (r#"{"error":"no route"}"#, "no route"), (r#"{"type":"error"}"#, "Unknown stream error")] {
            let out = run_stream(&[events[0], events[1], bare, events[4]]).await;
            assert!(matches!(out.last(), Some(AnthropicStreamEvent::Error(m)) if m == said), "{bare}: {out:?}");
        }
        // A field of that name that says nothing is none.
        let out = run_stream(&[r#"{"type":"ping","error":null}"#, events[0], events[1], r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#, events[4]]).await;
        assert!(complete(&out).is_some(), "{out:?}");
        // And one behind the model's own end takes nothing of the reply away.
        let out = run_stream(&[events[0], events[1], r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#, r#"{"error":{"message":"upstream closed"}}"#, events[4]]).await;
        assert!(complete(&out).is_some(), "{out:?}");
    }

    /// A body that just ends, with no `message_delta` to say why the model
    /// stopped, was read as a finished turn. It is a stream that ended: the
    /// text that arrived, and a stop reason the wire never sends.
    #[tokio::test]
    async fn done_sentinel_and_a_bare_end_of_stream_both_complete() {
        let text = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ];
        // The body just ends: no message_delta, no message_stop.
        let response = complete(&run_stream(&text).await).expect("Complete event");
        assert_eq!(response.stop_reason, StopReason::StreamEnded);
        assert!(matches!(&response.content[0], MessageBlock::Text { text } if text == "hi"));
        assert!(serde_json::from_str::<StopReason>("\"stream_ended\"").is_err(), "no value of the wire names it");

        // With the model's reason to stop before the end, the reply is
        // whole though `message_stop` never came.
        let mut told = text.to_vec();
        told.push(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#);
        let response = complete(&run_stream(&told).await).expect("Complete event");
        assert_eq!(response.stop_reason, StopReason::EndTurn);

        let mut body = sse_body(&text);
        body.extend_from_slice(b"data: [DONE]\n\n");
        body.extend_from_slice(&sse_body(&[
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" after"}}"#,
        ]));
        let out = run_chunks(vec![body]).await;
        assert_eq!(tokens(&out), ["hi"]);
        assert!(complete(&out).is_some());
    }

    #[tokio::test]
    async fn framing_noise_is_skipped() {
        // Comments, `event:` lines, CRLF line ends, a frame that is not
        // JSON, a delta for a block that never started.
        let body = concat!(
            ": ping\r\n",
            "event: content_block_start\r\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            "\r\n\r\n",
            "data: not json\n\n",
            r#"data: {"type":"content_block_delta","index":7,"delta":{"type":"text_delta","text":"stray"}}"#,
            "\n\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"kept"}}"#,
            "\r\n\r\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );
        let out = run_chunks(vec![body.as_bytes().to_vec()]).await;
        assert_eq!(tokens(&out), ["kept"]);
        let response = complete(&out).expect("Complete event");
        assert!(matches!(&response.content[0], MessageBlock::Text { text } if text == "kept"));
    }

    #[tokio::test]
    async fn a_line_is_read_whole_wherever_the_chunks_were_cut() {
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"file_write","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"notes.md\","}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"content\":\"plain text\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let body = sse_body(&events);
        let whole = complete(&run_chunks(vec![body.clone()]).await).expect("Complete event");
        // No `PartialEq` on the wire types; their `Debug` form says it all.
        let want = format!("{whole:?}");
        for cut in 1..body.len() {
            let out = run_chunks(vec![body[..cut].to_vec(), body[cut..].to_vec()]).await;
            let got = complete(&out).expect("Complete event");
            assert_eq!(format!("{got:?}"), want, "cut at byte {cut}");
        }
        match &whole.content[0] {
            MessageBlock::ToolUse { input, .. } => {
                assert_eq!(input["path"], "notes.md");
                assert_eq!(input["content"], "plain text");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    /// The network cuts where it cuts, and that can be inside a character.
    /// Both halves are bytes of the same line and have to be decoded
    /// together: decoded chunk by chunk, each half becomes U+FFFD - in
    /// the text the operator reads, and in what a tool call writes.
    #[tokio::test]
    async fn a_character_cut_in_two_by_the_network_stays_whole() {
        // 2, 3 and 4 bytes a character.
        let said = "caf\u{e9} \u{2014} \u{6f22}\u{5b57} \u{1f600}";
        let args = serde_json::json!({"path": "notes.md", "content": said}).to_string();
        let events = [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#.to_string(),
            serde_json::json!({"type":"content_block_delta","index":0,
                "delta":{"type":"thinking_delta","thinking": said}}).to_string(),
            r#"{"type":"content_block_stop","index":0}"#.to_string(),
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#.to_string(),
            serde_json::json!({"type":"content_block_delta","index":1,
                "delta":{"type":"text_delta","text": said}}).to_string(),
            r#"{"type":"content_block_stop","index":1}"#.to_string(),
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"file_write","input":{}}}"#.to_string(),
            serde_json::json!({"type":"content_block_delta","index":2,
                "delta":{"type":"input_json_delta","partial_json": args}}).to_string(),
            r#"{"type":"content_block_stop","index":2}"#.to_string(),
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#.to_string(),
            r#"{"type":"message_stop"}"#.to_string(),
        ];
        let events: Vec<&str> = events.iter().map(String::as_str).collect();
        let body = sse_body(&events);
        assert!(body.len() > body.iter().filter(|b| b.is_ascii()).count(), "raw UTF-8 on the wire");

        for cut in 1..body.len() {
            let out = run_chunks(vec![body[..cut].to_vec(), body[cut..].to_vec()]).await;
            assert_eq!(tokens(&out), [said], "text, cut at byte {cut}");
            let response = complete(&out).expect("Complete event");
            match &response.content[..] {
                [
                    MessageBlock::Thinking { thinking, .. },
                    MessageBlock::Text { text },
                    MessageBlock::ToolUse { input, .. },
                ] => {
                    assert_eq!(thinking, said, "thinking, cut at byte {cut}");
                    assert_eq!(text, said, "text block, cut at byte {cut}");
                    assert_eq!(input["content"], said, "tool input, cut at byte {cut}");
                    assert_eq!(input["path"], "notes.md", "cut at byte {cut}");
                }
                other => panic!("cut at byte {cut}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_last_line_without_its_newline_is_not_processed() {
        let mut body = sse_body(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"whole"}}"#,
        ]);
        body.extend_from_slice(
            br#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" cut off"}}"#,
        );
        let out = run_chunks(vec![body]).await;
        assert_eq!(tokens(&out), ["whole"]);
        assert!(complete(&out).is_some());
    }

    /// The `/stop` contract. The consumer drops the stream; the next send
    /// fails; the parser returns, and with it goes the response body —
    /// the connection. It must not read on.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_parser_at_its_next_send() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let first = sse_body(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"one"}}"#,
        ]);
        let more = sse_body(&[
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"two"}}"#,
        ]);
        for checkpoint in ["text", "thinking", "block end"] {
            let first = match checkpoint {
                "text" => first.clone(),
                "thinking" => sse_body(&[
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}"#,
                ]),
                _ => sse_body(&[
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"time"}}"#,
                    r#"{"type":"content_block_stop","index":0}"#,
                ]),
            };
            let read = Arc::new(AtomicUsize::new(0));
            let counter = read.clone();
            let chunks = vec![first, more.clone(), more.clone(), more.clone()];
            // The receiver goes while the first chunk is being read, after
            // the parser asked whether anybody listens: the failed send is
            // what ends it here.
            let (tx, rx) = mpsc::channel(8);
            let listener = std::sync::Mutex::new(Some(rx));
            let stream = futures::stream::iter(
                chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
            )
            .inspect(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(listener.lock().unwrap().take());
            });
            pump(stream, tx).await.expect("a dropped receiver is not an error");
            assert_eq!(read.load(Ordering::SeqCst), 1, "read on after {checkpoint}");
        }
    }

    /// The parser sends nothing while a tool call's input arrives: a send
    /// that fails never came, and the reply was read to its end after the
    /// operator's stop. With nobody listening the parser reads nothing.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_parser_though_nothing_is_sent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let input = sse_body(&[
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
        ]);
        let read = Arc::new(AtomicUsize::new(0));
        let counter = read.clone();
        let chunks = vec![input; 4];
        let stream = futures::stream::iter(
            chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
        )
        .inspect(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (tx, rx) = mpsc::channel(8);
        drop(rx);
        pump(stream, tx).await.expect("a dropped receiver is not an error");
        assert_eq!(read.load(Ordering::SeqCst), 0, "read on through a tool call's input");
    }

    /// The receiver goes while the parser waits on a silent stream, and the
    /// parser ends: under the paused clock the deadline is reached at once
    /// if it does not.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_receiver_ends_the_parser_while_the_stream_is_silent() {
        let silent = futures::stream::pending::<std::result::Result<Vec<u8>, std::convert::Infallible>>();
        let (tx, rx) = mpsc::channel(8);
        let parser = tokio::spawn(pump(silent, tx));
        tokio::task::yield_now().await;
        assert!(!parser.is_finished(), "the parser waits on a silent stream while somebody listens");
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(3600), parser)
            .await
            .expect("the parser ends once nobody listens")
            .expect("no panic")
            .expect("a dropped receiver is not an error");
    }

    #[tokio::test]
    async fn a_transport_error_is_returned_to_the_caller() {
        let first = sse_body(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"one"}}"#,
        ]);
        let stream = futures::stream::iter(vec![
            Ok(first),
            Err(std::io::Error::other("connection reset")),
        ]);
        let (tx, mut rx) = mpsc::channel(8);
        let err = pump(stream, tx).await.expect_err("the read error");
        assert!(err.to_string().contains("connection reset"));
        // What arrived before it was delivered; nothing is made up after
        // it. The caller turns the error into the Error event.
        assert!(matches!(rx.recv().await, Some(AnthropicStreamEvent::Token(t)) if t == "one"));
        assert!(rx.recv().await.is_none());
    }
}
