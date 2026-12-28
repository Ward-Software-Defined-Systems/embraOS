//! The Responses API's event stream (`stream: true`).
//!
//! Each event is one `data:` line of JSON naming its `type`; the `event:`
//! line beside it says the same and is not read. Lines are framed by the
//! shared [`LineBuffer`]. What is read:
//!
//! - `response.output_text.delta`: visible text, sent at once as a
//!   `TextDelta` and kept for the item at its `output_index`.
//! - `response.reasoning_summary_text.delta`: the reasoning's summary,
//!   sent as a `ReasoningDelta` while the operator reads reasoning; never
//!   kept as text. A reasoning item that finishes with a summary none of
//!   these streamed has its summary sent then, once.
//! - `response.output_item.done`: one finished item, whole: a message, a
//!   function call or a reasoning item with its `encrypted_content`.
//! - `response.completed` / `response.incomplete`: the end, with the
//!   response's own list of items, its `usage` and, when incomplete, why.
//! - `response.failed` and `error`: the API's error. The call fails with
//!   its message and no `Complete` follows. So does a frame with a
//!   top-level `error` key (`sse::in_stream_error`), the shape a proxy in
//!   between may answer with.
//!
//! Anything else is skipped. A body that ends before `response.completed`
//! or `response.incomplete` is a cut reply (`StreamEnded`): the text that
//! had arrived is kept, and a call in it is not run.

use std::collections::BTreeMap;

use anyhow::Result;
use futures::Stream;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use super::wire::OpenAiUsage;
use super::{kind_of, opaque_item};
use crate::provider::StreamEvent;
use crate::provider::ir::{AssistantTurn, Block, EarlyStopReason, StopDetails, TurnOutcome};
use crate::provider::sse::{ERROR_MESSAGE_MAX, LineBuffer, Next, in_stream_error, next_chunk};

/// Drive the event stream of a `POST /v1/responses` with `stream: true`,
/// emitting neutral [`StreamEvent`]s into `tx`. `include_reasoning` gates the
/// summary's `ReasoningDelta`s (the request asks for no summary without it;
/// this holds if one comes anyway). Returns the call's token counts when the
/// response carried them.
pub async fn process_sse_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    include_reasoning: bool,
) -> Result<Option<OpenAiUsage>> {
    pump(response.bytes_stream(), tx, include_reasoning).await
}

/// The parser, over any stream of byte chunks: the response body in
/// production, a list of byte vectors in the tests (the live ones in
/// `mod.rs` time the chunks first, then parse them here).
pub(super) async fn pump<S, B, E>(mut stream: S, tx: mpsc::Sender<StreamEvent>, include_reasoning: bool) -> Result<Option<OpenAiUsage>>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: Into<anyhow::Error>,
{
    let mut lines = LineBuffer::default();
    let mut state = ParserState { include_reasoning, ..ParserState::default() };

    loop {
        let chunk = match next_chunk(&mut stream, &tx).await {
            Next::Chunk(chunk) => chunk.map_err(Into::into)?,
            Next::Ended => break,
            Next::Unheard => {
                // Nobody is listening (the turn dropped the stream: an
                // operator's stop). Returning drops the response, which
                // closes the connection and ends the request.
                tracing::debug!(target: "openai::streaming", "receiver dropped; the parser ends");
                return Ok(state.usage.take());
            }
        };
        lines.push(chunk.as_ref())?;

        while let Some(line) = lines.next_line() {
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.strip_prefix(' ').unwrap_or(data);
            if data == "[DONE]" {
                // The Responses API ends with its own terminal event; a
                // `[DONE]` before one ends a reply that did not finish.
                state.emit_complete(&tx).await;
                return Ok(state.usage.take());
            }
            let event = match serde_json::from_str::<JsonValue>(data) {
                Ok(event) => event,
                Err(e) => {
                    tracing::warn!(
                        target: "openai::streaming",
                        error = %e,
                        data = %crate::tools::sessions::truncate_str(data, 512),
                        "could not parse an event; skipping"
                    );
                    continue;
                }
            };
            if let Some(message) = in_stream_error(&event) {
                return Err(anyhow::anyhow!("the model server answered with an error: {message}"));
            }
            state.take_event(event, &tx).await?;
            if state.terminal.is_some() {
                state.emit_complete(&tx).await;
                return Ok(state.usage.take());
            }
            if state.receiver_gone {
                tracing::debug!(target: "openai::streaming", "receiver dropped mid-stream; the parser ends");
                return Ok(state.usage.take());
            }
        }
    }

    // The body ended without a terminal event: the reply is cut short.
    state.emit_complete(&tx).await;
    Ok(state.usage.take())
}

