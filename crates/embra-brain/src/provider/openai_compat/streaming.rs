//! OpenAI Chat Completions SSE stream parser.
//!
//! Hand-rolled SSE consumer matching the Anthropic and Gemini parser
//! shapes but adapted to OpenAI's chunk format and tool-call
//! argument-shard assembly state machine. Lines are framed by the shared
//! [`LineBuffer`]:
//!
//! ```json
//! {
//!   "id": "...",
//!   "object": "chat.completion.chunk",
//!   "choices": [{
//!     "index": 0,
//!     "delta": {"content": "...", "tool_calls": [...], "reasoning": "..."},
//!     "finish_reason": null | "stop" | "tool_calls" | "length" | "content_filter"
//!   }]
//! }
//! ```
//!
//! Streaming semantics:
//! - `delta.content` shards append to a running text buffer; each
//!   chunk emits a [`StreamEvent::TextDelta`] for live TUI feedback.
//! - `delta.tool_calls[].index` correlates fragments across chunks.
//!   First fragment for an index typically carries `id` + `function.name`;
//!   subsequent fragments carry only `function.arguments` shards which
//!   concatenate into a per-index buffer. Final args parsed at terminal.
//! - `delta.reasoning` (cookbook primary) and `delta.reasoning_content`
//!   (LM Studio newer default per 0.3.23+ changelog) are both checked;
//!   `reasoning` wins when both present per Step 0 C1 decision.
//!   Reasoning shards append to a running buffer and are NEVER emitted
//!   as `TextDelta` — raw CoT must not reach the operator-facing UI.
//!
//! Terminal handling:
//! - The chunk carrying `finish_reason` (or `data: [DONE]`) finalizes
//!   the turn. We assemble neutral-IR `Vec<Block>`:
//!   - If reasoning buffer non-empty: `Block::ProviderOpaque(json!({
//!     "kind":"reasoning","content":"..."}))`
//!   - If text buffer non-empty: `Block::Text(text)`
//!   - For each `PartialToolCall`: parse args, sanitize name, emit
//!     `Block::ToolCall` with `provider_opaque: None`
//! - `finish_reason` mapping:
//!   - `"stop"` + tool calls present → `TurnOutcome::ToolUse`
//!   - `"stop"` + no tool calls → `TurnOutcome::EndTurn`
//!   - `"tool_calls"` → `TurnOutcome::ToolUse`
//!   - `"length"` → `TurnOutcome::MaxTokens`
//!   - `"content_filter"` → `TurnOutcome::EarlyStop(Other)`
//!   - missing, after `[DONE]` → `TurnOutcome::EndTurn` (defensive; logs a warn)
//!   - missing, the body just ended → `TurnOutcome::EarlyStop(StreamEnded)`:
//!     the server closed mid-reply (logs a warn)
//! - A frame `{"error": …}` is the server's refusal, not a chunk: the call
//!   fails with its message (`sse::in_stream_error`) and no `Complete`
//!   follows. LM Studio answers a prompt over its context length this way,
//!   inside an open 200 stream, and closes.
//! - A reply's visible text that comes after reasoning is held until the
//!   cut between the two can be read (`spill`): a text that is the rest of
//!   the reasoning (the server ended the reasoning at a tag the model
//!   wrote out) goes on as reasoning and is no part of the reply's text.
//!   A reply that calls no tool then ends as
//!   `EarlyStop(ReasoningSpilled)`, with the text sent once as text so
//!   that the turn can show it. A text that shows weak signs alone is
//!   held to the reply's end, which decides (`spill::rest_of_the_reasoning`).
//! - A chunk's `timings` (llama.cpp's server, which runs the native models,
//!   sends one with the finish reason) ends nothing. The latest block read
//!   is what `pump` returns, for the call's one line in the log.
//! - A chunk's `usage` ends nothing either. Ollama and LM Studio send it,
//!   when asked, in one more chunk after the one with the finish reason:
//!   the reply is whole and sent on by then, and the parser reads on for
//!   that chunk alone, to `[DONE]`, the body's end or [`TAIL_WAIT`].

use std::collections::BTreeMap;

use anyhow::Result;
use futures::Stream;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use crate::provider::ir::{AssistantTurn, Block, EarlyStopReason, StopDetails, TurnOutcome, reason_shown};
use crate::provider::openai_compat::conv::reasoning_block;
use crate::provider::openai_compat::sanitize::sanitize_harmony_tokens;
use crate::provider::openai_compat::spill;
use crate::provider::openai_compat::wire::{OpenAIChatChunk, ProgressSink, ReadProgress, Timings, cached_tokens_of, prompt_tokens_of};
use crate::provider::sse::{LineBuffer, Next, in_stream_error, next_chunk};
use crate::provider::StreamEvent;

/// Drive an SSE stream from `/v1/chat/completions`, emitting neutral
/// [`StreamEvent`]s into `tx`. Terminates on `[DONE]`, on the chunk
/// carrying `finish_reason`, or when the byte stream ends.
/// `include_reasoning` gates `StreamEvent::ReasoningDelta` emission for
/// `delta.reasoning` / `delta.reasoning_content` shards. The reasoning
/// buffer is always assembled regardless (so the terminal
/// `Block::ProviderOpaque` round-trip stays intact); only the live
/// delta emission is gated. Returns what the server said the call cost
/// ([`Cost`]), when the stream carried any of it. `progress`, when a caller
/// gave one, holds the latest `prompt_progress` the stream carried.
pub async fn process_sse_stream(
    response: reqwest::Response,
    tx: mpsc::Sender<StreamEvent>,
    model_id: String,
    include_reasoning: bool,
    wait: std::time::Duration,
    progress: Option<ProgressSink>,
) -> Result<Cost> {
    pump_into(response.bytes_stream(), tx, model_id, include_reasoning, wait, progress).await
}

/// What a call's stream said beside the reply.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cost {
    /// llama.cpp's `timings`, the latest block read.
    pub timings: Option<Timings>,
    /// The size of the request as a `usage` block said it
    /// (`wire::prompt_tokens_of`), the latest read.
    pub usage_prompt_tokens: Option<u64>,
    /// The part of it a cache served, as the same block named it
    /// (`wire::cached_tokens_of`).
    pub usage_cached_tokens: Option<u64>,
}

impl Cost {
    /// How large the request was, in tokens: the server's `usage` where it
    /// sent one, and what its timings say it took from its cache and read
    /// where it sent those alone (a native model's server).
    pub fn request_tokens(&self) -> Option<u64> {
        self.usage_prompt_tokens.or_else(|| self.timings.as_ref().and_then(Timings::request_tokens))
    }

    /// The part of [`Cost::request_tokens`] the server's cache served, as
    /// what gave that figure says it. `None` where it names none.
    pub fn cached_tokens(&self) -> Option<u64> {
        match self.usage_prompt_tokens {
            Some(_) => self.usage_cached_tokens,
            None => self.timings.and_then(|timings| timings.cached_tokens),
        }
    }
}

/// How long the parser reads on once the reply is whole, for the chunk
/// that says what the call cost. A server sends it with the end of its
/// reply or not at all, and the turn does not wait for it: the reply was
/// sent on before.
pub(super) const TAIL_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The parser, over any stream of byte chunks: the response body in
/// production, a list of byte vectors in the tests. The tests run this
/// function; there is no second copy of the loop for them to drift from,
/// and none is to be written.
///
/// `wait` is the model wait: each read of the body runs under it, so it
/// starts again at every chunk, whatever the chunk carries. A server that
/// sends nothing for the whole of it fails the call; the client these
/// presets use has no read bound of its own.
#[cfg(test)]
async fn pump<S, B, E>(
    stream: S,
    tx: mpsc::Sender<StreamEvent>,
    model_id: String,
    include_reasoning: bool,
    wait: std::time::Duration,
) -> Result<Option<Timings>>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: Into<anyhow::Error>,
{
    pump_into(stream, tx, model_id, include_reasoning, wait, None).await.map(|cost| cost.timings)
}

/// [`pump`] with the place the stream's reading progress is kept for the
/// caller, when it has one. The one loop: `pump` is this without a place.
async fn pump_into<S, B, E>(
    mut stream: S,
    tx: mpsc::Sender<StreamEvent>,
    model_id: String,
    include_reasoning: bool,
    wait: std::time::Duration,
    progress: Option<ProgressSink>,
) -> Result<Cost>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: Into<anyhow::Error>,
{
    let mut lines = LineBuffer::default();
    let mut state = ParserState::new(model_id, include_reasoning);
    state.progress = progress;

    loop {
        let Ok(next) = tokio::time::timeout(wait, next_chunk(&mut stream, &tx)).await else {
            return Err(anyhow::anyhow!(super::silent_sentence(wait, true)));
        };
        let chunk = match next {
            Next::Chunk(chunk) => chunk.map_err(Into::into)?,
            Next::Ended => break,
            Next::Unheard => {
                // Nobody is listening (the turn dropped the stream: an
                // operator's stop). Returning drops the response, which
                // closes the connection and stops the server's reply.
                tracing::debug!(target: "provider::openai_compat::streaming", "receiver dropped; the parser ends");
                return Ok(state.cost());
            }
        };
        lines.push(chunk.as_ref())?;
        consume_sse_lines(&mut lines, &mut state, &tx).await?;
        if state.completed {
            // The reply is whole and was sent on. A finish reason ended it,
            // and the server may say what the call cost in one more chunk:
            // read on for that alone. After `[DONE]` nothing follows, and a
            // listener that left before the reply's end (the operator's
            // stop) is not read for.
            if !state.saw_done && !state.receiver_gone {
                read_the_tail(&mut stream, &mut lines, &mut state).await;
            }
            return Ok(state.cost());
        }
        if state.receiver_gone {
            // Nobody is listening (consumer dropped the stream — e.g. an
            // operator /stop). Returning drops `response`, which closes
            // the TCP connection and makes the server stop generating.
            // Load-bearing for /stop: never downgrade back to fire-and-
            // forget sends.
            tracing::debug!(
                target: "provider::openai_compat::streaming",
                "receiver dropped mid-stream; aborting SSE pump"
            );
            return Ok(state.cost());
        }
    }

    if !state.completed {
        state.emit_complete(&tx).await;
    }
    Ok(state.cost())
}

/// The payload of one line of the stream: what follows `data:`. `None` for
/// an empty line, a comment and any other field.
fn data_of(line: &str) -> Option<&str> {
    if line.is_empty() || line.starts_with(':') {
        return None;
    }
    line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:")).map(str::trim_start)
}

/// The rest of the body after the chunk with the finish reason, read for
/// what the server says the call cost and for nothing else: the lines the
/// buffer holds already, then the body, until `[DONE]`, the body's end, a
/// read that fails or [`TAIL_WAIT`], whichever comes first. Nothing is
/// sent from here, so the listener, who has the whole reply and may have
/// left, is not asked: the server has ended its reply, and a connection
/// held for this long stops nothing it still writes.
async fn read_the_tail<S, B, E>(stream: &mut S, lines: &mut LineBuffer, state: &mut ParserState)
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    use futures::StreamExt as _;
    let until = tokio::time::Instant::now() + TAIL_WAIT;
    loop {
        while let Some(line) = lines.next_line() {
            let Some(data) = data_of(&line) else { continue };
            if data == "[DONE]" {
                return;
            }
            if let Ok(chunk) = serde_json::from_str::<JsonValue>(data) {
                state.read_cost(chunk.get("usage"), chunk.get("timings"));
            }
        }
        match tokio::time::timeout_at(until, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if lines.push(chunk.as_ref()).is_err() {
                    return;
                }
            }
            Ok(Some(Err(_)) | None) | Err(_) => return,
        }
    }
}

