//! Neutral IR → the Responses API's `input` items.
//!
//! - A user turn is a `message` of `input_image` parts (data URLs, first,
//!   as the IR orders them) and `input_text` parts.
//! - A tool result is a `function_call_output`: its `output` is the text,
//!   or, when the tool handed back images, a list of the text and the
//!   images. The API has no error flag; an error result's text says so, as
//!   it does on the OpenAI-compatible wire.
//! - Within a turn, what the model sent comes back as it came: the reasoning
//!   items with their `encrypted_content`, the message items (with any
//!   `phase`), the function calls with their own ids and their arguments as
//!   the model wrote them. They ride `Block::ProviderOpaque` and
//!   `ToolCall.provider_opaque` ([`super::item_of`]), never inspected by
//!   the loop.
//! - An earlier turn comes without those items: the session keeps a turn's
//!   text and, where it ran tools, its calls and their results
//!   (`sessions::steps`). An earlier answer goes back as an assistant
//!   message, an earlier call as a `function_call` built from its id, its
//!   name and its arguments, and its result as a `function_call_output`.
//! - The operator's message before the newest carries a cache breakpoint
//!   ([`mark_the_message_before_the_newest`]).

use serde_json::{Value as JsonValue, json};

use super::{item_of, kind_of};
use crate::provider::ir::{ApiMessage, Block, ImageData};

/// The `input` of a request: the system prompt as a developer message, when
/// there is one, then the conversation (see `wire::ResponsesRequest` for why
/// the prompt is no `instructions`).
pub(super) fn input_of(system: &str, messages: &[ApiMessage]) -> Vec<JsonValue> {
    let mut out = Vec::new();
    if !system.is_empty() {
        out.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": system}]}));
    }
    out.extend(ir_messages_to_input(messages));
    mark_the_message_before_the_newest(&mut out);
    out
}

/// Put a cache breakpoint on the end of the operator's message before the
/// newest message: on its last part, whatever that is, and never on an
/// empty text. In a turn's first request that is the previous turn's
/// message, in its tool steps the turn's own.
///
/// OpenAI writes a cache entry at the end of a request's newest message (an
/// operator's message, or the last of a step's tool results) without being
/// asked, and a later request reads the longest entry that ends where it
/// looks: at the breakpoints it carries, and by itself at the end of the
/// system prompt, at its newest message and at a limited number of message
/// ends before that one (20 by the prompt caching guide; the API reference
/// speaks of the latest 80 breakpoints; both as read 2026-12-26). A turn
/// that ran tools is read back without the reasoning items its own requests
/// carried (`sessions::steps`), so what its later requests wrote matches no
/// later turn's, and the entry to read from is the one its first request
/// wrote, at the turn's first message, the operator's. Every step of the
/// turn puts one more message end between that one and the newest: after
/// enough of them (30 in the live test, which found the entry with this
/// breakpoint after 90) OpenAI no longer looks there by itself, and the
/// whole conversation is written to the cache again. With a breakpoint there
/// it is looked at however long the turn was.
///
/// The breakpoint stands where the entry was written, at the end of the
/// message's last part. It names no lifetime, so it takes the request's own
/// (30 minutes, OpenAI's default), and a part of the input that several
/// breakpoints cover is billed once.
fn mark_the_message_before_the_newest(input: &mut [JsonValue]) {
    let Some(newest) = input.len().checked_sub(1) else { return };
    let last_part = input[..newest]
        .iter_mut()
        .rev()
        .filter(|item| item["role"] == "user")
        .find_map(|item| item.get_mut("content")?.as_array_mut()?.last_mut().filter(|part| part["text"] != ""))
        .and_then(JsonValue::as_object_mut);
    if let Some(part) = last_part {
        part.insert("prompt_cache_breakpoint".into(), json!({"mode": "explicit"}));
    }
}

/// The conversation as `input` items, oldest first.
pub(super) fn ir_messages_to_input(messages: &[ApiMessage]) -> Vec<JsonValue> {
    let mut out = Vec::new();
    for message in messages {
        match message {
            ApiMessage::User { content } => user_blocks(content, &mut out),
            ApiMessage::Assistant { content } => assistant_blocks(content, &mut out),
        }
    }
    out
}