/// An output item: the text that has arrived for it, or the item, whole.
enum Item {
    Partial(String),
    Done(JsonValue),
}

/// How the response ended, when it said so.
enum Terminal {
    Completed,
    /// `incomplete_details.reason`.
    Incomplete(Option<String>),
}

#[derive(Default)]
struct ParserState {
    /// By `output_index`, which orders the items as the model wrote them.
    items: BTreeMap<u64, Item>,
    /// The items whose summary came as it was written.
    summary_streamed: std::collections::BTreeSet<u64>,
    /// The part of a summary the last reasoning shown was of: its item and
    /// its place in that item's summary. Another part begins after a blank
    /// line ([`APART`]), as the item's own list is joined.
    summary_at: Option<(u64, u64)>,
    /// The message item the last text sent was of: another item's text
    /// begins after a blank line.
    text_at: Option<u64>,
    terminal: Option<Terminal>,
    /// Whether `Complete` went out, so that it goes out once.
    completed: bool,
    include_reasoning: bool,
    /// A send failed: the receiver is gone (an operator's stop). The loop
    /// ends at the next check, dropping the response.
    receiver_gone: bool,
    usage: Option<OpenAiUsage>,
}

impl ParserState {
    async fn send(&mut self, tx: &mpsc::Sender<StreamEvent>, event: StreamEvent) {
        if tx.send(event).await.is_err() {
            self.receiver_gone = true;
        }
    }

    async fn take_event(&mut self, event: JsonValue, tx: &mpsc::Sender<StreamEvent>) -> Result<()> {
        let output_index = event.get("output_index").and_then(JsonValue::as_u64);
        match kind_of(&event).unwrap_or("") {
            "response.output_text.delta" => {
                let (Some(at), Some(delta)) = (output_index, event.get("delta").and_then(JsonValue::as_str)) else {
                    return Ok(());
                };
                if let Item::Partial(text) = self.items.entry(at).or_insert_with(|| Item::Partial(String::new())) {
                    text.push_str(delta);
                }
                if self.text_at.replace(at).is_some_and(|before| before != at) {
                    self.send(tx, StreamEvent::TextDelta(APART.to_string())).await;
                }
                self.send(tx, StreamEvent::TextDelta(delta.to_string())).await;
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(JsonValue::as_str)
                    && self.include_reasoning
                {
                    if let Some(at) = output_index {
                        self.summary_streamed.insert(at);
                        let part = (at, event.get("summary_index").and_then(JsonValue::as_u64).unwrap_or(0));
                        if self.summary_at.replace(part).is_some_and(|before| before != part) {
                            self.send(tx, StreamEvent::ReasoningDelta(APART.to_string())).await;
                        }
                    }
                    self.send(tx, StreamEvent::ReasoningDelta(delta.to_string())).await;
                }
            }
            "response.output_item.done" => {
                if let (Some(at), Some(item)) = (output_index, event.get("item")) {
                    // A summary the stream did not carry as it was written is
                    // the item's own: shown once, as it finished.
                    if self.include_reasoning && kind_of(item) == Some("reasoning") && !self.summary_streamed.contains(&at) {
                        let summary: Vec<&str> = item
                            .get("summary")
                            .and_then(JsonValue::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part.get("text").and_then(JsonValue::as_str))
                            .filter(|text| !text.is_empty())
                            .collect();
                        if !summary.is_empty() {
                            let apart = if self.summary_at.replace((at, u64::MAX)).is_some() { APART } else { "" };
                            self.send(tx, StreamEvent::ReasoningDelta(format!("{apart}{}", summary.join(APART)))).await;
                        }
                    }
                    self.items.insert(at, Item::Done(item.clone()));
                    // Also the send that finds a dropped receiver while a
                    // call's arguments or hidden reasoning arrive.
                    self.send(tx, StreamEvent::BlockComplete).await;
                }
            }
            kind @ ("response.completed" | "response.incomplete") => {
                let response = event.get("response");
                self.usage = response.and_then(|r| r.get("usage")).and_then(OpenAiUsage::from_json);
                // The response's own list is the turn: every item, whole.
                if let Some(output) = response
                    .and_then(|r| r.get("output"))
                    .and_then(JsonValue::as_array)
                    .filter(|output| !output.is_empty())
                {
                    self.items = (0u64..).zip(output.iter().cloned().map(Item::Done)).collect();
                }
                self.terminal = Some(if kind == "response.completed" {
                    Terminal::Completed
                } else {
                    let reason = response
                        .and_then(|r| r.pointer("/incomplete_details/reason"))
                        .and_then(JsonValue::as_str)
                        .map(str::to_string);
                    Terminal::Incomplete(reason)
                });
            }
            "response.failed" => {
                let said = error_words(event.pointer("/response/error"));
                return Err(anyhow::anyhow!("the model server answered with an error: {said}"));
            }
            "error" => {
                return Err(anyhow::anyhow!("the model server answered with an error: {}", error_words(Some(&event))));
            }
            _ => {}
        }
        Ok(())
    }