/// Drain the complete lines into the parser. A line without its `\n`
/// stays in the buffer for the next chunk. An error frame fails the call:
/// the `Err` carries the server's message, and the caller sends nothing
/// more.
async fn consume_sse_lines(
    lines: &mut LineBuffer,
    state: &mut ParserState,
    tx: &mpsc::Sender<StreamEvent>,
) -> Result<()> {
    while let Some(line) = lines.next_line() {
        let Some(data) = data_of(&line) else {
            continue;
        };
        if data == "[DONE]" {
            state.saw_done = true;
            state.emit_complete(tx).await;
            return Ok(());
        }
        let Ok(value) = serde_json::from_str::<JsonValue>(data) else {
            // Malformed JSON — log and continue. Real servers
            // occasionally emit keep-alive comments or junk; tolerate.
            tracing::warn!(
                target: "provider::openai_compat::streaming",
                data = %crate::tools::sessions::truncate_str(data, 512),
                "could not parse SSE chunk; skipping"
            );
            continue;
        };
        if let Some(message) = in_stream_error(&value) {
            // The server's refusal, inside the stream: LM Studio answers
            // a prompt over its context length this way and closes. It
            // used to be skipped like junk, and the stream's end then read
            // as a clean end of turn. The call fails with the server's
            // words; the driver turns the error into the Error event, and
            // `pump` returns before any Complete.
            return Err(anyhow::anyhow!(
                "the model server answered with an error: {message}"
            ));
        }
        let Ok(chunk) = serde_json::from_value::<OpenAIChatChunk>(value) else {
            // JSON, but not a chunk (no `choices`): skipped like junk.
            tracing::warn!(
                target: "provider::openai_compat::streaming",
                data = %crate::tools::sessions::truncate_str(data, 512),
                "could not parse SSE chunk; skipping"
            );
            continue;
        };
        state.process_chunk(chunk, tx).await;
        if state.completed || state.receiver_gone {
            return Ok(());
        }
    }
    Ok(())
}

/// In-flight assembly state.
pub(super) struct ParserState {
    pub(super) model_id: String,
    pub(super) text_buffer: String,
    pub(super) reasoning_buffer: String,
    /// Tool-call assembly keyed by `delta.tool_calls[].index`.
    /// BTreeMap so iteration order matches model-emitted index order.
    pub(super) tool_calls: BTreeMap<u32, PartialToolCall>,
    pub(super) finish_reason: Option<String>,
    pub(super) completed: bool,
    /// Mirror of `LlmRequestOptions.include_reasoning` — gates
    /// `StreamEvent::ReasoningDelta` emission. Reasoning buffer
    /// assembly continues unconditionally so the terminal
    /// `Block::ProviderOpaque` round-trip is unaffected.
    pub(super) include_reasoning: bool,
    /// Set when a send fails (receiver dropped — consumer aborted the
    /// turn). The pump loops check it and exit, which drops the
    /// `reqwest::Response` and severs the connection — load-bearing for
    /// the operator /stop.
    pub(super) receiver_gone: bool,
    /// Set when `[DONE]` was read: the server ended the stream on
    /// purpose. Without it, a body that just ends with no finish reason
    /// is a server that closed mid-reply (`StreamEnded`).
    pub(super) saw_done: bool,
    /// The latest `timings` read; returned by `pump`.
    pub(super) timings: Option<Timings>,
    /// The size of the request as the latest `usage` read said it, and the
    /// part of it a cache served, where that block named one.
    pub(super) usage_prompt_tokens: Option<u64>,
    pub(super) usage_cached_tokens: Option<u64>,
    /// Where the latest `prompt_progress` goes, when the caller wants it.
    pub(super) progress: Option<ProgressSink>,
    /// What the reply's visible text is taken for (`spill`).
    pub(super) visible: Visible,
}

/// What a reply's visible text is taken for. A text that comes after
/// reasoning is held until enough of it is here to read the cut between
/// the two, and is then the reply's text or the rest of the reasoning, to
/// the reply's end.
#[derive(Debug, Default)]
pub(super) enum Visible {
    /// None has arrived.
    #[default]
    None,
    /// Held: the cut is not read yet.
    Held(String),
    /// The reply's text: sent on as it arrives.
    Text,
    /// The rest of the reasoning.
    Reasoning(String),
    /// Held to the reply's end: the cut shows weak signs alone
    /// (`spill::weak`), and the whole text and whether the reply calls a
    /// tool decide (`spill::rest_of_the_reasoning`): the rest of the
    /// reasoning, or the reply's text.
    Doubted(Vec<spill::Sign>, String),
}

#[derive(Default, Debug)]
pub(super) struct PartialToolCall {
    pub id: Option<String>,
    pub name: Option<String>,
    pub args_buffer: String,
}

impl ParserState {
    pub(super) fn new(model_id: String, include_reasoning: bool) -> Self {
        Self {
            model_id,
            text_buffer: String::new(),
            reasoning_buffer: String::new(),
            tool_calls: BTreeMap::new(),
            finish_reason: None,
            completed: false,
            include_reasoning,
            receiver_gone: false,
            saw_done: false,
            timings: None,
            usage_prompt_tokens: None,
            usage_cached_tokens: None,
            progress: None,
            visible: Visible::None,
        }
    }

    /// Send an event, recording receiver loss instead of ignoring it —
    /// the fire-and-forget `let _ = tx.send(...)` shape left the pump
    /// draining a stream nobody consumed (the pre-/stop leak).
    async fn send(&mut self, tx: &mpsc::Sender<StreamEvent>, event: StreamEvent) {
        if tx.send(event).await.is_err() {
            self.receiver_gone = true;
        }
    }

    /// What a chunk says the call cost: its `usage` and its `timings`,
    /// each read leniently, the latest of each kept. A block of another
    /// shape, and a `usage` that is `null` (a server that names the field
    /// in every chunk), change nothing.
    fn read_cost(&mut self, usage: Option<&JsonValue>, timings: Option<&JsonValue>) {
        if let Some((usage, tokens)) = usage.and_then(|usage| Some((usage, prompt_tokens_of(usage)?))) {
            self.usage_prompt_tokens = Some(tokens);
            self.usage_cached_tokens = cached_tokens_of(usage);
        }
        if let Some(timings) = timings.and_then(Timings::from_json) {
            self.timings = Some(timings);
        }
    }

    /// What the stream said the call cost, so far.
    fn cost(&self) -> Cost {
        Cost { timings: self.timings, usage_prompt_tokens: self.usage_prompt_tokens, usage_cached_tokens: self.usage_cached_tokens }
    }

    pub(super) async fn process_chunk(
        &mut self,
        chunk: OpenAIChatChunk,
        tx: &mpsc::Sender<StreamEvent>,
    ) {
        // Read before the choices: the block comes in the chunk that
        // carries the finish reason, and that chunk ends the call.
        if let (Some(sink), Some(read)) = (self.progress.as_ref(), chunk.prompt_progress.as_ref().and_then(ReadProgress::from_json)) {
            // The latest wins. A lock nobody else can hold for long: the
            // other side reads it once, after the call has ended.
            if let Ok(mut latest) = sink.lock() {
                *latest = Some(read);
            }
        }
        self.read_cost(chunk.usage.as_ref(), chunk.timings.as_ref());
        for choice in chunk.choices {
            // Reasoning content — accumulate for round-trip and (when
            // operator opted in) emit as ReasoningDelta for the live
            // expression panel. NEVER emitted as TextDelta — the
            // ReasoningDelta privacy contract keeps it off
            // `full_response` / session history.
            // C1 ordering: reasoning primary, reasoning_content fallback.
            if let Some(r) = choice.delta.reasoning {
                self.reasoning_buffer.push_str(&r);
                if self.include_reasoning {
                    self.send(tx, StreamEvent::ReasoningDelta(r)).await;
                }
            } else if let Some(r) = choice.delta.reasoning_content {
                self.reasoning_buffer.push_str(&r);
                if self.include_reasoning {
                    self.send(tx, StreamEvent::ReasoningDelta(r)).await;
                }
            }
            // Text content — emit live + accumulate, once it is known to
            // be the reply's text and not the rest of the reasoning. After
            // the delta's reasoning: a server or a gateway that hands a
            // reply over in one piece carries both in it, and the place
            // between the two is read all the same.
            if let Some(content) = choice.delta.content
                && !content.is_empty()
            {
                self.visible_piece(content, tx).await;
            }
            // Tool-call deltas — accumulate per index.
            if let Some(deltas) = choice.delta.tool_calls {
                for d in deltas {
                    let entry = self.tool_calls.entry(d.index).or_default();
                    if let Some(id) = d.id {
                        entry.id.get_or_insert(id);
                    }
                    if let Some(func) = d.function {
                        if let Some(name) = func.name {
                            // First-fragment-wins for name: subsequent
                            // chunks should not carry name; if they do
                            // (server bug), preserve the first.
                            entry.name.get_or_insert(name);
                        }
                        if let Some(args_shard) = func.arguments {
                            entry.args_buffer.push_str(&args_shard);
                        }
                    }
                }
            }
            // Finish reason — mark terminal; the Complete will emit
            // when consume_sse_lines drains and we re-enter.
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = Some(reason);
                self.emit_complete(tx).await;
                return;
            }
        }
    }

    /// One piece of the reply's visible text. With no reasoning before it
    /// there is no cut to read, and it is the reply's text at once.
    async fn visible_piece(&mut self, piece: String, tx: &mpsc::Sender<StreamEvent>) {
        match &mut self.visible {
            Visible::Text => {
                self.text_buffer.push_str(&piece);
                self.send(tx, StreamEvent::TextDelta(piece)).await;
            }
            Visible::Reasoning(text) => {
                text.push_str(&piece);
                if self.include_reasoning {
                    self.send(tx, StreamEvent::ReasoningDelta(piece)).await;
                }
            }
            Visible::Doubted(_, text) => text.push_str(&piece),
            Visible::None if self.reasoning_buffer.trim().is_empty() => {
                self.visible = Visible::Text;
                self.text_buffer.push_str(&piece);
                self.send(tx, StreamEvent::TextDelta(piece)).await;
            }
            Visible::None => self.settle(piece, false, tx).await,
            Visible::Held(held) => {
                let mut held = std::mem::take(held);
                held.push_str(&piece);
                self.settle(held, false, tx).await;
            }
        }
    }

    /// Read the cut between the reasoning and `held`, the visible text so
    /// far, when enough of it is here (`whole`: the reply ended, and all of
    /// it is). The reply's text is sent on from here; the rest of the
    /// reasoning goes where reasoning goes.
    async fn settle(&mut self, held: String, whole: bool, tx: &mpsc::Sender<StreamEvent>) {
        match spill::read(&self.reasoning_buffer, &held, whole) {
            None => self.visible = Visible::Held(held),
            Some(signs) if signs.is_empty() => {
                self.visible = Visible::Text;
                self.text_buffer.push_str(&held);
                self.send(tx, StreamEvent::TextDelta(held)).await;
            }
            Some(signs) if spill::weak(&signs) => self.visible = Visible::Doubted(signs, held),
            Some(signs) => {
                self.taken_for_reasoning(&signs);
                if self.include_reasoning {
                    self.send(tx, StreamEvent::ReasoningDelta(held.clone())).await;
                }
                self.visible = Visible::Reasoning(held);
            }
        }
    }

    /// The log's line for a visible text that is taken for the rest of the
    /// reasoning: the signs and no text, since a log is read by the
    /// intelligence too (`system_logs`).
    fn taken_for_reasoning(&self, signs: &[spill::Sign]) {
        tracing::warn!(
            target: "provider::openai_compat::streaming",
            model = %self.model_id,
            signs = ?signs,
            "the visible text of a reply is taken for the rest of its reasoning: the model server ended the reasoning before the model did"
        );
    }

    pub(super) async fn emit_complete(&mut self, tx: &mpsc::Sender<StreamEvent>) {
        if self.completed {
            return;
        }
        self.completed = true;

        // A visible text too short to have been read is read as it is.
        match std::mem::take(&mut self.visible) {
            Visible::Held(held) => self.settle(held, true, tx).await,
            other => self.visible = other,
        }
        let calls_a_tool = self.tool_calls.values().any(|call| call.id.is_some() && call.name.is_some());
        let spilled = match std::mem::take(&mut self.visible) {
            Visible::Reasoning(text) => Some(text),
            // Weak signs alone: the reply's end decides.
            Visible::Doubted(signs, text) if spill::rest_of_the_reasoning(&signs, &text, calls_a_tool) => {
                self.taken_for_reasoning(&signs);
                if self.include_reasoning {
                    self.send(tx, StreamEvent::ReasoningDelta(text.clone())).await;
                }
                Some(text)
            }
            Visible::Doubted(_, text) => {
                self.text_buffer.push_str(&text);
                self.send(tx, StreamEvent::TextDelta(text)).await;
                None
            }
            Visible::None | Visible::Held(_) | Visible::Text => None,
        };
        // The rest of the reasoning is reasoning: the block the reply goes
        // back with holds both parts, and the reply has no text.
        if let Some(text) = &spilled {
            self.reasoning_buffer.push_str(text);
        }

        let mut content: Vec<Block> = Vec::new();

        // Reasoning first (cookbook recommendation: round-trip CoT
        // before the visible answer in our IR ordering).
        if !self.reasoning_buffer.is_empty() {
            content.push(reasoning_block(&self.reasoning_buffer));
        }

        // Visible text.
        if !self.text_buffer.is_empty() {
            content.push(Block::Text(std::mem::take(&mut self.text_buffer)));
        }

        // Tool calls in index order.
        for (_idx, partial) in std::mem::take(&mut self.tool_calls) {
            let Some(id) = partial.id else {
                tracing::warn!(
                    target: "provider::openai_compat::streaming",
                    "tool_call delta accumulated without id; dropping"
                );
                continue;
            };
            let Some(name) = partial.name else {
                tracing::warn!(
                    target: "provider::openai_compat::streaming",
                    call_id = %id,
                    "tool_call delta accumulated without name; dropping"
                );
                continue;
            };
            let sanitized_name = sanitize_harmony_tokens(&name, &self.model_id).into_owned();
            let args = parse_tool_args(&partial.args_buffer);
            content.push(Block::ToolCall {
                id,
                name: sanitized_name,
                args,
                provider_opaque: None,
            });
        }

        let mut outcome = map_finish_reason(self.finish_reason.as_deref(), &content, self.saw_done);
        // A reply that ends the turn with nothing but that text is no
        // answer: the turn is cut, and is shown the text once, as text, so
        // that it can show it. In a reply that calls a tool nothing is
        // lost, and the turn goes on.
        if let Some(text) = spilled.filter(|_| outcome == TurnOutcome::EndTurn) {
            outcome = TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled);
            self.send(tx, StreamEvent::TextDelta(text)).await;
        }
        self.send(
            tx,
            StreamEvent::Complete(AssistantTurn {
                content,
                outcome,
                stop_details: (outcome == TurnOutcome::EarlyStop(EarlyStopReason::Other))
                    .then(|| self.finish_reason.as_deref().and_then(reason_shown))
                    .flatten()
                    .map(|said| StopDetails { category: Some(said), explanation: None }),
            }),
        )
        .await;
    }
}