fn image_part(image: &ImageData) -> JsonValue {
    json!({"type": "input_image", "image_url": image.to_data_url()})
}

fn user_blocks(blocks: &[Block], out: &mut Vec<JsonValue>) {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            Block::ToolResult { call_id, content, images, .. } => out.push(function_call_output(call_id, content, images)),
            Block::Text(text) => parts.push(json!({"type": "input_text", "text": text})),
            Block::Image(image) => parts.push(image_part(image)),
            // Neither comes on a user turn of this provider: the loop puts
            // what the model sent on the assistant's side, and reasoning is
            // put back into a user turn for the local presets alone.
            Block::ToolCall { .. } | Block::ProviderOpaque(_) => {}
        }
    }
    if !parts.is_empty() {
        out.push(json!({"type": "message", "role": "user", "content": parts}));
    }
}

fn function_call_output(call_id: &str, content: &str, images: &[ImageData]) -> JsonValue {
    let output = if images.is_empty() {
        json!(content)
    } else {
        let mut parts = vec![json!({"type": "input_text", "text": content})];
        parts.extend(images.iter().map(image_part));
        JsonValue::Array(parts)
    };
    json!({"type": "function_call_output", "call_id": call_id, "output": output})
}

fn assistant_blocks(blocks: &[Block], out: &mut Vec<JsonValue>) {
    let mut at = 0;
    while at < blocks.len() {
        match &blocks[at] {
            Block::Text(text) => {
                // The message item this text came in, within this turn: it
                // goes back whole, and the text is not sent twice.
                let came_in = blocks
                    .get(at + 1)
                    .and_then(|next| match next {
                        Block::ProviderOpaque(opaque) => item_of(opaque),
                        _ => None,
                    })
                    .filter(|item| kind_of(item) == Some("message"));
                if let Some(item) = came_in {
                    out.push(item.clone());
                    at += 2;
                    continue;
                }
                if !text.is_empty() {
                    out.push(json!({"role": "assistant", "content": text}));
                }
            }
            Block::ToolCall { id, name, args, provider_opaque } => {
                match provider_opaque.as_ref().filter(|item| kind_of(item) == Some("function_call")) {
                    Some(item) => out.push(item.clone()),
                    None => out.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        "arguments": args.to_string(),
                    })),
                }
            }
            Block::ProviderOpaque(opaque) => {
                if let Some(item) = item_of(opaque) {
                    out.push(item.clone());
                }
            }
            // Never on an assistant turn.
            Block::Image(_) | Block::ToolResult { .. } => {}
        }
        at += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::openai::opaque_item;
    use std::sync::Arc;

    fn img(name: &str) -> ImageData {
        ImageData {
            media_type: "image/png".into(),
            data_b64: Arc::from("AAAA"),
            width: 1,
            height: 1,
            name: name.into(),
        }
    }

    /// The system prompt is the first item, a developer message, ahead of
    /// the conversation; an empty one is no item.
    #[test]
    fn the_system_prompt_is_the_first_message_of_the_input() {
        let input = input_of("You are Embra.", &[ApiMessage::user_text("hi")]);
        assert_eq!(
            input,
            vec![
                json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Embra."}]}),
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}),
            ]
        );
        assert_eq!(input_of("", &[ApiMessage::user_text("hi")]).len(), 1);
    }

    /// Where the breakpoints of an input stand: the item, the part of it, and
    /// what the breakpoint says.
    fn breakpoints(input: &[JsonValue]) -> Vec<(usize, usize, JsonValue)> {
        let mut found = Vec::new();
        for (i, item) in input.iter().enumerate() {
            assert!(item.get("prompt_cache_breakpoint").is_none(), "a breakpoint stands on a part, never on an item: {item}");
            for list in ["content", "output"] {
                for (p, part) in item.get(list).and_then(JsonValue::as_array).into_iter().flatten().enumerate() {
                    found.extend(part.get("prompt_cache_breakpoint").map(|mark| (i, p, mark.clone())));
                }
            }
        }
        found
    }

    /// A step as an earlier turn's is read back: a call and its result.
    fn a_step(round: usize) -> [ApiMessage; 2] {
        let id = format!("call_{round}");
        [
            ApiMessage::assistant_blocks(vec![Block::ToolCall { id: id.clone(), name: "calculate".into(), args: json!({"expression": "1+1"}), provider_opaque: None }]),
            ApiMessage::user_tool_results(vec![Block::ToolResult { call_id: id, content: "2".into(), is_error: false, images: Vec::new() }]),
        ]
    }

    /// After a turn of many tool steps the next turn's request names the
    /// turn's first message, the operator's, as a breakpoint: more message
    /// ends stand between it and the newest than OpenAI looks back over by
    /// itself (20 by its guide), and what the turn's later requests wrote
    /// does not match. It is the one breakpoint of the input, it says
    /// `explicit` and no lifetime, and it changes nothing else.
    #[test]
    fn the_operators_message_before_the_newest_carries_a_breakpoint() {
        let mut messages = vec![ApiMessage::user_text("zero"), ApiMessage::assistant_blocks(vec![Block::Text("Noted.".into())]), ApiMessage::user_text("first")];
        messages.extend((0..24).flat_map(a_step));
        // Within the turn, the newest message is a step's result: the turn's
        // own first message carries it.
        let step = input_of("You are Embra.", &messages);
        assert_eq!(step.last().unwrap()["type"], "function_call_output");
        assert_eq!(breakpoints(&step), [(3, 0, json!({"mode": "explicit"}))]);
        assert_eq!(step[3]["content"][0]["text"], "first");

        messages.push(ApiMessage::assistant_blocks(vec![Block::Text("All 2.".into())]));
        messages.push(ApiMessage::user_text("second"));
        let next = input_of("You are Embra.", &messages);
        assert_eq!(breakpoints(&next), [(3, 0, json!({"mode": "explicit"}))]);
        assert_eq!(next[3]["content"][0]["text"], "first");
        let ends = next[4..next.len() - 1].iter().filter(|item| item["type"] == "function_call_output").count();
        assert!(ends > 20, "the turn between them is past what OpenAI looks back over: {ends} message ends");

        // The breakpoint taken off, the input is the conversation as it was.
        let mut bare = next;
        bare[3]["content"][0].as_object_mut().unwrap().remove("prompt_cache_breakpoint");
        assert_eq!(bare[1..], ir_messages_to_input(&messages));
    }

    /// The breakpoint stands at the message's end, where the entry was
    /// written: on the last part, a picture too. An empty text carries none
    /// (the message before it does), and a conversation without an earlier
    /// message of the operator's has none.
    #[test]
    fn the_breakpoint_stands_on_the_messages_last_part() {
        let mark = json!({"mode": "explicit"});
        let newest = ApiMessage::user_text("newest");
        let pictured = ApiMessage::user_with_images(vec![img("a.png")], "what is this?");
        assert_eq!(breakpoints(&input_of("", &[pictured, newest.clone()])), [(0, 1, mark.clone())]);
        let ends_in_a_picture = ApiMessage::User { content: vec![Block::Text("this:".into()), Block::Image(img("a.png"))] };
        assert_eq!(breakpoints(&input_of("", &[ends_in_a_picture, newest.clone()])), [(0, 1, mark.clone())]);
        let empty = ApiMessage::user_text("");
        assert_eq!(breakpoints(&input_of("", &[ApiMessage::user_text("first"), empty.clone(), newest.clone()])), [(0, 0, mark)]);

        for none in [vec![], vec![newest.clone()], vec![empty, newest.clone()], vec![ApiMessage::assistant_blocks(vec![Block::Text("Hello.".into())]), newest]] {
            assert_eq!(breakpoints(&input_of("You are Embra.", &none)), [], "{none:?}");
        }
    }

    #[test]
    fn a_user_turn_is_a_message_with_its_images_first() {
        let input = ir_messages_to_input(&[ApiMessage::user_with_images(vec![img("a.png")], "what is this?")]);
        assert_eq!(
            input,
            vec![json!({"type": "message", "role": "user", "content": [
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                {"type": "input_text", "text": "what is this?"},
            ]})]
        );
    }

    #[test]
    fn a_tool_result_is_a_function_call_output_with_its_images_in_a_list() {
        let input = ir_messages_to_input(&[ApiMessage::user_tool_results(vec![
            Block::ToolResult { call_id: "call_t1".into(), content: "done".into(), is_error: false, images: vec![] },
            Block::ToolResult {
                call_id: "call_t2".into(),
                content: "Error: no such file".into(),
                is_error: true,
                images: vec![],
            },
            Block::ToolResult { call_id: "call_t3".into(), content: "the picture".into(), is_error: false, images: vec![img("p.png")] },
        ])]);
        assert_eq!(
            input,
            vec![
                json!({"type": "function_call_output", "call_id": "call_t1", "output": "done"}),
                json!({"type": "function_call_output", "call_id": "call_t2", "output": "Error: no such file"}),
                json!({"type": "function_call_output", "call_id": "call_t3", "output": [
                    {"type": "input_text", "text": "the picture"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                ]}),
            ]
        );
    }

    /// Within a turn the items go back as the model sent them, in their
    /// order: the reasoning item, the message it wrote (its `phase` and ids
    /// with it, the text once), the call with its own id and arguments.
    #[test]
    fn what_the_model_sent_within_a_turn_goes_back_as_it_came() {
        let reasoning = json!({"type": "reasoning", "id": "rs_t1", "summary": [], "encrypted_content": "gAAAA-sealed"});
        let message = json!({"type": "message", "id": "msg_t1", "role": "assistant", "status": "completed", "phase": "commentary",
            "content": [{"type": "output_text", "text": "Looking.", "annotations": []}]});
        let call = json!({"type": "function_call", "id": "fc_t1", "call_id": "call_t1", "name": "file_read",
            "arguments": "{\"path\": \"/embra/workspace/a.txt\"}", "status": "completed"});
        let input = ir_messages_to_input(&[ApiMessage::assistant_blocks(vec![
            Block::ProviderOpaque(opaque_item(reasoning.clone())),
            Block::Text("Looking.".into()),
            Block::ProviderOpaque(opaque_item(message.clone())),
            Block::ToolCall {
                id: "call_t1".into(),
                name: "file_read".into(),
                args: json!({"path": "/embra/workspace/a.txt"}),
                provider_opaque: Some(call.clone()),
            },
        ])]);
        assert_eq!(input, vec![reasoning, message, call]);
    }

    /// An earlier turn is its text, and a call nobody sent this turn (no
    /// item of its own) is written from the IR.
    #[test]
    fn earlier_text_is_an_assistant_message_and_a_bare_call_is_written_from_the_ir() {
        let input = ir_messages_to_input(&[
            ApiMessage::user_text("hello"),
            ApiMessage::assistant_blocks(vec![Block::Text("Hello.".into()), Block::Text(String::new())]),
            ApiMessage::assistant_blocks(vec![Block::ToolCall {
                id: "call_t9".into(),
                name: "system_status".into(),
                args: json!({}),
                provider_opaque: None,
            }]),
        ]);
        assert_eq!(
            input,
            vec![
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}),
                json!({"role": "assistant", "content": "Hello."}),
                json!({"type": "function_call", "call_id": "call_t9", "name": "system_status", "arguments": "{}"}),
            ]
        );
    }

    /// Another provider's opaque state is no item of this one and is not
    /// sent; a message item that came without text goes back on its own.
    #[test]
    fn opaque_state_that_is_not_an_item_is_not_sent() {
        let refusal = json!({"type": "message", "id": "msg_t2", "role": "assistant",
            "content": [{"type": "refusal", "refusal": "I can't help with that."}]});
        let input = ir_messages_to_input(&[ApiMessage::assistant_blocks(vec![
            Block::ProviderOpaque(json!({"thought_signature": "c2ln"})),
            Block::ProviderOpaque(opaque_item(refusal.clone())),
        ])]);
        assert_eq!(input, vec![refusal]);
    }
}