    async fn emit_complete(&mut self, tx: &mpsc::Sender<StreamEvent>) {
        if self.completed {
            return;
        }
        self.completed = true;

        let mut content = Vec::new();
        let mut refusal = None;
        for (_, item) in std::mem::take(&mut self.items) {
            match item {
                Item::Partial(text) if text.is_empty() => {}
                Item::Partial(text) => content.push(Block::Text(text)),
                Item::Done(item) => item_to_blocks(item, &mut content, &mut refusal),
            }
        }
        // The texts of two message items are kept as they were shown: with
        // a blank line between them. The items themselves go back as they
        // came.
        for text in content.iter_mut().filter_map(|block| if let Block::Text(text) = block { Some(text) } else { None }).skip(1) {
            text.insert_str(0, APART);
        }
        let has_tool_call = content.iter().any(|b| matches!(b, Block::ToolCall { .. }));
        // A reason this build has no outcome for, in the provider's own
        // word: the turn carries it, so the notice and the log name it.
        let mut unnamed = None;
        let outcome = match &self.terminal {
            Some(Terminal::Completed) if refusal.is_some() => TurnOutcome::EarlyStop(EarlyStopReason::Refusal),
            Some(Terminal::Completed) if has_tool_call => TurnOutcome::ToolUse,
            Some(Terminal::Completed) => TurnOutcome::EndTurn,
            Some(Terminal::Incomplete(reason)) => {
                tracing::warn!(
                    target: "openai::streaming",
                    reason = reason.as_deref().unwrap_or("none given"),
                    "the response ended incomplete: the reply is cut short"
                );
                match reason.as_deref() {
                    Some("max_output_tokens") => TurnOutcome::MaxTokens,
                    Some("content_filter") => TurnOutcome::EarlyStop(EarlyStopReason::Safety),
                    other => {
                        unnamed = other.and_then(reason_shown);
                        TurnOutcome::EarlyStop(EarlyStopReason::Other)
                    }
                }
            }
            None => {
                tracing::warn!(
                    target: "openai::streaming",
                    tool_call = has_tool_call,
                    "the stream closed before the response's end: the reply is cut short"
                );
                TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded)
            }
        };
        let stop_details = if outcome == TurnOutcome::EarlyStop(EarlyStopReason::Refusal) {
            Some(StopDetails { category: None, explanation: refusal })
        } else {
            unnamed.map(|reason| StopDetails { category: Some(reason), explanation: None })
        };
        // The last send of the stream: nothing follows that a dropped
        // receiver would have to stop.
        let _ = tx.send(StreamEvent::Complete(AssistantTurn { content, outcome, stop_details })).await;
    }
}

/// What stands between two parts the model wrote separately: the parts of
/// a reasoning summary, and the texts of two message items.
const APART: &str = "\n\n";

/// The most characters of a provider's reason that are shown.
const REASON_MAX: usize = 80;

/// A provider's reason as it is shown and logged: its printable characters,
/// [`REASON_MAX`] of them at most; none when nothing is left.
fn reason_shown(reason: &str) -> Option<String> {
    let shown: String = reason.chars().filter(|c| !c.is_control()).take(REASON_MAX).collect();
    let shown = shown.trim().to_string();
    (!shown.is_empty()).then_some(shown)
}

/// One finished output item as neutral blocks. A message is its text,
/// followed by the item itself (opaque) so that it goes back whole within
/// the turn; a refusal in it is noted. A function call is a `ToolCall`
/// carrying its item. Anything else (a reasoning item) is opaque.
fn item_to_blocks(mut item: JsonValue, content: &mut Vec<Block>, refusal: &mut Option<String>) {
    match kind_of(&item) {
        Some("message") => {
            let mut text = String::new();
            for part in item.get("content").and_then(JsonValue::as_array).into_iter().flatten() {
                match kind_of(part) {
                    Some("output_text") => text.push_str(part.get("text").and_then(JsonValue::as_str).unwrap_or("")),
                    Some("refusal") => {
                        *refusal = Some(part.get("refusal").and_then(JsonValue::as_str).unwrap_or("").to_string());
                    }
                    _ => {}
                }
            }
            if !text.is_empty() {
                content.push(Block::Text(text));
            }
            content.push(Block::ProviderOpaque(opaque_item(item)));
        }
        Some("function_call") => {
            let name = item.get("name").and_then(JsonValue::as_str).unwrap_or("").to_string();
            let mut id = item.get("call_id").and_then(JsonValue::as_str).unwrap_or("").to_string();
            if id.is_empty() {
                // A result has to find its call: one is assigned, and the
                // item goes back with it.
                id = format!("openai-{}", uuid::Uuid::new_v4().simple());
                item["call_id"] = JsonValue::String(id.clone());
            }
            let arguments = item.get("arguments").and_then(JsonValue::as_str).unwrap_or("");
            // No arguments is an empty object, which a tool's typed arguments
            // can be read from; arguments that are not JSON reach the tool as
            // they came, and its parse says what is wrong with them.
            let args = if arguments.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(arguments).unwrap_or_else(|_| JsonValue::String(arguments.to_string()))
            };
            content.push(Block::ToolCall { id, name, args, provider_opaque: Some(item) });
        }
        _ => content.push(Block::ProviderOpaque(opaque_item(item))),
    }
}