/// `saw_done` tells a stream the server ended (`[DONE]`) from a body that
/// just stopped: the first is a clean end without a finish reason, the
/// second a server that closed mid-reply.
fn map_finish_reason(reason: Option<&str>, content: &[Block], saw_done: bool) -> TurnOutcome {
    let has_tool_calls = content.iter().any(|b| matches!(b, Block::ToolCall { .. }));
    match reason {
        // `function_call` is the same under the name it had before.
        Some("tool_calls" | "function_call") => TurnOutcome::ToolUse,
        // Beside `stop`, a model that ended by itself is `eos` at Together,
        // and `eos_token` or, by a stop string, `stop_sequence` at a Text
        // Generation Inference server.
        Some("stop" | "eos" | "eos_token" | "stop_sequence") => {
            if has_tool_calls {
                // Some servers emit "stop" with tool_calls present.
                TurnOutcome::ToolUse
            } else {
                TurnOutcome::EndTurn
            }
        }
        Some("length") => TurnOutcome::MaxTokens,
        Some("content_filter") => TurnOutcome::EarlyStop(EarlyStopReason::Other),
        // A reason this build does not know says that the model did not end
        // of its own accord: the reply is whole as far as it came, and the
        // operator is told the server's word for it (`stop_details`), as on
        // the other wires.
        Some(other) => {
            tracing::warn!(
                target: "provider::openai_compat::streaming",
                finish_reason = %other,
                "a finish_reason this build does not know"
            );
            TurnOutcome::EarlyStop(EarlyStopReason::Other)
        }
        None if saw_done => {
            tracing::warn!(
                target: "provider::openai_compat::streaming",
                "stream ended with no finish_reason after [DONE]; treating as EndTurn"
            );
            TurnOutcome::EndTurn
        }
        None => {
            // No finish reason and no [DONE]: the server closed the
            // connection mid-reply. Not a clean end; the loop driver
            // shows a warning and keeps the partial text.
            tracing::warn!(
                target: "provider::openai_compat::streaming",
                "stream ended with neither a finish_reason nor [DONE]; the server closed mid-reply"
            );
            TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded)
        }
    }
}

