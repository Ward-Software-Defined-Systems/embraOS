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
    out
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