/// The words of an error object: its message, with its code when it has
/// one, cut at [`ERROR_MESSAGE_MAX`].
fn error_words(error: Option<&JsonValue>) -> String {
    let field = |key: &str| error.and_then(|e| e.get(key)).and_then(JsonValue::as_str).filter(|s| !s.is_empty());
    let said = match (field("message"), field("code")) {
        (Some(message), Some(code)) => format!("{message} ({code})"),
        (Some(message), None) => message.to_string(),
        (None, Some(code)) => code.to_string(),
        (None, None) => error.map(JsonValue::to_string).unwrap_or_else(|| "no message".to_string()),
    };
    crate::tools::sessions::truncate_str(&said, ERROR_MESSAGE_MAX).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::openai::item_of;
    use futures::StreamExt as _;
    use serde_json::json;

    /// The events as an SSE body, each with its `event:` line and its
    /// sequence number as the API writes them; a frame without a `type` (a
    /// proxy's error) as a bare `data:` line.
    fn sse_body(events: &[JsonValue]) -> Vec<u8> {
        let mut body = String::new();
        for (n, event) in events.iter().enumerate() {
            let mut event = event.clone();
            match event.get("type").and_then(JsonValue::as_str).map(str::to_string) {
                Some(kind) => {
                    event["sequence_number"] = json!(n);
                    body.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
                }
                None => body.push_str(&format!("data: {event}\n\n")),
            }
        }
        body.into_bytes()
    }

    async fn run_chunks(chunks: Vec<Vec<u8>>, include_reasoning: bool) -> (Vec<StreamEvent>, Option<OpenAiUsage>) {
        let (tx, mut rx) = mpsc::channel(128);
        let stream = futures::stream::iter(chunks.into_iter().map(Ok::<_, std::convert::Infallible>));
        let parser = tokio::spawn(pump(stream, tx, include_reasoning));
        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            out.push(ev);
        }
        let usage = parser.await.expect("parser task").expect("parser result");
        (out, usage)
    }

    async fn run(events: &[JsonValue], include_reasoning: bool) -> Vec<StreamEvent> {
        run_chunks(vec![sse_body(events)], include_reasoning).await.0
    }

    fn texts(out: &[StreamEvent]) -> Vec<&str> {
        out.iter().filter_map(|e| if let StreamEvent::TextDelta(t) = e { Some(t.as_str()) } else { None }).collect()
    }

    fn reasoning(out: &[StreamEvent]) -> Vec<&str> {
        out.iter().filter_map(|e| if let StreamEvent::ReasoningDelta(t) = e { Some(t.as_str()) } else { None }).collect()
    }

    fn turn(out: &[StreamEvent]) -> AssistantTurn {
        let completes: Vec<&AssistantTurn> =
            out.iter().filter_map(|e| if let StreamEvent::Complete(t) = e { Some(t) } else { None }).collect();
        assert_eq!(completes.len(), 1, "one Complete");
        completes[0].clone()
    }

    fn message(id: &str, text: &str) -> JsonValue {
        json!({"type": "message", "id": id, "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]})
    }

    fn reasoning_item(id: &str) -> JsonValue {
        json!({"type": "reasoning", "id": id, "summary": [{"type": "summary_text", "text": "Thinking it over."}],
            "encrypted_content": "gAAAA-sealed-t"})
    }

    fn call(call_id: &str, arguments: &str) -> JsonValue {
        json!({"type": "function_call", "id": "fc_t1", "call_id": call_id, "name": "file_read",
            "arguments": arguments, "status": "completed"})
    }

    fn completed(output: Vec<JsonValue>) -> JsonValue {
        json!({"type": "response.completed", "response": {"id": "resp_t1", "status": "completed", "output": output,
            "usage": {"input_tokens": 1200, "input_tokens_details": {"cached_tokens": 1024},
                "output_tokens": 40, "output_tokens_details": {"reasoning_tokens": 16}, "total_tokens": 1240}}})
    }

    fn text_events(at: u64, item: &JsonValue, pieces: &[&str]) -> Vec<JsonValue> {
        let mut events = vec![json!({"type": "response.output_item.added", "output_index": at,
            "item": {"type": "message", "id": item["id"], "role": "assistant", "content": []}})];
        for piece in pieces {
            events.push(json!({"type": "response.output_text.delta", "item_id": item["id"], "output_index": at,
                "content_index": 0, "delta": piece}));
        }
        events.push(json!({"type": "response.output_item.done", "output_index": at, "item": item}));
        events
    }

    /// A text answer: the pieces as they come, then one Complete whose
    /// turn is the text and the message item behind it, with the usage.
    #[tokio::test]
    async fn a_text_answer_streams_and_ends_the_turn() {
        let item = message("msg_t1", "Hello there.");
        let mut events = vec![json!({"type": "response.created", "response": {"id": "resp_t1", "status": "in_progress"}})];
        events.extend(text_events(0, &item, &["Hello", " there."]));
        events.push(completed(vec![item.clone()]));
        let (out, usage) = run_chunks(vec![sse_body(&events)], false).await;
        assert_eq!(texts(&out), ["Hello", " there."]);
        let turn = turn(&out);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        assert!(turn.stop_details.is_none());
        assert!(matches!(&turn.content[0], Block::Text(t) if t == "Hello there."));
        assert!(matches!(&turn.content[1], Block::ProviderOpaque(o) if item_of(o) == Some(&item)));
        assert_eq!(turn.content.len(), 2);
        let usage = usage.expect("the usage");
        assert_eq!((usage.input, usage.cached, usage.output, usage.reasoning), (Some(1200), Some(1024), Some(40), Some(16)));
    }

    /// A call: the reasoning item and the call come back as items, the call
    /// as a `ToolCall` with its arguments read and its item kept; the turn
    /// asks for the tool.
    #[tokio::test]
    async fn a_function_call_is_a_tool_call_and_its_reasoning_is_kept_for_the_turn() {
        let thought = reasoning_item("rs_t1");
        let call = call("call_t1", "{\"path\":\"/embra/workspace/a.txt\"}");
        let events = vec![
            json!({"type": "response.output_item.done", "output_index": 0, "item": thought}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "call_id": "call_t1"}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{\"path\""}),
            json!({"type": "response.function_call_arguments.done", "output_index": 1, "arguments": call["arguments"]}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": call}),
            completed(vec![thought.clone(), call.clone()]),
        ];
        let out = run(&events, false).await;
        assert!(texts(&out).is_empty());
        let turn = turn(&out);
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
        assert!(matches!(&turn.content[0], Block::ProviderOpaque(o) if item_of(o) == Some(&thought)));
        match &turn.content[1] {
            Block::ToolCall { id, name, args, provider_opaque } => {
                assert_eq!((id.as_str(), name.as_str()), ("call_t1", "file_read"));
                assert_eq!(args, &json!({"path": "/embra/workspace/a.txt"}));
                assert_eq!(provider_opaque.as_ref(), Some(&call));
            }
            other => panic!("expected a tool call, got {other:?}"),
        }
    }

    /// A call with no arguments reads as `{}`; one with no call id gets one,
    /// and its item goes back with it.
    #[tokio::test]
    async fn a_call_without_arguments_or_an_id_is_read() {
        let bare = json!({"type": "function_call", "name": "system_status", "arguments": ""});
        let out = run(&[completed(vec![bare])], false).await;
        match &turn(&out).content[0] {
            Block::ToolCall { id, args, provider_opaque, .. } => {
                assert!(id.starts_with("openai-"), "{id}");
                assert_eq!(args, &json!({}));
                assert_eq!(provider_opaque.as_ref().unwrap()["call_id"], json!(id));
            }
            other => panic!("expected a tool call, got {other:?}"),
        }
    }

    /// The summary is reasoning: sent as such while the operator reads it,
    /// never as text, and not at all otherwise.
    #[tokio::test]
    async fn the_reasoning_summary_is_reasoning_and_only_when_it_is_shown() {
        let item = message("msg_t1", "Done.");
        let mut events = vec![
            json!({"type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 0}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "summary_index": 0, "delta": "Checking the file."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_item("rs_t1")}),
        ];
        events.extend(text_events(1, &item, &["Done."]));
        events.push(completed(vec![reasoning_item("rs_t1"), item]));
        let shown = run(&events, true).await;
        assert_eq!(reasoning(&shown), ["Checking the file."]);
        assert_eq!(texts(&shown), ["Done."]);
        let hidden = run(&events, false).await;
        assert!(reasoning(&hidden).is_empty());
        assert_eq!(texts(&hidden), ["Done."]);
    }

    /// What the model wrote as separate parts is shown and kept with a
    /// blank line between them: the parts of a reasoning summary, the
    /// summaries of two reasoning items, and the texts of two message
    /// items. The pieces went out bare, so a summary of two parts read
    /// "…the first part.The second…" where the item's own list is joined
    /// with a blank line, and two message items were shown and saved as one
    /// run of text (the second look, 2026-12-17). The pieces of one part
    /// are joined as they come.
    #[tokio::test]
    async fn what_was_written_as_separate_parts_is_shown_apart() {
        let summary = |at: u64, part: u64, delta: &str| json!({"type": "response.reasoning_summary_text.delta", "output_index": at, "summary_index": part, "delta": delta});
        let (first, second) = (message("msg_t1", "The first answer."), message("msg_t2", "The second answer."));
        let mut events = vec![
            json!({"type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 0}),
            summary(0, 0, "Reading"),
            summary(0, 0, " the file."),
            json!({"type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 1}),
            summary(0, 1, "Comparing."),
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_item("rs_t1")}),
            summary(1, 0, "A second thought."),
            json!({"type": "response.output_item.done", "output_index": 1, "item": reasoning_item("rs_t2")}),
        ];
        events.extend(text_events(2, &first, &["The first", " answer."]));
        events.extend(text_events(3, &second, &["The second", " answer."]));
        events.push(completed(vec![reasoning_item("rs_t1"), reasoning_item("rs_t2"), first.clone(), second.clone()]));
        let out = run(&events, true).await;
        assert_eq!(reasoning(&out).concat(), "Reading the file.\n\nComparing.\n\nA second thought.");
        assert_eq!(texts(&out).concat(), "The first answer.\n\nThe second answer.");
        // What is kept of the turn is what was shown.
        let turn = turn(&out);
        let kept: String = turn.content.iter().filter_map(|block| if let Block::Text(text) = block { Some(text.as_str()) } else { None }).collect();
        assert_eq!(kept, "The first answer.\n\nThe second answer.");
        // The items go back as they came: the blank line is in no item.
        let items: Vec<&JsonValue> = turn.content.iter().filter_map(|block| if let Block::ProviderOpaque(o) = block { item_of(o) } else { None }).collect();
        assert!(items.contains(&&first) && items.contains(&&second));

        // A stream that ends before its items are done keeps the same text.
        let mut cut = text_events(0, &first, &["The first", " answer."]);
        cut.pop();
        cut.push(json!({"type": "response.output_text.delta", "item_id": "msg_t2", "output_index": 1, "content_index": 0, "delta": "The second"}));
        let out = run(&cut, false).await;
        assert_eq!(texts(&out).concat(), "The first answer.\n\nThe second");
        let kept: String = turn_of_cut(&out).content.iter().filter_map(|block| if let Block::Text(text) = block { Some(text.as_str()) } else { None }).collect();
        assert_eq!(kept, "The first answer.\n\nThe second");

        // One message alone, and one part alone, get nothing added.
        let mut one = vec![summary(0, 0, "Only"), summary(0, 0, " this.")];
        one.extend(text_events(1, &first, &["The first", " answer."]));
        one.push(completed(vec![first.clone()]));
        let out = run(&one, true).await;
        assert_eq!((reasoning(&out).concat(), texts(&out).concat()), ("Only this.".to_string(), "The first answer.".to_string()));
    }

    fn turn_of_cut(out: &[StreamEvent]) -> AssistantTurn {
        turn(out)
    }

    /// A summary that only the finished reasoning item carries is shown once,
    /// as it finishes; one that streamed is not shown again; none is shown
    /// while the operator hides reasoning.
    #[tokio::test]
    async fn a_summary_only_the_item_carries_is_shown_once() {
        let item = message("msg_t1", "Done.");
        let mut quiet = vec![json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_item("rs_t1")})];
        quiet.extend(text_events(1, &item, &["Done."]));
        quiet.push(completed(vec![reasoning_item("rs_t1"), item.clone()]));
        assert_eq!(reasoning(&run(&quiet, true).await), ["Thinking it over."]);
        assert!(reasoning(&run(&quiet, false).await).is_empty());
        let mut streamed = vec![json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "summary_index": 0, "delta": "Thinking it over."})];
        streamed.extend(quiet);
        assert_eq!(reasoning(&run(&streamed, true).await), ["Thinking it over."], "not twice");
    }

    /// A refusal is a refusal, with its words as the explanation.
    #[tokio::test]
    async fn a_refusal_is_said_with_its_words() {
        let refused = json!({"type": "message", "id": "msg_t3", "role": "assistant",
            "content": [{"type": "refusal", "refusal": "I can't help with that."}]});
        let out = run(&[completed(vec![refused])], false).await;
        let turn = turn(&out);
        assert_eq!(turn.outcome, TurnOutcome::EarlyStop(EarlyStopReason::Refusal));
        assert_eq!(
            turn.stop_details,
            Some(StopDetails { category: None, explanation: Some("I can't help with that.".into()) })
        );
        assert!(!turn.has_text());
    }

    /// An incomplete response says why: the output limit, the content
    /// filter, or a reason of its own, which the turn carries in its own
    /// words. Any other reason ended as "(Other)" and was named nowhere,
    /// not in the notice and not in the log (the second look, 2026-12-17).
    #[tokio::test]
    async fn an_incomplete_response_ends_as_its_reason_says() {
        for (reason, outcome, said) in [
            (json!("max_output_tokens"), TurnOutcome::MaxTokens, None),
            (json!("content_filter"), TurnOutcome::EarlyStop(EarlyStopReason::Safety), None),
            (json!("max_messages"), TurnOutcome::EarlyStop(EarlyStopReason::Other), Some("max_messages")),
            (json!("a reason\u{1b}[31m of forty and more characters, far more than a word"), TurnOutcome::EarlyStop(EarlyStopReason::Other), Some("a reason[31m of forty and more characters, far more than a word")),
            (json!(""), TurnOutcome::EarlyStop(EarlyStopReason::Other), None),
            (json!(null), TurnOutcome::EarlyStop(EarlyStopReason::Other), None),
        ] {
            let item = message("msg_t1", "Partly");
            let mut events = text_events(0, &item, &["Partly"]);
            events.push(json!({"type": "response.incomplete", "response": {"status": "incomplete",
                "incomplete_details": {"reason": reason}, "output": [item]}}));
            let out = run(&events, false).await;
            let turn = turn(&out);
            assert_eq!(turn.outcome, outcome, "{reason}");
            assert_eq!(turn.stop_details.as_ref().and_then(|details| details.category.as_deref()), said, "{reason}");
            assert!(matches!(&turn.content[0], Block::Text(t) if t == "Partly"));
        }
        let long = "x".repeat(400);
        assert_eq!(reason_shown(&long).map(|said| said.chars().count()), Some(REASON_MAX), "a reason is a word or a few");
    }

    /// A body that ends before the response says it ended is a cut reply:
    /// the text that came is kept, a call that came is not run, and a
    /// `[DONE]` before the end is no end.
    #[tokio::test]
    async fn a_body_that_ends_before_the_response_ends_is_a_cut_reply() {
        let item = message("msg_t1", "Half an answer");
        let mut events = vec![json!({"type": "response.output_item.done", "output_index": 0, "item": call("call_t1", "{}")})];
        events.extend(text_events(1, &item, &["Half", " an"]).into_iter().take(3));
        let mut with_done = sse_body(&events);
        with_done.extend_from_slice(b"data: [DONE]\n\n");
        for body in [sse_body(&events), with_done] {
            let (out, _) = run_chunks(vec![body], false).await;
            let turn = turn(&out);
            assert_eq!(turn.outcome, TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded));
            assert!(matches!(&turn.content[1], Block::Text(t) if t == "Half an"), "{:?}", turn.content);
        }
    }

    /// The API's error inside the stream fails the call, in its words and
    /// with its code; nothing follows it, and no Complete.
    #[tokio::test]
    async fn an_error_in_the_stream_fails_the_call() {
        let failed = json!({"type": "response.failed", "response": {"status": "failed",
            "error": {"code": "server_error", "message": "The server had an error processing your request."}}});
        let error = json!({"type": "error", "code": "rate_limit_exceeded", "message": "Rate limit reached for requests.", "param": null});
        let proxy = json!({"error": {"message": "request blocked by gateway DLP policy (rule aws-access-key)"}});
        for (event, words) in [
            (failed, "The server had an error processing your request. (server_error)"),
            (error, "Rate limit reached for requests. (rate_limit_exceeded)"),
            (proxy, "request blocked by gateway DLP policy (rule aws-access-key)"),
        ] {
            let item = message("msg_t1", "one");
            let mut events = text_events(0, &item, &["one"]);
            events.push(event);
            let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(sse_body(&events))]);
            let (tx, mut rx) = mpsc::channel(16);
            let err = pump(stream, tx, false).await.expect_err("the error fails the call");
            assert_eq!(err.to_string(), format!("the model server answered with an error: {words}"));
            let mut seen = Vec::new();
            while let Some(ev) = rx.recv().await {
                seen.push(ev);
            }
            assert_eq!(texts(&seen), ["one"]);
            assert!(!seen.iter().any(|e| matches!(e, StreamEvent::Complete(_))), "no Complete after an error");
        }
    }

    /// Lines are read whole wherever the network cut the body: one byte at
    /// a time gives the same turn as one piece.
    #[tokio::test]
    async fn a_body_cut_anywhere_reads_the_same() {
        let item = message("msg_t1", "caf\u{e9} \u{2014} \u{1f600}");
        let mut events = text_events(0, &item, &["caf\u{e9} ", "\u{2014} \u{1f600}"]);
        events.push(completed(vec![item]));
        let body = sse_body(&events);
        let bytes: Vec<Vec<u8>> = body.chunks(1).map(<[u8]>::to_vec).collect();
        let (out, _) = run_chunks(bytes, false).await;
        assert_eq!(texts(&out).concat(), "caf\u{e9} \u{2014} \u{1f600}");
        assert!(matches!(&turn(&out).content[0], Block::Text(t) if t == "caf\u{e9} \u{2014} \u{1f600}"));
    }

    /// The `/stop` contract: once the receiver is gone the parser reads no
    /// further, whether it had something to send (the text), nothing to
    /// send (a call's arguments, hidden reasoning) or a silent stream.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_parser_at_its_next_send() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let piece = sse_body(&[json!({"type": "response.output_text.delta", "output_index": 0, "delta": "one"})]);
        let read = Arc::new(AtomicUsize::new(0));
        let counter = read.clone();
        let (tx, rx) = mpsc::channel(8);
        let listener = std::sync::Mutex::new(Some(rx));
        let stream = futures::stream::iter(vec![piece; 4].into_iter().map(Ok::<_, std::convert::Infallible>)).inspect(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(listener.lock().unwrap().take());
        });
        pump(stream, tx, true).await.expect("a dropped receiver is not an error");
        assert_eq!(read.load(Ordering::SeqCst), 1, "read on after the receiver went");
    }

    #[tokio::test]
    async fn a_dropped_receiver_ends_the_parser_though_nothing_is_sent() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let silent = sse_body(&[
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"pa"}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "hidden"}),
        ]);
        let read = Arc::new(AtomicUsize::new(0));
        let counter = read.clone();
        let stream = futures::stream::iter(vec![silent; 4].into_iter().map(Ok::<_, std::convert::Infallible>)).inspect(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (tx, rx) = mpsc::channel(8);
        drop(rx);
        pump(stream, tx, false).await.expect("a dropped receiver is not an error");
        assert_eq!(read.load(Ordering::SeqCst), 0, "read on with nobody listening");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_receiver_ends_the_parser_while_the_stream_is_silent() {
        let silent = futures::stream::pending::<std::result::Result<Vec<u8>, std::convert::Infallible>>();
        let (tx, rx) = mpsc::channel(8);
        let parser = tokio::spawn(pump(silent, tx, true));
        tokio::task::yield_now().await;
        assert!(!parser.is_finished(), "the parser waits on a silent stream while somebody listens");
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(3600), parser)
            .await
            .expect("the parser ends once nobody listens")
            .expect("no panic")
            .expect("a dropped receiver is not an error");
    }

    /// A read that fails is returned; what came before it was delivered.
    #[tokio::test]
    async fn a_transport_error_is_returned_to_the_caller() {
        let first = sse_body(&[json!({"type": "response.output_text.delta", "output_index": 0, "delta": "one"})]);
        let stream = futures::stream::iter(vec![Ok(first), Err(std::io::Error::other("connection reset"))]);
        let (tx, mut rx) = mpsc::channel(8);
        let err = pump(stream, tx, false).await.expect_err("the read error");
        assert!(err.to_string().contains("connection reset"));
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(t)) if t == "one"));
        assert!(rx.recv().await.is_none());
    }

    /// An event the parser does not read, and a frame that is not JSON, are
    /// passed over; the turn is whole.
    #[tokio::test]
    async fn what_is_not_read_is_passed_over() {
        let item = message("msg_t1", "ok");
        let mut body = b"data: {not json\n\n".to_vec();
        let mut events = vec![json!({"type": "response.in_progress"}), json!({"type": "response.some_new_event", "x": 1})];
        events.extend(text_events(0, &item, &["ok"]));
        events.push(completed(vec![item]));
        body.extend(sse_body(&events));
        let (out, _) = run_chunks(vec![body], false).await;
        assert_eq!(turn(&out).outcome, TurnOutcome::EndTurn);
        assert_eq!(texts(&out), ["ok"]);
    }
}