/// Parse the accumulated `arguments` string into a JsonValue. On
/// parse failure (malformed JSON from the model), returns `{}` and
/// logs a warning with their length and none of their text; downstream
/// tool dispatch will surface the bad-args path naturally.
fn parse_tool_args(raw: &str) -> JsonValue {
    if raw.is_empty() {
        return JsonValue::Object(serde_json::Map::new());
    }
    match serde_json::from_str::<JsonValue>(raw) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                target: "provider::openai_compat::streaming",
                error = %e,
                bytes = raw.len(),
                "accumulated tool args are not valid JSON; using empty object"
            );
            JsonValue::Object(serde_json::Map::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use serde_json::json;

    /// A model wait no test here reaches, for the tests that are not about it.
    const LONG: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

    /// The body in one chunk, reasoning off. Reasoning-on tests call
    /// `drive_fake_with_options`.
    async fn drive_fake(sse_text: &str, model_id: &str) -> Vec<StreamEvent> {
        drive_fake_with_options(sse_text, model_id, false).await
    }

    async fn drive_fake_with_options(
        sse_text: &str,
        model_id: &str,
        include_reasoning: bool,
    ) -> Vec<StreamEvent> {
        run_chunks(vec![sse_text.as_bytes().to_vec()], model_id, include_reasoning).await
    }

    /// Run the parser over the chunks and collect what it emits.
    async fn run_chunks(
        chunks: Vec<Vec<u8>>,
        model_id: &str,
        include_reasoning: bool,
    ) -> Vec<StreamEvent> {
        let (tx, mut rx) = mpsc::channel(256);
        let stream = futures::stream::iter(
            chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
        );
        let parser = tokio::spawn(pump(stream, tx, model_id.to_string(), include_reasoning, LONG));
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        parser.await.expect("parser task").expect("parser result");
        events
    }

    /// A line that never ends fails the call, in words of the brain's own.
    /// Behind a whole reply it ends the reading and nothing else: the reply
    /// stands.
    #[tokio::test]
    async fn a_line_without_an_end_fails_the_call_and_not_a_reply_that_is_whole() {
        let run = |chunks: Vec<Vec<u8>>| async move {
            let (tx, mut rx) = mpsc::channel(64);
            let stream = futures::stream::iter(chunks.into_iter().map(Ok::<_, std::convert::Infallible>));
            let parser = tokio::spawn(pump(stream, tx, "m".to_string(), false, LONG));
            let mut events = Vec::new();
            while let Some(e) = rx.recv().await {
                events.push(e);
            }
            (parser.await.expect("the parser's task").map(|_| ()).map_err(|e| e.to_string()), events)
        };
        let endless = vec![vec![b'x'; 1024 * 1024]; 20];
        let (ended, events) = run(endless.clone()).await;
        let why = ended.expect_err("the call fails");
        assert_eq!(why, "a line of the model server's answer is over 16 MiB and is not read on");
        assert!(events.is_empty(), "{events:?}");

        let mut whole = vec![data_frame(assistant_chunk_with_text("Hello.", Some("stop"))).into_bytes()];
        whole.extend(endless);
        let (ended, events) = run(whole).await;
        assert_eq!(ended, Ok(()));
        assert!(matches!(&complete_event(&events).content[..], [Block::Text(text)] if text == "Hello."), "{events:?}");
    }

    /// A chunk that cannot be read is logged cut, as on the other wires, and
    /// a tool call's arguments that cannot be read by their length alone:
    /// they are what the model wrote, and the log is read by it and copied
    /// out of the machine.
    #[tokio::test]
    async fn what_cannot_be_read_is_not_logged_whole() {
        let broken = format!("data: {{\"junk\": \"{}\n\n", "j".repeat(5_000));
        let no_chunk = format!("data: {{\"other\": \"{}\"}}\n\n", "o".repeat(5_000));
        let arguments = format!("{{\"text\": \"{}", "written-by-the-model ".repeat(100));
        let call = json!({"choices": [{"index": 0, "finish_reason": "tool_calls", "delta": {"tool_calls": [
            {"index": 0, "id": "c1", "function": {"name": "remember", "arguments": arguments}}]}}]});
        let (events, lines) = crate::test_log::logged(run_chunks(vec![broken.into_bytes(), no_chunk.into_bytes(), data_frame(call).into_bytes()], "m", false)).await;
        assert!(matches!(&complete_event(&events).content[..], [Block::ToolCall { args, .. }] if args == &json!({})), "{events:?}");
        let said: Vec<&String> = lines.iter().filter(|line| line.contains("could not parse") || line.contains("not valid JSON")).collect();
        assert_eq!(said.len(), 3, "{lines:?}");
        for line in &said {
            assert!(line.len() < 1_000, "{} characters: {}…", line.len(), &line[..200]);
            assert!(!line.contains("written-by-the-model"), "{line}");
        }
        assert!(said[2].contains(&format!("bytes={}", arguments.len())), "{}", said[2]);
    }

    fn data_frame(payload: JsonValue) -> String {
        format!("data: {}\n\n", payload)
    }

    fn assistant_chunk_with_text(content: &str, finish_reason: Option<&str>) -> JsonValue {
        json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1700000000u64,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"content": content},
                "finish_reason": finish_reason,
            }]
        })
    }

    fn complete_event(events: &[StreamEvent]) -> &AssistantTurn {
        events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Complete(t) => Some(t),
                _ => None,
            })
            .expect("expected a Complete event")
    }

    fn text_deltas(events: &[StreamEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn text_only_response_assembles_to_end_turn() {
        let mut sse = String::new();
        sse.push_str(&data_frame(assistant_chunk_with_text("Hello, ", None)));
        sse.push_str(&data_frame(assistant_chunk_with_text("world!", Some("stop"))));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        assert_eq!(text_deltas(&events), vec!["Hello, ", "world!"]);
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        assert_eq!(turn.content.len(), 1);
        let Block::Text(t) = &turn.content[0] else {
            panic!("expected Text");
        };
        assert_eq!(t, "Hello, world!");
    }

    #[tokio::test]
    async fn single_tool_call_with_shards() {
        // Args split mid-key, mid-value.
        let mut sse = String::new();
        // First chunk: id + name + opening brace.
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "git_status", "arguments": "{\"pa"}
                }]},
                "finish_reason": null
            }]
        })));
        // Second chunk: middle of arguments.
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": "th\":\""}
                }]},
                "finish_reason": null
            }]
        })));
        // Third chunk: end.
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": ".\"}"}
                }]},
                "finish_reason": "tool_calls"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
        let Block::ToolCall { id, name, args, .. } = &turn.content[0] else {
            panic!("expected ToolCall, got {:?}", turn.content);
        };
        assert_eq!(id, "call_1");
        assert_eq!(name, "git_status");
        assert_eq!(args, &json!({"path": "."}));
    }

    #[tokio::test]
    async fn multiple_tool_calls_correlate_by_index() {
        // Two interleaved tool calls — first chunk announces both,
        // subsequent chunks fill different args buffers.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [
                    {"index": 0, "id": "call_a", "type": "function",
                     "function": {"name": "tool_a", "arguments": "{"}},
                    {"index": 1, "id": "call_b", "type": "function",
                     "function": {"name": "tool_b", "arguments": "{"}}
                ]},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [
                    {"index": 0, "function": {"arguments": "\"k\":1}"}},
                    {"index": 1, "function": {"arguments": "\"k\":2}"}}
                ]},
                "finish_reason": "tool_calls"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
        assert_eq!(turn.content.len(), 2);
        let Block::ToolCall { name: n1, args: a1, .. } = &turn.content[0] else {
            panic!("expected ToolCall");
        };
        let Block::ToolCall { name: n2, args: a2, .. } = &turn.content[1] else {
            panic!("expected ToolCall");
        };
        assert_eq!(n1, "tool_a");
        assert_eq!(a1, &json!({"k": 1}));
        assert_eq!(n2, "tool_b");
        assert_eq!(a2, &json!({"k": 2}));
    }

    #[tokio::test]
    async fn args_split_inside_quoted_string_assemble_correctly() {
        // The hardest shard split case: mid-quoted-string with embedded
        // braces in the value. Buffer must concatenate verbatim, not
        // try to parse incrementally.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "call_q", "type": "function",
                    "function": {"name": "echo", "arguments": "{\"msg\":\"a {b"}
                }]},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": "} c\"}"}
                }]},
                "finish_reason": "tool_calls"
            }]
        })));

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        let Block::ToolCall { args, .. } = &turn.content[0] else {
            panic!("expected ToolCall");
        };
        assert_eq!(args["msg"], "a {b} c");
    }

    #[tokio::test]
    async fn done_terminator_without_finish_reason_still_emits_complete() {
        // Servers that emit [DONE] without a prior finish_reason —
        // we still produce a Complete with EndTurn (defensive).
        let mut sse = String::new();
        sse.push_str(&data_frame(assistant_chunk_with_text("hi", None)));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        assert_eq!(turn.content.len(), 1);
    }

    #[tokio::test]
    async fn malformed_json_chunk_is_skipped_without_panicking() {
        // Real servers occasionally emit comments or partially-flushed
        // garbage; the parser must tolerate.
        let mut sse = String::new();
        sse.push_str("data: not-valid-json\n\n");
        sse.push_str(&data_frame(assistant_chunk_with_text("ok", Some("stop"))));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        let Block::Text(t) = &turn.content[0] else {
            panic!("expected Text");
        };
        assert_eq!(t, "ok");
    }

    #[tokio::test]
    async fn empty_response_completes_with_end_turn_and_no_blocks() {
        // No content, no tool calls, no reasoning — just a finish_reason.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        assert!(turn.content.is_empty());
    }

    #[tokio::test]
    async fn reasoning_via_primary_field_accumulates_to_provider_opaque() {
        // C1 path 1: delta.reasoning (cookbook primary, Ollama).
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "step 1\n"},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "step 2", "content": "answer"},
                "finish_reason": "stop"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "gpt-oss:20b").await;
        // Reasoning should NOT have produced TextDelta events.
        assert_eq!(text_deltas(&events), vec!["answer"]);
        let turn = complete_event(&events);
        assert_eq!(turn.content.len(), 2);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque first");
        };
        assert_eq!(opaque["kind"], "reasoning");
        assert_eq!(opaque["content"], "step 1\nstep 2");
        let Block::Text(t) = &turn.content[1] else {
            panic!("expected Text second");
        };
        assert_eq!(t, "answer");
    }

    #[tokio::test]
    async fn reasoning_via_alias_field_accumulates_to_provider_opaque() {
        // C1 path 2: delta.reasoning_content (LM Studio newer default).
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning_content": "lm studio thoughts"},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "ans"}, "finish_reason": "stop"}]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "qwen3.6:35b").await;
        let turn = complete_event(&events);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque");
        };
        assert_eq!(opaque["content"], "lm studio thoughts");
    }

    #[tokio::test]
    async fn reasoning_primary_wins_when_both_keys_present() {
        // Defensive: server emitting both keys — reasoning wins per
        // C1 ordering decision.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "primary", "reasoning_content": "alias"},
                "finish_reason": "stop"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque");
        };
        assert_eq!(opaque["content"], "primary");
    }

    #[tokio::test]
    async fn reasoning_emits_delta_when_include_reasoning_enabled() {
        // include_reasoning=true: each delta.reasoning shard fires a
        // StreamEvent::ReasoningDelta in order. The reasoning buffer
        // STILL assembles into the terminal Block::ProviderOpaque (so
        // the round-trip stays intact); the deltas are an ADDITIONAL
        // channel, not a replacement.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "first shard"},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": " then more"},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake_with_options(&sse, "gpt-oss:20b", true).await;
        let reasoning: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ReasoningDelta(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, vec!["first shard", " then more"]);

        // Still no TextDelta from reasoning content.
        assert_eq!(text_deltas(&events), vec!["ok"]);

        // ProviderOpaque carries assembled buffer for IR round-trip.
        let turn = complete_event(&events);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque first");
        };
        assert_eq!(opaque["content"], "first shard then more");
    }

    #[tokio::test]
    async fn reasoning_alias_emits_delta_when_enabled() {
        // delta.reasoning_content (LM Studio newer default) also fires
        // ReasoningDelta when include_reasoning=true.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning_content": "lm studio cot"},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{"index": 0, "delta": {"content": "done"}, "finish_reason": "stop"}]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake_with_options(&sse, "qwen3.6:35b", true).await;
        let reasoning: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ReasoningDelta(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, vec!["lm studio cot"]);
    }

    #[tokio::test]
    async fn reasoning_suppressed_when_include_reasoning_disabled() {
        // Default path (include_reasoning=false): reasoning shards
        // STILL assemble into the buffer (so the IR round-trip works)
        // but the parser MUST NOT emit a single ReasoningDelta. This is
        // the load-bearing privacy guard — operator opt-out at the
        // brain level still works even if the model sends reasoning.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "leaked"},
                "finish_reason": "stop"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "gpt-oss:20b").await;
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::ReasoningDelta(_))),
            "ReasoningDelta must not fire when include_reasoning=false"
        );
        // Still assembled for round-trip.
        let turn = complete_event(&events);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque");
        };
        assert_eq!(opaque["content"], "leaked");
    }

    #[tokio::test]
    async fn reasoning_interleaved_with_tool_calls() {
        // Reasoning shards arrive between tool-call shards — both
        // must accumulate into the right buffers.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "considering options"},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "call_x", "type": "function",
                    "function": {"name": "git_status", "arguments": "{}"}
                }]},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"reasoning": "; need to check"},
                "finish_reason": "tool_calls"
            }]
        })));

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
        assert_eq!(turn.content.len(), 2);
        let Block::ProviderOpaque(opaque) = &turn.content[0] else {
            panic!("expected ProviderOpaque");
        };
        assert_eq!(opaque["content"], "considering options; need to check");
        let Block::ToolCall { name, .. } = &turn.content[1] else {
            panic!("expected ToolCall");
        };
        assert_eq!(name, "git_status");
    }

    #[tokio::test]
    async fn harmony_leak_in_streamed_tool_name_sanitized() {
        // Tool-call name field arrives polluted with harmony tokens —
        // sanitize at terminal.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "c", "type": "function",
                    "function": {
                        "name": "exec<|channel|>analysis",
                        "arguments": "{}"
                    }
                }]},
                "finish_reason": "tool_calls"
            }]
        })));

        let events = drive_fake(&sse, "gpt-oss:120b").await;
        let turn = complete_event(&events);
        let Block::ToolCall { name, .. } = &turn.content[0] else {
            panic!("expected ToolCall");
        };
        assert_eq!(name, "exec");
    }

    #[tokio::test]
    async fn finish_reason_length_maps_to_max_tokens() {
        let mut sse = String::new();
        sse.push_str(&data_frame(assistant_chunk_with_text("part", Some("length"))));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::MaxTokens);
    }

    #[tokio::test]
    async fn finish_reason_content_filter_maps_to_early_stop() {
        let mut sse = String::new();
        sse.push_str(&data_frame(assistant_chunk_with_text("", Some("content_filter"))));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert!(matches!(
            turn.outcome,
            TurnOutcome::EarlyStop(EarlyStopReason::Other)
        ));
        assert_eq!(turn.stop_details.as_ref().and_then(|d| d.category.as_deref()), Some("content_filter"));
    }

    /// A reason this build does not know is the server's word that the model
    /// did not end of its own accord. It was read as a reply that is whole;
    /// the operator is told the word now, as on the other wires. The old name
    /// of `tool_calls` is known.
    #[tokio::test]
    async fn a_finish_reason_this_build_does_not_know_is_no_whole_reply() {
        let ended = async |reason: &str| {
            let sse = format!("{}data: [DONE]\n\n", data_frame(assistant_chunk_with_text("Up to here", Some(reason))));
            let events = drive_fake(&sse, "test-model").await;
            let turn = complete_event(&events);
            (turn.outcome, turn.stop_details.as_ref().and_then(|d| d.category.clone()))
        };
        assert_eq!(ended("abort").await, (TurnOutcome::EarlyStop(EarlyStopReason::Other), Some("abort".to_string())));
        // The words that servers have for a reply that ended by itself.
        for word in ["stop", "eos", "eos_token", "stop_sequence"] {
            assert_eq!(ended(word).await, (TurnOutcome::EndTurn, None), "{word}");
        }
        assert_eq!(ended("stop").await, (TurnOutcome::EndTurn, None));
        assert_eq!(ended("length").await, (TurnOutcome::MaxTokens, None));
        assert_eq!(ended("function_call").await, (TurnOutcome::ToolUse, None));
    }

    #[tokio::test]
    async fn finish_reason_stop_with_tool_calls_maps_to_tool_use() {
        // Some servers emit finish_reason: "stop" even with tool calls
        // present. The parser must still drive the loop.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "c", "type": "function",
                    "function": {"name": "git_status", "arguments": "{}"}
                }]},
                "finish_reason": "stop"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
    }

    #[tokio::test]
    async fn malformed_args_yield_empty_object_at_terminal() {
        // Args buffer contains malformed JSON — graceful fallback to {}.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "c", "type": "function",
                    "function": {"name": "tool", "arguments": "{not valid json"}
                }]},
                "finish_reason": "tool_calls"
            }]
        })));

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        let Block::ToolCall { args, .. } = &turn.content[0] else {
            panic!("expected ToolCall");
        };
        assert_eq!(args, &json!({}));
    }

    #[tokio::test]
    async fn comment_lines_and_keepalives_skipped() {
        // SSE comment lines (`:keepalive`) and empty lines are noise.
        let sse = format!(
            ":\n: keep alive\n\n{}data: [DONE]\n\n",
            data_frame(assistant_chunk_with_text("hi", Some("stop")))
        );
        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        let Block::Text(t) = &turn.content[0] else {
            panic!("expected Text");
        };
        assert_eq!(t, "hi");
    }

    /// While llama.cpp's server reads a prompt it says how far it is, a
    /// frame for every piece (the frames below are its own, as captured from
    /// 1.0.0). The latest count is kept where the caller asked for it; such
    /// a frame is no text and no end, and a stream whose caller asked for
    /// nothing is read as before.
    #[tokio::test]
    async fn the_reading_progress_is_kept_for_the_caller_and_is_no_event() {
        let reading = |processed: u64| {
            json!({"choices": [{"finish_reason": null, "index": 0, "delta": {"role": "assistant", "content": null}}],
                   "created": 1795457534u64, "id": "chatcmpl-x", "model": "qwen3.8-27b", "object": "chat.completion.chunk",
                   "prompt_progress": {"total": 2440, "cache": 0, "processed": processed, "time_ms": processed * 8}})
        };
        let frames = [
            reading(0),
            reading(512),
            reading(2440),
            json!({"choices": [{"index": 0, "delta": {"content": "628"}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ];
        let body = || -> Vec<u8> {
            let mut sse: String = frames.iter().map(|f| data_frame(f.clone())).collect();
            sse.push_str("data: [DONE]\n\n");
            sse.into_bytes()
        };
        let sink = ProgressSink::default();
        let (tx, mut rx) = mpsc::channel(64);
        let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(body())]);
        pump_into(stream, tx, "qwen3.8-27b".to_string(), true, LONG, Some(sink.clone())).await.expect("the parser");
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        assert_eq!(*sink.lock().unwrap(), Some(ReadProgress { total: 2440, cached: 0, read: 2440, ms: 19_520 }), "the latest frame");
        assert_eq!(text_deltas(&events), vec!["628"]);
        assert_eq!(events.len(), 2, "one text delta and the end, nothing for the three frames: {events:?}");
        assert!(matches!(complete_event(&events).outcome, TurnOutcome::EndTurn));

        // No caller asked: the same stream, the same events.
        let (tx, mut rx) = mpsc::channel(64);
        let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(body())]);
        pump(stream, tx, "qwen3.8-27b".to_string(), true, LONG).await.expect("the parser");
        let mut plain = Vec::new();
        while let Some(e) = rx.recv().await {
            plain.push(e);
        }
        assert_eq!((text_deltas(&plain), plain.len()), (vec!["628"], 2));

        // A block of another shape is no progress and costs the chunk nothing.
        assert_eq!(ReadProgress::from_json(&json!("soon")), None);
        assert_eq!(ReadProgress::from_json(&json!({"processed": 5})), None, "no total, no progress");
        assert_eq!(ReadProgress::from_json(&json!({"total": 9, "cache": "x"})), Some(ReadProgress { total: 9, cached: 0, read: 0, ms: 0 }));
        assert!(ReadProgress { total: 9, cached: 0, read: 9, ms: 1 }.whole() && !ReadProgress { total: 9, cached: 4, read: 8, ms: 1 }.whole());
    }

    /// A native model's stream as its server sends it: reasoning, the
    /// answer, the finish reason with the timings, then `[DONE]`. The
    /// parser returns the block; a stream without one returns none, and a
    /// block of another shape ends the turn as cleanly.
    #[tokio::test]
    async fn the_timings_of_a_call_are_returned_and_a_stream_without_any_returns_none() {
        async fn run(frames: &[JsonValue]) -> (Vec<StreamEvent>, Option<Timings>) {
            let mut sse: String = frames.iter().map(|f| data_frame(f.clone())).collect();
            sse.push_str("data: [DONE]\n\n");
            let (tx, mut rx) = mpsc::channel(64);
            let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(sse.into_bytes())]);
            let timings = pump(stream, tx, "qwen3.8-27b".to_string(), true, LONG).await.expect("the parser");
            let mut events = Vec::new();
            while let Some(e) = rx.recv().await {
                events.push(e);
            }
            (events, timings)
        }
        let thinking = json!({"choices": [{"index": 0, "delta": {"reasoning_content": "The user greets me."}}]});
        let answer = json!({"choices": [{"index": 0, "delta": {"content": "Hi."}}]});
        let end = |timings: JsonValue| json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "timings": timings});

        let (events, timings) = run(&[thinking.clone(), answer.clone(), end(json!({"cache_n": 23398, "prompt_n": 4, "prompt_ms": 480.2, "prompt_per_second": 8.3, "predicted_n": 13, "predicted_ms": 2900.0, "predicted_per_second": 4.5}))]).await;
        let timings = timings.expect("the block was read");
        assert_eq!((timings.cached_tokens, timings.prompt_tokens, timings.output_tokens), (Some(23398), Some(4), Some(13)));
        assert_eq!((timings.prompt_ms, timings.output_tokens_per_second), (Some(480.2), Some(4.5)));
        assert_eq!(text_deltas(&events), vec!["Hi."]);
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ReasoningDelta(r) if r == "The user greets me.")));
        let turn = complete_event(&events);
        assert!(matches!(turn.outcome, TurnOutcome::EndTurn), "{:?}", turn.outcome);
        assert_eq!(events.iter().filter(|e| matches!(e, StreamEvent::Complete(_))).count(), 1);

        // No block: every other server.
        let (events, timings) = run(&[answer.clone(), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})]).await;
        assert_eq!(timings, None);
        assert!(matches!(complete_event(&events).outcome, TurnOutcome::EndTurn));

        // A block that is no object: the turn ends as it would without one.
        let (events, timings) = run(&[answer, end(json!("fast"))]).await;
        assert_eq!(timings, None);
        assert_eq!(text_deltas(&events), vec!["Hi."]);
        assert!(matches!(complete_event(&events).outcome, TurnOutcome::EndTurn));
    }

    #[tokio::test]
    async fn chunks_without_envelope_fields_are_processed() {
        // Only `choices[].delta` and `finish_reason` are read, so only
        // they are needed. Before the receive-side structs were trimmed
        // to that, each of these chunks failed to parse and was skipped:
        // the turn completed empty.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({"choices": [{"delta": {"content": "Hel"}}]})));
        sse.push_str(&data_frame(json!({"choices": [{"delta": {"content": "lo"}}]})));
        sse.push_str(&data_frame(json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        assert_eq!(text_deltas(&events), vec!["Hel", "lo"]);
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        let Block::Text(t) = &turn.content[0] else {
            panic!("expected Text");
        };
        assert_eq!(t, "Hello");
    }

    /// The policy this replaces (`in_stream_error_object_is_skipped`)
    /// skipped the frame like junk and let the stream go on; the end of
    /// the body then read as a clean end of turn, and a context-length
    /// refusal from LM Studio ended the turn in silence (2026-10-08).
    #[tokio::test]
    async fn an_in_stream_error_frame_fails_the_call_and_emits_no_complete() {
        // LM Studio's frame, verbatim from the brain log; the server
        // closed the stream right after it.
        let refusal = data_frame(json!({"error": {"message":
            "Input does not fit in context length. The input has 359277 tokens, \
             but the context length only supports 262144 tokens."}}));
        let delta_then_refusal =
            format!("{}{refusal}", data_frame(assistant_chunk_with_text("one", None)));
        for (body, delivered) in [(delta_then_refusal, vec!["one"]), (refusal, vec![])] {
            let (tx, mut rx) = mpsc::channel(8);
            let stream = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(
                body.into_bytes(),
            )]);
            let err = pump(stream, tx, "test-model".to_string(), false, LONG)
                .await
                .expect_err("the refusal fails the call");
            let text = err.to_string();
            assert!(
                text.starts_with("the model server answered with an error: Input does not fit"),
                "{text}"
            );
            assert!(text.contains("262144 tokens"), "{text}");
            // What arrived before the frame was delivered; nothing is
            // made up after it, and no Complete follows.
            let mut events = Vec::new();
            while let Some(e) = rx.recv().await {
                events.push(e);
            }
            assert_eq!(text_deltas(&events), delivered);
            assert!(
                !events.iter().any(|e| matches!(e, StreamEvent::Complete(_))),
                "a Complete after the error frame"
            );
        }
    }

    #[tokio::test]
    async fn empty_reasoning_shards_produce_no_block() {
        // Servers that always send the key send it empty on text chunks.
        // An empty buffer at the terminal must not become a reasoning
        // block that is then replayed to the model.
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "choices": [{"delta": {"content": "answer", "reasoning": ""}}]
        })));
        sse.push_str(&data_frame(json!({
            "choices": [{"delta": {"reasoning_content": ""}, "finish_reason": "stop"}]
        })));
        sse.push_str("data: [DONE]\n\n");

        let events = drive_fake(&sse, "test-model").await;
        let turn = complete_event(&events);
        assert_eq!(turn.content.len(), 1);
        assert!(matches!(turn.content[0], Block::Text(_)));
    }

    #[tokio::test]
    async fn dropped_receiver_sets_receiver_gone() {
        // The /stop contract: when the consumer drops the stream, the
        // next send must record receiver loss so the pump loops exit and
        // drop the reqwest::Response (severing the connection). The old
        // fire-and-forget sends left the pump draining forever.
        let (tx, rx) = tokio::sync::mpsc::channel::<StreamEvent>(4);
        drop(rx);
        let mut state = ParserState::new("test-model".to_string(), false);
        let chunk: OpenAIChatChunk =
            serde_json::from_value(assistant_chunk_with_text("token", None)).unwrap();
        state.process_chunk(chunk, &tx).await;
        assert!(state.receiver_gone, "send to a dropped receiver must flag receiver_gone");
    }

    /// The same contract one level up: with the flag set the parser
    /// returns, and with it goes the response body — the connection. It
    /// must not read on. The receiver goes while the first chunk is being
    /// read, after the parser asked whether anybody listens: the failed
    /// send is what ends it here.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_parser_at_its_next_send() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let text = data_frame(assistant_chunk_with_text("one", None)).into_bytes();
        let reasoning = data_frame(json!({
            "choices": [{"delta": {"reasoning": "hm"}, "finish_reason": null}]
        }))
        .into_bytes();
        for (checkpoint, first) in [("text", &text), ("reasoning", &reasoning)] {
            let read = Arc::new(AtomicUsize::new(0));
            let counter = read.clone();
            let chunks = vec![first.clone(), text.clone(), text.clone(), text.clone()];
            let (tx, rx) = mpsc::channel(8);
            let listener = Mutex::new(Some(rx));
            let stream = futures::stream::iter(
                chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
            )
            .inspect(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(listener.lock().unwrap().take());
            });
            pump(stream, tx, "test-model".to_string(), true, LONG)
                .await
                .expect("a dropped receiver is not an error");
            assert_eq!(read.load(Ordering::SeqCst), 1, "read on after {checkpoint}");
        }
    }

    /// The model wait of the tests about it: the default's two hours.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(120 * 60);

    /// A body whose chunks arrive `gap` apart, the first one after `gap`.
    fn spaced(
        chunks: Vec<Vec<u8>>,
        gap: std::time::Duration,
    ) -> impl Stream<Item = std::result::Result<Vec<u8>, std::convert::Infallible>> + Unpin {
        Box::pin(futures::stream::unfold(chunks.into_iter(), move |mut rest| async move {
            let chunk = rest.next()?;
            tokio::time::sleep(gap).await;
            Some((Ok(chunk), rest))
        }))
    }

    fn text_chunk(text: &str) -> Vec<u8> {
        data_frame(assistant_chunk_with_text(text, None)).into_bytes()
    }

    /// A server that opened its answer and sends nothing for the whole
    /// model wait. The call fails when the wait runs out and not before,
    /// with a sentence of the brain's own, and no reply is made of it.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_stays_silent_past_the_wait_fails_the_call_and_emits_no_complete() {
        let silent = futures::stream::pending::<std::result::Result<Vec<u8>, std::convert::Infallible>>();
        let (tx, mut rx) = mpsc::channel(8);
        let began = tokio::time::Instant::now();

        // A day on the paused clock: a parser that waits without a bound
        // is at this deadline at once, where it would never return.
        let err = tokio::time::timeout(WAIT * 12, pump(silent, tx, "test-model".to_string(), true, WAIT))
            .await
            .expect("the parser ends when the model wait runs out")
            .expect_err("the wait ran out");

        assert_eq!(began.elapsed(), WAIT, "at the wait's end, on the brain's own clock");
        assert_eq!(
            err.to_string(),
            "the model server sent nothing for 120 minutes in the middle of its answer; the connection was closed. /model-wait sets how long embraOS waits"
        );
        assert!(rx.recv().await.is_none(), "nothing was emitted, a Complete least of all");
    }

    /// The wait is for a silence, never for the answer: it starts again at
    /// every chunk. Four chunks, each a minute short of the wait after the
    /// one before it, are an answer that took most of a working day.
    #[tokio::test(start_paused = true)]
    async fn every_chunk_starts_the_wait_again() {
        let almost = WAIT - std::time::Duration::from_secs(60);
        let chunks = vec![
            text_chunk("one "),
            text_chunk("two "),
            text_chunk("three"),
            data_frame(assistant_chunk_with_text("", Some("stop"))).into_bytes(),
        ];
        let (tx, mut rx) = mpsc::channel(8);
        let began = tokio::time::Instant::now();

        pump(spaced(chunks, almost), tx, "test-model".to_string(), true, WAIT)
            .await
            .expect("no silence reached the wait");

        assert_eq!(began.elapsed(), almost * 4);
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        let complete = events.iter().find_map(|e| match e {
            StreamEvent::Complete(turn) => Some(turn),
            _ => None,
        });
        let turn = complete.expect("the answer completed");
        assert!(matches!(&turn.content[..], [Block::Text(t)] if t == "one two three"), "{:?}", turn.content);
    }

    /// The server speaks, then goes silent for the whole wait: the call
    /// fails after the text that arrived, and that text is no finished
    /// reply.
    #[tokio::test(start_paused = true)]
    async fn a_silence_inside_the_reply_fails_the_call_after_the_text_that_arrived() {
        let body = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(text_chunk("Half an ans"))])
            .chain(futures::stream::pending());
        let (tx, mut rx) = mpsc::channel(8);

        let err = tokio::time::timeout(WAIT * 12, pump(body, tx, "test-model".to_string(), true, WAIT))
            .await
            .expect("the parser ends when the model wait runs out")
            .expect_err("the wait ran out");

        assert!(err.to_string().contains("in the middle of its answer"), "{err}");
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        assert!(matches!(&events[..], [StreamEvent::TextDelta(t)] if t == "Half an ans"), "{events:?}");
    }

    /// A keep-alive comment is the server speaking: it carries nothing the
    /// parser reads, and it starts the wait again like any chunk.
    #[tokio::test(start_paused = true)]
    async fn a_keep_alive_comment_counts_as_the_server_speaking() {
        let almost = WAIT - std::time::Duration::from_secs(60);
        let chunks = vec![
            b": keep-alive\n\n".to_vec(),
            b": keep-alive\n\n".to_vec(),
            data_frame(assistant_chunk_with_text("here", Some("stop"))).into_bytes(),
        ];
        let (tx, mut rx) = mpsc::channel(8);

        pump(spaced(chunks, almost), tx, "test-model".to_string(), true, WAIT)
            .await
            .expect("the comments kept the wait from running out");

        let mut completed = false;
        while let Some(e) = rx.recv().await {
            completed |= matches!(e, StreamEvent::Complete(_));
        }
        assert!(completed);
    }

    /// The parser sends nothing while a tool call's arguments arrive, and
    /// nothing for reasoning the operator switched off: a send that fails
    /// never came, and a local model wrote the whole call after the
    /// operator's stop. With nobody listening the parser reads nothing.
    #[tokio::test]
    async fn a_dropped_receiver_ends_the_parser_though_nothing_is_sent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let shard = data_frame(json!({
            "choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": {"name": "file_write", "arguments": "{\"path\":"}
            }]}, "finish_reason": null}]
        }))
        .into_bytes();
        let hidden = data_frame(json!({
            "choices": [{"delta": {"reasoning": "hm"}, "finish_reason": null}]
        }))
        .into_bytes();
        for (what, chunk, include_reasoning) in [("a tool call's arguments", &shard, true), ("hidden reasoning", &hidden, false)] {
            let read = Arc::new(AtomicUsize::new(0));
            let counter = read.clone();
            let chunks = vec![chunk.clone(); 4];
            let stream = futures::stream::iter(
                chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
            )
            .inspect(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            let (tx, rx) = mpsc::channel(8);
            drop(rx);
            pump(stream, tx, "test-model".to_string(), include_reasoning, LONG)
                .await
                .expect("a dropped receiver is not an error");
            assert_eq!(read.load(Ordering::SeqCst), 0, "read on through {what}");
        }
    }

    /// A server that is silent sends the parser nothing to trip over. The
    /// receiver goes while the parser waits, and the parser ends: under the
    /// paused clock the deadline is reached at once if it does not.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_receiver_ends_the_parser_while_the_stream_is_silent() {
        let silent = futures::stream::pending::<std::result::Result<Vec<u8>, std::convert::Infallible>>();
        let (tx, rx) = mpsc::channel(8);
        let parser = tokio::spawn(pump(silent, tx, "test-model".to_string(), true, LONG));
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
    async fn a_line_is_read_whole_wherever_the_chunks_were_cut() {
        let mut sse = String::new();
        sse.push_str(&data_frame(assistant_chunk_with_text("I'll write it.", None)));
        sse.push_str(&data_frame(json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "file_write", "arguments": "{\"path\":\"notes.md\","}
                }]},
                "finish_reason": null
            }]
        })));
        sse.push_str(&data_frame(json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": "\"content\":\"plain text\"}"}
                }]},
                "finish_reason": "tool_calls"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");
        let body = sse.into_bytes();

        let whole = run_chunks(vec![body.clone()], "test-model", false).await;
        let turn = complete_event(&whole);
        assert_eq!(turn.outcome, TurnOutcome::ToolUse);
        let Block::ToolCall { args, .. } = &turn.content[1] else {
            panic!("expected ToolCall, got {:?}", turn.content);
        };
        assert_eq!(args, &json!({"path": "notes.md", "content": "plain text"}));
        // No `PartialEq` on the turn; its `Debug` form says it all.
        let want = format!("{turn:?}");
        for cut in 1..body.len() {
            let chunks = vec![body[..cut].to_vec(), body[cut..].to_vec()];
            let events = run_chunks(chunks, "test-model", false).await;
            assert_eq!(text_deltas(&events), ["I'll write it."], "cut at byte {cut}");
            assert_eq!(format!("{:?}", complete_event(&events)), want, "cut at byte {cut}");
        }
    }

    #[tokio::test]
    async fn crlf_and_a_data_prefix_without_its_space_are_read() {
        let chunk = assistant_chunk_with_text("hi", Some("stop"));
        let sse = format!("event: message\r\ndata:{chunk}\r\n\r\ndata: [DONE]\r\n\r\n");
        let events = drive_fake(&sse, "test-model").await;
        assert_eq!(text_deltas(&events), ["hi"]);
        assert_eq!(complete_event(&events).outcome, TurnOutcome::EndTurn);
    }

    #[tokio::test]
    async fn a_bare_end_of_stream_still_completes_once() {
        // No finish_reason and no [DONE]: the body just ends. One
        // Complete, with what arrived, and the outcome says the server
        // closed mid-reply (a clean end needs a finish reason or [DONE]).
        let sse = data_frame(assistant_chunk_with_text("hi", None));
        let events = drive_fake(&sse, "test-model").await;
        let completes = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Complete(_)))
            .count();
        assert_eq!(completes, 1);
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EarlyStop(EarlyStopReason::StreamEnded));
        assert_eq!(turn.content.len(), 1);

        // A finish_reason, then [DONE], then more: one Complete, and
        // nothing after the end is read.
        let mut sse = data_frame(assistant_chunk_with_text("hi", Some("stop")));
        sse.push_str("data: [DONE]\n\n");
        sse.push_str(&data_frame(assistant_chunk_with_text(" after", None)));
        let events = drive_fake(&sse, "test-model").await;
        assert_eq!(text_deltas(&events), ["hi"]);
        let completes = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Complete(_)))
            .count();
        assert_eq!(completes, 1);
    }

    /// The frames of a reply: a reasoning, the visible text in `pieces`,
    /// then a tool call when `calls`, and the finish.
    fn reply_frames(reasoning: &str, pieces: &[&str], calls: bool) -> String {
        let mut sse = data_frame(json!({"choices": [{"delta": {"reasoning": reasoning}, "finish_reason": null}]}));
        for piece in pieces {
            sse.push_str(&data_frame(assistant_chunk_with_text(piece, None)));
        }
        if calls {
            sse.push_str(&data_frame(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "file_read", "arguments": "{\"path\":\"a\"}"}}]}, "finish_reason": "tool_calls"}]})));
        } else {
            sse.push_str(&data_frame(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})));
        }
        sse.push_str("data: [DONE]\n\n");
        sse
    }

    fn reasoning_deltas(events: &[StreamEvent]) -> Vec<&str> {
        events.iter().filter_map(|e| if let StreamEvent::ReasoningDelta(text) = e { Some(text.as_str()) } else { None }).collect()
    }

    /// A model server that splits a reply by its text ends the reasoning at
    /// the first closing tag the model writes out, and the rest of what the
    /// model thinks arrives as visible text. In a reply that goes on to
    /// call a tool that text is the rest of the reasoning: it is sent on as
    /// reasoning (where reasoning is shown) and never as text, the block
    /// the reply goes back with holds both parts, and the turn goes on.
    /// It used to be sent to the operator and kept in the session, where
    /// every later request carried it.
    #[tokio::test]
    async fn a_visible_text_that_is_the_rest_of_the_reasoning_is_reasoning_in_a_reply_that_calls_a_tool() {
        let reasoning = "The message ends with the tag `";
        let pieces = ["`", ", and after it the call begins again, with its last", " line cut off. I should read the file."];
        for shown in [true, false] {
            let events = drive_fake_with_options(&reply_frames(reasoning, &pieces, true), "test-model", shown).await;
            assert!(text_deltas(&events).is_empty(), "none of it is the reply's text: {events:?}");
            let turn = complete_event(&events);
            assert_eq!(turn.outcome, TurnOutcome::ToolUse);
            match &turn.content[..] {
                [Block::ProviderOpaque(thought), Block::ToolCall { name, .. }] => {
                    assert_eq!(thought["content"], format!("{reasoning}{}", pieces.concat()));
                    assert_eq!(name, "file_read");
                }
                other => panic!("the reasoning and the call, and no text: {other:?}"),
            }
            // The cut is read once 48 characters are here, since the text
            // begins with a mark that could be its own: the first two
            // pieces go on together, the third as it arrives.
            let expected: Vec<&str> = if shown { vec![reasoning, "`, and after it the call begins again, with its last", pieces[2]] } else { Vec::new() };
            assert_eq!(reasoning_deltas(&events), expected);
        }
    }

    /// In a reply that calls no tool that text is all the turn would have
    /// for an answer, and it is none: the reply ends as a spilled one, which
    /// the turn loop takes for a cut turn, and the text is sent once as
    /// text, before the reply's end, so that the turn can show it. The
    /// reply itself carries no text: none of it is saved.
    #[tokio::test]
    async fn a_reply_that_calls_no_tool_and_holds_only_the_rest_of_its_reasoning_ends_as_spilled() {
        let reasoning = "The template closes the block with \"";
        let pieces = ["\". So the sender's call went wrong, and nothing came of it.\n\n", "The answer: its last call was never finished."];
        let events = drive_fake_with_options(&reply_frames(reasoning, &pieces, false), "test-model", true).await;
        let whole = pieces.concat();
        assert_eq!(text_deltas(&events), [whole.as_str()], "shown once, whole");
        assert!(matches!(&events[events.len() - 2..], [StreamEvent::TextDelta(_), StreamEvent::Complete(_)]), "{events:?}");
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled));
        assert!(matches!(&turn.content[..], [Block::ProviderOpaque(thought)] if thought["content"] == format!("{reasoning}{whole}")), "{:?}", turn.content);
        assert_eq!(reasoning_deltas(&events), [reasoning, pieces[0], pieces[1]]);
    }

    /// A reply that begins a sentence after its reasoning is the reply:
    /// held for its first three characters and sent on as it arrives from
    /// there, whole and in order. One that is over before three characters
    /// came is sent at its end.
    #[tokio::test]
    async fn a_reply_that_begins_a_sentence_is_sent_on_once_its_first_characters_are_here() {
        let reasoning = "The file says 37. I can answer.";
        let events = drive_fake_with_options(&reply_frames(reasoning, &["T", "he", " limit", " is 37."], false), "test-model", true).await;
        assert_eq!(text_deltas(&events), ["The", " limit", " is 37."]);
        let turn = complete_event(&events);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        assert!(matches!(&turn.content[..], [Block::ProviderOpaque(_), Block::Text(text)] if text == "The limit is 37."), "{:?}", turn.content);
        assert_eq!(reasoning_deltas(&events), [reasoning]);

        let short = drive_fake_with_options(&reply_frames(reasoning, &["3", "7"], false), "test-model", true).await;
        assert_eq!(text_deltas(&short), ["37"]);
        assert_eq!(complete_event(&short).outcome, TurnOutcome::EndTurn);
        // White space a server leaves at the cut is the reply's own.
        let spaced = drive_fake_with_options(&reply_frames(reasoning, &["\n\n", "The limit is 37."], false), "test-model", true).await;
        assert_eq!(text_deltas(&spaced), ["\n\nThe limit is 37."]);
    }

    /// The weak sign alone (a reasoning that stops inside a sentence, a
    /// text that goes on in lower case) decides at the reply's end: the
    /// text is held until then, and is the rest of the reasoning where the
    /// reply calls a tool or the text holds a reasoning tag, and the
    /// reply's text otherwise. A short reply in lower case cuts no turn.
    #[tokio::test]
    async fn the_weak_sign_alone_decides_at_the_replys_end_by_a_tool_call_or_a_reasoning_tag() {
        let reasoning = "the user wants a short word";
        let last = drive_fake_with_options(&reply_frames(reasoning, &["ok", ", done"], false), "test-model", true).await;
        assert_eq!(text_deltas(&last), ["ok, done"], "sent once, at the reply's end");
        assert_eq!(complete_event(&last).outcome, TurnOutcome::EndTurn);
        assert!(matches!(&complete_event(&last).content[..], [Block::ProviderOpaque(_), Block::Text(text)] if text == "ok, done"));
        assert_eq!(reasoning_deltas(&last), [reasoning]);

        // With a tag a reasoning is framed with somewhere in it, such a
        // text is the rest of a reasoning that was cut at one.
        let tagged = drive_fake_with_options(&reply_frames("the template ends the block with", &["and then the answer. So </think> is", " what closes it."], false), "test-model", true).await;
        assert_eq!(complete_event(&tagged).outcome, TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled));
        assert_eq!(text_deltas(&tagged), ["and then the answer. So </think> is what closes it."]);
        assert!(matches!(&complete_event(&tagged).content[..], [Block::ProviderOpaque(_)]));

        // A reasoning cut inside a code span, as the sketch of a chat
        // template is: the text is held, and is the rest of the reasoning
        // in a reply that calls a tool.
        let sketch = "The assistant turn is:\n\n`<|user|>{prompt}<|assistant|>";
        let sketched = drive_fake_with_options(&reply_frames(sketch, &["{reasoning}</think>", "{answer}`\n\nAnother family writes it otherwise."], true), "test-model", true).await;
        assert!(text_deltas(&sketched).is_empty(), "{sketched:?}");
        assert_eq!(complete_event(&sketched).outcome, TurnOutcome::ToolUse);
        assert_eq!(reasoning_deltas(&sketched), [sketch, "{reasoning}</think>{answer}`\n\nAnother family writes it otherwise."]);
        // After a careless last line of reasoning a reply is the reply.
        let careless = drive_fake_with_options(&reply_frames("I will name the file `limits.rs", &["`limits.rs` sets", " the limit to 37."], false), "test-model", true).await;
        assert_eq!(text_deltas(&careless), ["`limits.rs` sets the limit to 37."]);
        assert_eq!(complete_event(&careless).outcome, TurnOutcome::EndTurn);

        let step = drive_fake_with_options(&reply_frames(reasoning, &["and ", "the file is next"], true), "test-model", true).await;
        assert!(text_deltas(&step).is_empty());
        assert_eq!(complete_event(&step).outcome, TurnOutcome::ToolUse);
        assert!(matches!(&complete_event(&step).content[..], [Block::ProviderOpaque(thought), Block::ToolCall { .. }] if thought["content"] == format!("{reasoning}and the file is next")));
        assert_eq!(reasoning_deltas(&step), [reasoning, "and the file is next"]);
    }

    /// A reply that begins with markup of a chat format. After a reasoning
    /// that ended its sentence it is the reply where it ends the turn: an
    /// operator may ask for the sketch of a chat format, and the answer
    /// begins with a marker and names the tags. It is held to the reply's
    /// end and sent once, and the turn is not cut; while markup alone
    /// decided, such a reply was shown with the notice of a cut turn and
    /// never saved. In a reply that calls a tool the same text is the rest
    /// of the reasoning. After a reasoning that stopped inside a sentence
    /// the markup is its next word, and the text is the rest of the
    /// reasoning as it arrives.
    #[tokio::test]
    async fn a_reply_that_begins_with_markup_is_the_reply_after_a_reasoning_that_ended_its_sentence() {
        let reasoning = "I have the sketch ready. Now let me write the reply.";
        let pieces = ["<|thinking|>\n", "The harbor is quiet today.\n</thinking>\nYes, it is.\n\n", "ANSWER: the second marker ends the thinking."];
        let whole = pieces.concat();
        let last = drive_fake_with_options(&reply_frames(reasoning, &pieces, false), "test-model", true).await;
        assert_eq!(text_deltas(&last), [whole.as_str()], "sent once, at the reply's end");
        let turn = complete_event(&last);
        assert_eq!(turn.outcome, TurnOutcome::EndTurn);
        assert!(matches!(&turn.content[..], [Block::ProviderOpaque(thought), Block::Text(text)] if thought["content"] == reasoning && *text == whole), "{:?}", turn.content);
        assert_eq!(reasoning_deltas(&last), [reasoning]);

        let step = drive_fake_with_options(&reply_frames(reasoning, &pieces, true), "test-model", true).await;
        assert!(text_deltas(&step).is_empty(), "{step:?}");
        assert_eq!(complete_event(&step).outcome, TurnOutcome::ToolUse);
        assert!(matches!(&complete_event(&step).content[..], [Block::ProviderOpaque(thought), Block::ToolCall { .. }] if thought["content"] == format!("{reasoning}{whole}")));
        assert_eq!(reasoning_deltas(&step), [reasoning, whole.as_str()]);

        // The first piece is shorter than a tag with its value, and is
        // read with the second.
        let open = "DeepSeek's template may delimit the reasoning with";
        let rest = ["<tool_call> and </tool_call>? Wait, ", "that is the call's own pair. Let me recall."];
        let cut = drive_fake_with_options(&reply_frames(open, &rest, false), "test-model", true).await;
        assert_eq!(complete_event(&cut).outcome, TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled));
        assert_eq!(text_deltas(&cut), [rest.concat().as_str()], "shown once, whole");
        assert!(matches!(&complete_event(&cut).content[..], [Block::ProviderOpaque(thought)] if thought["content"] == format!("{open}{}", rest.concat())));
        assert_eq!(reasoning_deltas(&cut), [open, rest.concat().as_str()]);
    }

    /// A reply that arrives in one piece, its reasoning and its visible
    /// text in one delta, is read like one that arrives in many: the
    /// reasoning is taken first.
    #[tokio::test]
    async fn a_reply_that_arrives_in_one_piece_is_read_like_one_that_arrives_in_many() {
        let reasoning = "The message ends with the tag `";
        let rest = "`. So its call went wrong.";
        let one = |finish: &str, call: Option<JsonValue>| {
            let mut delta = json!({"reasoning": reasoning, "content": rest});
            if let Some(call) = call {
                delta["tool_calls"] = json!([call]);
            }
            format!("{}data: [DONE]\n\n", data_frame(json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})))
        };
        let last = drive_fake_with_options(&one("stop", None), "test-model", true).await;
        assert_eq!(complete_event(&last).outcome, TurnOutcome::EarlyStop(EarlyStopReason::ReasoningSpilled));
        assert_eq!(text_deltas(&last), [rest]);
        let step = drive_fake_with_options(&one("tool_calls", Some(json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "file_read", "arguments": "{}"}}))), "test-model", true).await;
        assert_eq!(complete_event(&step).outcome, TurnOutcome::ToolUse);
        assert!(text_deltas(&step).is_empty());
        assert_eq!(reasoning_deltas(&step), [reasoning, rest]);
    }

    /// A reply with no reasoning before its text has no cut to read: its
    /// text is sent on at once, whatever it begins with.
    #[tokio::test]
    async fn a_reply_without_reasoning_is_sent_on_as_it_arrives_whatever_it_begins_with() {
        let mut sse = String::new();
        for piece in ["`", "` is an empty code span."] {
            sse.push_str(&data_frame(assistant_chunk_with_text(piece, None)));
        }
        sse.push_str(&data_frame(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})));
        let events = drive_fake_with_options(&sse, "test-model", true).await;
        assert_eq!(text_deltas(&events), ["`", "` is an empty code span."]);
        assert_eq!(complete_event(&events).outcome, TurnOutcome::EndTurn);
    }

    /// The network cuts where it cuts, and that can be inside a character.
    /// Both halves are bytes of the same line and have to be decoded
    /// together: decoded chunk by chunk, each half becomes U+FFFD - in
    /// the text the operator reads, and in what a tool call writes.
    #[tokio::test]
    async fn a_character_cut_in_two_by_the_network_stays_whole() {
        // 2, 3 and 4 bytes a character. It begins with a capital: the
        // same text is the reasoning before it, which ends no sentence,
        // and a visible text that went on from it in lower case would be
        // taken for the rest of the reasoning (`spill`).
        let said = "Caf\u{e9} \u{2014} \u{6f22}\u{5b57} \u{1f600}";
        let args = json!({"path": "notes.md", "content": said}).to_string();
        let mut sse = String::new();
        sse.push_str(&data_frame(json!({
            "choices": [{"delta": {"reasoning": said}, "finish_reason": null}]
        })));
        sse.push_str(&data_frame(assistant_chunk_with_text(said, None)));
        sse.push_str(&data_frame(json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "file_write", "arguments": args}
                }]},
                "finish_reason": "tool_calls"
            }]
        })));
        sse.push_str("data: [DONE]\n\n");
        let body = sse.into_bytes();
        assert!(body.len() > body.iter().filter(|b| b.is_ascii()).count(), "raw UTF-8 on the wire");

        for cut in 1..body.len() {
            let chunks = vec![body[..cut].to_vec(), body[cut..].to_vec()];
            let events = run_chunks(chunks, "test-model", true).await;
            assert_eq!(text_deltas(&events), [said], "text, cut at byte {cut}");
            let reasoning: Vec<&str> = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::ReasoningDelta(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(reasoning, [said], "reasoning, cut at byte {cut}");
            match &complete_event(&events).content[..] {
                [Block::ProviderOpaque(thought), Block::Text(text), Block::ToolCall { args, .. }] => {
                    assert_eq!(thought["content"], said, "reasoning block, cut at byte {cut}");
                    assert_eq!(text, said, "text block, cut at byte {cut}");
                    assert_eq!(args["content"], said, "tool args, cut at byte {cut}");
                    assert_eq!(args["path"], "notes.md", "cut at byte {cut}");
                }
                other => panic!("cut at byte {cut}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_last_line_without_its_newline_is_not_processed() {
        let mut sse = data_frame(assistant_chunk_with_text("whole", None));
        sse.push_str(&format!("data: {}", assistant_chunk_with_text(" cut off", None)));
        let events = drive_fake(&sse, "test-model").await;
        assert_eq!(text_deltas(&events), ["whole"]);
        let Block::Text(t) = &complete_event(&events).content[0] else {
            panic!("expected Text");
        };
        assert_eq!(t, "whole");
    }

    #[tokio::test]
    async fn a_transport_error_is_returned_to_the_caller() {
        let first = data_frame(assistant_chunk_with_text("one", None)).into_bytes();
        let stream = futures::stream::iter(vec![
            Ok(first),
            Err(std::io::Error::other("connection reset")),
        ]);
        let (tx, mut rx) = mpsc::channel(8);
        let err = pump(stream, tx, "test-model".to_string(), false, LONG)
            .await
            .expect_err("the read error");
        assert!(err.to_string().contains("connection reset"));
        // What arrived before it was delivered; nothing is made up after
        // it. The caller turns the error into the Error event.
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(t)) if t == "one"));
        assert!(rx.recv().await.is_none());
    }
    /// What a call cost, as Ollama and LM Studio say it when they are asked
    /// (`stream_options.include_usage`): one more chunk after the one with
    /// the finish reason, with no choice and a `usage`, then `[DONE]`, as
    /// both servers sent it on 2026-12-25. The reply is whole at the finish
    /// reason and is sent on there; the parser reads on for the size of the
    /// request alone, and nothing it reads there changes the reply.
    #[tokio::test]
    async fn the_size_of_a_request_is_read_from_the_chunk_after_the_finish_reason() {
        async fn run(chunks: Vec<String>) -> (Vec<StreamEvent>, Cost) {
            let (tx, mut rx) = mpsc::channel(64);
            let stream = futures::stream::iter(chunks.into_iter().map(|chunk| Ok::<_, std::convert::Infallible>(chunk.into_bytes())));
            let cost = pump_into(stream, tx, "qwen3.5:4b".to_string(), false, LONG, None).await.expect("the parser");
            let mut events = Vec::new();
            while let Some(e) = rx.recv().await {
                events.push(e);
            }
            (events, cost)
        }
        fn whole(events: &[StreamEvent]) {
            assert_eq!(text_deltas(events), vec!["Hi."]);
            assert_eq!(events.iter().filter(|e| matches!(e, StreamEvent::Complete(_))).count(), 1, "{events:?}");
            assert!(matches!(complete_event(events).outcome, TurnOutcome::EndTurn));
            assert!(!events.iter().any(|e| matches!(e, StreamEvent::Error(_))), "{events:?}");
        }
        let text = data_frame(json!({"choices": [{"index": 0, "delta": {"content": "Hi."}}]}));
        let end = data_frame(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}));
        let usage = data_frame(json!({"choices": [], "usage": {"prompt_tokens": 934, "prompt_tokens_details": {"cached_tokens": 910}, "completion_tokens": 24, "total_tokens": 958}}));
        let done = "data: [DONE]\n\n".to_string();

        // The whole body in one read, as a short reply arrives.
        let (events, cost) = run(vec![format!("{text}{end}{usage}{done}")]).await;
        whole(&events);
        assert_eq!((cost.usage_prompt_tokens, cost.timings, cost.request_tokens()), (Some(934), None, Some(934)));
        assert_eq!(cost.cached_tokens(), Some(910), "the part Ollama's cache served, in the same figure");

        // Each frame in a read of its own, and the usage's cut in two.
        let (head, rest) = usage.split_at(usage.len() / 2);
        let (events, cost) = run(vec![text.clone(), end.clone(), head.to_string(), rest.to_string(), done.clone()]).await;
        whole(&events);
        assert_eq!(cost.request_tokens(), Some(934));

        // A server that names the field in every chunk and fills it in the last.
        let named = |chunk: JsonValue| {
            let mut chunk = chunk;
            chunk["usage"] = JsonValue::Null;
            data_frame(chunk)
        };
        let (events, cost) = run(vec![
            named(json!({"choices": [{"index": 0, "delta": {"content": "Hi."}}]})),
            named(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
            usage.clone(),
            done.clone(),
        ])
        .await;
        whole(&events);
        assert_eq!(cost.request_tokens(), Some(934));

        // A server that says it in the chunk with the finish reason.
        let with_end = data_frame(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 41}}));
        let (events, cost) = run(vec![text.clone(), with_end, done.clone()]).await;
        whole(&events);
        assert_eq!((cost.request_tokens(), cost.cached_tokens()), (Some(41), None), "a part that is not named is no count");

        // A server that was asked and says nothing, and one whose block has another shape.
        let (events, cost) = run(vec![text.clone(), end.clone(), done.clone()]).await;
        whole(&events);
        assert_eq!(cost, Cost::default());
        assert_eq!(cost.request_tokens(), None);
        let (events, cost) = run(vec![text.clone(), end.clone(), data_frame(json!({"choices": [], "usage": {"prompt_tokens": "many"}})), done.clone()]).await;
        whole(&events);
        assert_eq!(cost.request_tokens(), None);

        // A native model's server says it in its timings: what its cache held and what it read.
        let timed = data_frame(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "timings": {"cache_n": 23398, "prompt_n": 4, "predicted_n": 13}}));
        let (events, cost) = run(vec![text.clone(), timed.clone(), done.clone()]).await;
        whole(&events);
        assert_eq!((cost.usage_prompt_tokens, cost.request_tokens()), (None, Some(23402)));
        assert_eq!(cost.cached_tokens(), Some(23398));
        // Ollama's own runner sends both, and its `prompt_n` is the whole prompt: the usage is the figure.
        let both = data_frame(json!({"choices": [], "usage": {"prompt_tokens": 934}, "timings": {"prompt_n": 934, "predicted_n": 24}}));
        let (events, cost) = run(vec![text.clone(), end.clone(), both, done.clone()]).await;
        whole(&events);
        assert_eq!((cost.request_tokens(), cost.timings.and_then(|timings| timings.prompt_tokens)), (Some(934), Some(934)));
        // The cached part is said by the block that gave the size, or by nobody.
        let both = data_frame(json!({"choices": [], "usage": {"prompt_tokens": 934}, "timings": {"cache_n": 0, "prompt_n": 934, "predicted_n": 24}}));
        let (events, cost) = run(vec![text.clone(), end.clone(), both, done.clone()]).await;
        whole(&events);
        assert_eq!((cost.request_tokens(), cost.cached_tokens()), (Some(934), None));

        // After the reply's end nothing is the reply's: an error frame and junk there are not sent on,
        // and what follows `[DONE]` is not read.
        let (events, cost) = run(vec![
            text.clone(),
            end.clone(),
            "data: {\"error\":{\"message\":\"too late to matter\"}}\n\n".to_string(),
            "data: not json\n\n: a comment\n\n".to_string(),
            usage.clone(),
            done.clone(),
            data_frame(json!({"choices": [], "usage": {"prompt_tokens": 7}})),
        ])
        .await;
        whole(&events);
        assert_eq!(cost.request_tokens(), Some(934));

        // A body that ends without `[DONE]` after the usage.
        let (events, cost) = run(vec![text.clone(), end.clone(), usage.clone()]).await;
        whole(&events);
        assert_eq!(cost.request_tokens(), Some(934));
    }

    /// The turn does not wait for what the call cost: the reply is sent on
    /// at the finish reason, while the body is still open; the listener may
    /// leave then, as a turn does, and the size is read all the same. A
    /// server that says nothing more is read for `TAIL_WAIT` and no longer.
    #[tokio::test(start_paused = true)]
    async fn the_reply_is_sent_on_before_the_tail_is_read_and_a_silent_server_is_not_waited_for() {
        use tokio_stream::wrappers::ReceiverStream;
        let text = data_frame(json!({"choices": [{"index": 0, "delta": {"content": "Hi."}}]}));
        let end = data_frame(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}));
        let usage = data_frame(json!({"choices": [], "usage": {"prompt_tokens": 934}}));
        async fn until_complete(rx: &mut mpsc::Receiver<StreamEvent>) {
            loop {
                match rx.recv().await {
                    Some(StreamEvent::Complete(_)) => return,
                    Some(_) => {}
                    None => panic!("the stream ended without a reply"),
                }
            }
        }

        // The usage comes after the listener left.
        let (body, read) = mpsc::channel::<std::result::Result<Vec<u8>, std::convert::Infallible>>(8);
        let (tx, mut rx) = mpsc::channel(64);
        let parser = tokio::spawn(pump_into(ReceiverStream::new(read), tx, "m".to_string(), false, LONG, None));
        body.send(Ok(format!("{text}{end}").into_bytes())).await.unwrap();
        until_complete(&mut rx).await;
        assert!(!parser.is_finished(), "the body is open: the parser reads on");
        drop(rx);
        body.send(Ok(usage.clone().into_bytes())).await.unwrap();
        body.send(Ok(b"data: [DONE]\n\n".to_vec())).await.unwrap();
        let cost = parser.await.expect("the parser's task").expect("the parser");
        assert_eq!(cost.request_tokens(), Some(934));

        // A server that keeps the body open and says nothing more.
        let (body, read) = mpsc::channel::<std::result::Result<Vec<u8>, std::convert::Infallible>>(8);
        let (tx, mut rx) = mpsc::channel(64);
        let parser = tokio::spawn(pump_into(ReceiverStream::new(read), tx, "m".to_string(), false, LONG, None));
        body.send(Ok(format!("{text}{end}").into_bytes())).await.unwrap();
        until_complete(&mut rx).await;
        let asked = tokio::time::Instant::now();
        let cost = parser.await.expect("the parser's task").expect("the parser");
        assert_eq!(cost, Cost::default());
        let waited = asked.elapsed();
        assert!(waited >= TAIL_WAIT && waited < TAIL_WAIT + std::time::Duration::from_millis(50), "{waited:?}");
        drop(body);

        // An operator's stop before the reply's end: the parser ends where it stands and reads for nothing.
        let (body, read) = mpsc::channel::<std::result::Result<Vec<u8>, std::convert::Infallible>>(8);
        let (tx, rx) = mpsc::channel(64);
        drop(rx);
        body.send(Ok(format!("{text}{end}{usage}").into_bytes())).await.unwrap();
        let asked = tokio::time::Instant::now();
        let cost = pump_into(ReceiverStream::new(read), tx, "m".to_string(), false, LONG, None).await.expect("the parser");
        assert_eq!((cost, asked.elapsed()), (Cost::default(), std::time::Duration::ZERO));

        // The listener leaves while the chunk with the finish reason is read: the stop came at the reply's
        // end, the reply's last send finds nobody, and what the server says after it is read for nobody.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reads = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let (tx, rx) = mpsc::channel(64);
        let listener = std::sync::Mutex::new(Some(rx));
        let chunks = vec![text.clone(), end.clone(), format!("{usage}data: [DONE]\n\n")];
        let stream = futures::stream::iter(chunks.into_iter().map(|chunk| Ok::<_, std::convert::Infallible>(chunk.into_bytes()))).inspect(move |_| {
            if counter.fetch_add(1, Ordering::SeqCst) == 1 {
                drop(listener.lock().unwrap().take());
            }
        });
        let cost = pump_into(stream, tx, "m".to_string(), false, LONG, None).await.expect("a listener that left is no error");
        assert_eq!((cost, reads.load(Ordering::SeqCst)), (Cost::default(), 2), "nothing was read after the chunk with the finish reason");
    }
}
