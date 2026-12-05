//! Neutral IR ↔ OpenAI Chat Completions wire translators.
//!
//! Maps `crate::provider::ir::Block` to and from `wire::OpenAIMessage`
//! and friends. Two-way mapping:
//! - **IR → Wire** (request body): `ir_messages_to_wire` flattens
//!   `Vec<ApiMessage>` into `Vec<OpenAIMessage>`. Tool results land
//!   as separate `role:"tool"` messages (one per `Block::ToolResult`),
//!   matching the OpenAI conversation shape.
//! - **Wire → IR** (response parsing) lives in `streaming.rs`: every
//!   response is a stream, assembled there into `Vec<Block>`. This
//!   module owns the shape both directions share — reasoning content is
//!   a `Block::ProviderOpaque(json!({"kind": "reasoning", "content":
//!   "..."}))`, built by [`reasoning_block`] and read back by
//!   `extract_reasoning_content`.

use serde_json::Value as JsonValue;

use crate::provider::ir::{ApiMessage, Block, ImageData};
use crate::provider::openai_compat::wire::{
    ImageUrlRef, OpenAIMessage, OpenAIToolCall, OpenAIToolCallFunction, UserContent, UserPart,
};

fn image_part(img: &ImageData) -> UserPart {
    UserPart::ImageUrl {
        image_url: ImageUrlRef {
            url: img.to_data_url(),
        },
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConvError {
    #[error("user message contains mixed Text and ToolResult blocks (IR invariant violated)")]
    MixedUserBlocks,
    #[error("assistant message contains a ToolResult block (IR invariant violated)")]
    AssistantHasToolResult,
}

/// JSON tag identifying a reasoning-content `ProviderOpaque` block.
/// The IR encodes reasoning as `{"kind":"reasoning","content":"..."}`
/// inside `Block::ProviderOpaque(JsonValue)`.
pub const REASONING_KIND: &str = "reasoning";

/// Convert IR conversation messages into the OpenAI Chat Completions
/// `messages[]` array. The system prompt is NOT included here — caller
/// prepends `OpenAIMessage::System { content }` when building the
/// request body.
pub fn ir_messages_to_wire(messages: &[ApiMessage]) -> Result<Vec<OpenAIMessage>, ConvError> {
    let mut out = Vec::with_capacity(messages.len() + 4);
    for msg in messages {
        match msg {
            ApiMessage::User { content } => {
                user_blocks_to_wire(content, &mut out)?;
            }
            ApiMessage::Assistant { content } => {
                out.push(assistant_blocks_to_wire(content)?);
            }
        }
    }
    Ok(out)
}

fn user_blocks_to_wire(blocks: &[Block], out: &mut Vec<OpenAIMessage>) -> Result<(), ConvError> {
    let has_text = blocks
        .iter()
        .any(|b| matches!(b, Block::Text(_) | Block::Image(_)));
    let has_tool_result = blocks.iter().any(|b| matches!(b, Block::ToolResult { .. }));
    if has_text && has_tool_result {
        return Err(ConvError::MixedUserBlocks);
    }
    if has_tool_result {
        // One role:"tool" message per ToolResult, correlated by tool_call_id.
        // The `tool` role cannot carry images, so a media tool's images
        // ride ONE synthetic user message pushed right after the tool
        // messages (tool messages still directly follow the assistant's
        // tool_calls, as the format requires).
        let mut image_parts: Vec<UserPart> = Vec::new();
        for block in blocks {
            if let Block::ToolResult {
                call_id,
                content,
                images,
                ..
            } = block
            {
                out.push(OpenAIMessage::Tool {
                    tool_call_id: call_id.clone(),
                    content: content.clone(),
                });
                if !images.is_empty() {
                    image_parts.push(UserPart::Text {
                        text: format!("Image output of tool call {call_id}:"),
                    });
                    image_parts.extend(images.iter().map(image_part));
                }
            }
        }
        if !image_parts.is_empty() {
            out.push(OpenAIMessage::User {
                content: UserContent::Parts(image_parts),
            });
        }
        return Ok(());
    }
    let has_image = blocks.iter().any(|b| matches!(b, Block::Image(_)));
    if has_image {
        // Vision turn: parts array in IR order (images precede the text).
        let parts: Vec<UserPart> = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text(s) if !s.is_empty() => Some(UserPart::Text { text: s.clone() }),
                Block::Image(img) => Some(image_part(img)),
                _ => None,
            })
            .collect();
        out.push(OpenAIMessage::User {
            content: UserContent::Parts(parts),
        });
        return Ok(());
    }
    // Pure text path. Concatenate all Text blocks (typical: one block).
    let text: String = blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text(s) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    if !text.is_empty() {
        out.push(OpenAIMessage::User {
            content: UserContent::Text(text),
        });
    }
    Ok(())
}

fn assistant_blocks_to_wire(blocks: &[Block]) -> Result<OpenAIMessage, ConvError> {
    let mut text = String::new();
    let mut tool_calls: Vec<OpenAIToolCall> = Vec::new();
    let mut reasoning: Option<String> = None;
    for block in blocks {
        match block {
            Block::Text(s) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(s);
            }
            Block::ToolCall {
                id, name, args, ..
            } => {
                tool_calls.push(OpenAIToolCall {
                    id: id.clone(),
                    call_type: "function".to_string(),
                    function: OpenAIToolCallFunction {
                        name: name.clone(),
                        arguments: serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string()),
                    },
                });
            }
            Block::ToolResult { .. } => {
                return Err(ConvError::AssistantHasToolResult);
            }
            Block::Image(_) => {
                // Never produced on assistant turns; skip rather than
                // invent an unsupported assistant content shape.
            }
            Block::ProviderOpaque(v) => {
                // Extract reasoning content if this opaque is our
                // {"kind":"reasoning","content":"..."} tagged shape.
                if let Some(content) = extract_reasoning_content(v) {
                    if reasoning.is_none() {
                        reasoning = Some(content);
                    } else if let Some(existing) = reasoning.as_mut() {
                        existing.push('\n');
                        existing.push_str(&content);
                    }
                }
            }
        }
    }
    Ok(OpenAIMessage::Assistant {
        content: if text.is_empty() { None } else { Some(text) },
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
        reasoning,
        // Always emit `reasoning` (cookbook primary), never the alias.
        reasoning_content: None,
    })
}

/// Build a `Block::ProviderOpaque` wrapping reasoning content.
pub fn reasoning_block(content: &str) -> Block {
    Block::ProviderOpaque(serde_json::json!({
        "kind": REASONING_KIND,
        "content": content,
    }))
}

/// The reasoning of one model call, out of its blocks: what
/// [`assistant_blocks_to_wire`] would send back for them, one reasoning
/// block a line. None when the call reasoned nothing.
pub fn reasoning_of(blocks: &[Block]) -> Option<String> {
    let parts: Vec<String> = blocks
        .iter()
        .filter_map(|block| match block {
            Block::ProviderOpaque(v) => extract_reasoning_content(v),
            _ => None,
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Extract reasoning content from a `Block::ProviderOpaque` payload.
/// Returns None if the payload is not a reasoning-tagged opaque.
fn extract_reasoning_content(v: &JsonValue) -> Option<String> {
    let kind = v.get("kind").and_then(|k| k.as_str())?;
    if kind != REASONING_KIND {
        return None;
    }
    v.get("content")
        .and_then(|c| c.as_str())
        .map(String::from)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_text_block_round_trips() {
        let messages = vec![ApiMessage::user_text("hello")];
        let wire = ir_messages_to_wire(&messages).unwrap();
        assert_eq!(wire.len(), 1);
        let OpenAIMessage::User { content: UserContent::Text(text) } = &wire[0] else {
            panic!("expected User variant with bare-string content");
        };
        assert_eq!(text, "hello");
    }

    #[test]
    fn user_text_only_serializes_as_bare_string() {
        // Byte lock on the pre-media wire: text-only turns stay a plain
        // JSON string, never the parts array.
        let wire = ir_messages_to_wire(&[ApiMessage::user_text("hello")]).unwrap();
        assert_eq!(
            serde_json::to_string(&wire[0]).unwrap(),
            r#"{"role":"user","content":"hello"}"#
        );
    }

    fn img(name: &str) -> ImageData {
        ImageData {
            media_type: "image/png".into(),
            data_b64: std::sync::Arc::from("AAAA"),
            width: 1,
            height: 1,
            name: name.into(),
        }
    }

    #[test]
    fn user_image_blocks_become_content_parts_with_data_url() {
        let wire =
            ir_messages_to_wire(&[ApiMessage::user_with_images(vec![img("a.png")], "what")])
                .unwrap();
        let v = serde_json::to_value(&wire[0]).unwrap();
        assert_eq!(v["role"], "user");
        let parts = v["content"].as_array().expect("parts array");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "image_url");
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(parts[1]["type"], "text");
        assert_eq!(parts[1]["text"], "what");
    }

    #[test]
    fn tool_result_images_emit_trailing_user_parts_after_tool_messages() {
        let wire = ir_messages_to_wire(&[ApiMessage::user_tool_results(vec![
            Block::ToolResult {
                call_id: "call_1".into(),
                content: "=== image a.png ===".into(),
                is_error: false,
                images: vec![img("a.png")],
            },
            Block::ToolResult {
                call_id: "call_2".into(),
                content: "plain".into(),
                is_error: false,
                images: Vec::new(),
            },
        ])])
        .unwrap();
        // tool, tool, then ONE synthetic user parts message.
        assert_eq!(wire.len(), 3);
        assert!(matches!(&wire[0], OpenAIMessage::Tool { tool_call_id, content } if tool_call_id == "call_1" && content == "=== image a.png ==="));
        assert!(matches!(&wire[1], OpenAIMessage::Tool { tool_call_id, .. } if tool_call_id == "call_2"));
        let v = serde_json::to_value(&wire[2]).unwrap();
        assert_eq!(v["role"], "user");
        let parts = v["content"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "Image output of tool call call_1:");
        assert_eq!(parts[1]["type"], "image_url");
    }

    #[test]
    fn user_tool_results_become_separate_tool_messages() {
        let messages = vec![ApiMessage::user_tool_results(vec![
            Block::ToolResult {
                call_id: "call_1".to_string(),
                content: "result one".to_string(),
                is_error: false,
                images: Vec::new(),
            },
            Block::ToolResult {
                call_id: "call_2".to_string(),
                content: "result two".to_string(),
                is_error: false,
                images: Vec::new(),
            },
        ])];
        let wire = ir_messages_to_wire(&messages).unwrap();
        assert_eq!(wire.len(), 2, "two tool results → two tool messages");
        let OpenAIMessage::Tool {
            tool_call_id,
            content,
        } = &wire[0]
        else {
            panic!("expected Tool variant");
        };
        assert_eq!(tool_call_id, "call_1");
        assert_eq!(content, "result one");
    }

    #[test]
    fn assistant_blocks_with_text_and_tool_call_produce_one_message() {
        let messages = vec![ApiMessage::Assistant {
            content: vec![
                Block::Text("Calling git_status".to_string()),
                Block::ToolCall {
                    id: "call_x".to_string(),
                    name: "git_status".to_string(),
                    args: json!({"path": "."}),
                    provider_opaque: None,
                },
            ],
        }];
        let wire = ir_messages_to_wire(&messages).unwrap();
        assert_eq!(wire.len(), 1);
        let OpenAIMessage::Assistant {
            content,
            tool_calls,
            reasoning,
            ..
        } = &wire[0]
        else {
            panic!("expected Assistant");
        };
        assert_eq!(content.as_deref(), Some("Calling git_status"));
        let calls = tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_x");
        assert_eq!(calls[0].function.name, "git_status");
        // arguments must be a STRING (encoded JSON) on the wire.
        assert_eq!(calls[0].function.arguments, "{\"path\":\".\"}");
        assert!(reasoning.is_none());
    }

    #[test]
    fn reasoning_provider_opaque_round_trips_through_wire() {
        // IR → wire: ProviderOpaque{kind:"reasoning"} → reasoning field.
        let blocks = vec![
            reasoning_block("internal thought process"),
            Block::Text("public answer".to_string()),
        ];
        let messages = vec![ApiMessage::Assistant { content: blocks }];
        let wire = ir_messages_to_wire(&messages).unwrap();
        let OpenAIMessage::Assistant {
            content, reasoning, ..
        } = &wire[0]
        else {
            panic!("expected Assistant");
        };
        assert_eq!(reasoning.as_deref(), Some("internal thought process"));
        assert_eq!(content.as_deref(), Some("public answer"));
    }

    #[test]
    fn non_reasoning_provider_opaque_is_ignored_in_wire_translate() {
        // A foreign-shape ProviderOpaque (not our reasoning tag) just
        // doesn't contribute to the wire — no panic, no leak.
        let blocks = vec![
            Block::ProviderOpaque(json!({"kind": "anthropic_thinking", "signature": "sig"})),
            Block::Text("answer".to_string()),
        ];
        let messages = vec![ApiMessage::Assistant { content: blocks }];
        let wire = ir_messages_to_wire(&messages).unwrap();
        let OpenAIMessage::Assistant {
            content, reasoning, ..
        } = &wire[0]
        else {
            panic!("expected Assistant");
        };
        assert_eq!(reasoning, &None);
        assert_eq!(content.as_deref(), Some("answer"));
    }

    #[test]
    fn tool_call_args_string_round_trip_through_wire() {
        // Round-trip args object → wire string → IR object preserves content.
        let original_args = json!({
            "path": "/embra/workspace",
            "depth": 3,
            "flags": ["--verbose", "--json"]
        });
        let assistant = ApiMessage::Assistant {
            content: vec![Block::ToolCall {
                id: "call_y".to_string(),
                name: "fs_query".to_string(),
                args: original_args.clone(),
                provider_opaque: None,
            }],
        };
        let wire = ir_messages_to_wire(&[assistant]).unwrap();
        let OpenAIMessage::Assistant { tool_calls, .. } = &wire[0] else {
            panic!("expected Assistant");
        };
        let args_str = &tool_calls.as_ref().unwrap()[0].function.arguments;
        // Wire side: arguments is a string-encoded JSON, and decoding the
        // string gives the object back. (The receive side, which does
        // that decoding on accumulated shards, is tested in streaming.rs.)
        assert!(args_str.starts_with('{'));
        let decoded: JsonValue = serde_json::from_str(args_str).unwrap();
        assert_eq!(decoded, original_args);
    }

    #[test]
    fn mixed_user_blocks_error() {
        let msg = ApiMessage::User {
            content: vec![
                Block::Text("hi".to_string()),
                Block::ToolResult {
                    call_id: "call_x".to_string(),
                    content: "r".to_string(),
                    is_error: false,
                    images: Vec::new(),
                },
            ],
        };
        let err = ir_messages_to_wire(&[msg]).unwrap_err();
        assert!(matches!(err, ConvError::MixedUserBlocks));
    }

    // ===========================================================
    // Reasoning lifecycle (Sprint 5 Locked Decision #10) — verifies
    // the cookbook preserve/drop rules for CoT round-trip.
    // ===========================================================

    #[test]
    fn lifecycle_preserve_through_tool_call_iteration() {
        // Cookbook rule (verbatim): "If the last message by the
        // assistant was a tool call of any type, the analysis
        // messages until the previous `final` message should be
        // preserved on subsequent sampling until a `final` message
        // gets issued."
        //
        // The IR mechanism is: the assistant turn carries
        // Block::ProviderOpaque alongside Block::ToolCall, and the
        // loop driver pushes that turn verbatim into the message list
        // for the next iteration's request.
        let assistant_with_reasoning_and_tool = ApiMessage::Assistant {
            content: vec![
                reasoning_block("considering options"),
                Block::ToolCall {
                    id: "call_1".to_string(),
                    name: "git_status".to_string(),
                    args: json!({"path": "."}),
                    provider_opaque: None,
                },
            ],
        };
        let user_tool_result = ApiMessage::user_tool_results(vec![Block::ToolResult {
            call_id: "call_1".to_string(),
            content: "On branch main".to_string(),
            is_error: false,
            images: Vec::new(),
        }]);
        let messages = vec![
            ApiMessage::user_text("status?"),
            assistant_with_reasoning_and_tool,
            user_tool_result,
        ];
        let wire = ir_messages_to_wire(&messages).unwrap();
        // 4 messages on wire: user, assistant (text-empty + reasoning +
        // tool_calls), tool result.
        assert_eq!(wire.len(), 3);
        // Assistant turn carries reasoning verbatim from prior turn.
        let OpenAIMessage::Assistant {
            reasoning,
            tool_calls,
            ..
        } = &wire[1]
        else {
            panic!("expected Assistant");
        };
        assert_eq!(reasoning.as_deref(), Some("considering options"));
        let calls = tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].id, "call_1");
    }

    #[test]
    fn the_reasoning_of_a_call_is_read_out_of_its_blocks_as_it_would_be_sent_back() {
        let call = vec![
            reasoning_block("first thought"),
            Block::Text("an answer".to_string()),
            reasoning_block("second thought"),
            Block::ProviderOpaque(json!({"type": "thinking", "thinking": "another provider's", "signature": "sig"})),
            // A block of another kind is none, whatever it carries under `content`.
            Block::ProviderOpaque(json!({"kind": "summary", "content": "not reasoning"})),
        ];
        assert_eq!(reasoning_of(&call).as_deref(), Some("first thought\nsecond thought"));
        let OpenAIMessage::Assistant { reasoning, .. } = assistant_blocks_to_wire(&call).unwrap() else { panic!("an assistant message") };
        assert_eq!(reasoning, reasoning_of(&call), "the same text the wire carries");
        assert_eq!(reasoning_of(&[Block::Text("an answer".to_string())]), None);
        assert_eq!(reasoning_of(&[reasoning_block("")]), None, "an empty block is none");
    }

    #[test]
    fn lifecycle_drop_after_final_no_reasoning_in_next_user_initiated_turn() {
        // Cookbook rule (verbatim): "After a message to the `final`
        // channel in a subsequent sampling turn all `analysis` messages
        // should be dropped."
        //
        // The IR mechanism is: at session-persistence time, only Text
        // blocks are extracted (response_text() in sessions). On the
        // next user-initiated turn, the persisted history reloads
        // without ProviderOpaque blocks. We simulate this by NOT
        // including the reasoning block in the persisted-and-reloaded
        // assistant turn.
        let prior_persisted_assistant = ApiMessage::Assistant {
            content: vec![Block::Text("answer".to_string())],
            // ^ ProviderOpaque NOT here — was dropped at persistence.
        };
        let new_user_msg = ApiMessage::user_text("follow-up");
        let messages = vec![prior_persisted_assistant, new_user_msg];
        let wire = ir_messages_to_wire(&messages).unwrap();
        // No reasoning field on the prior assistant — round-trip through
        // persistence drops it as the cookbook requires.
        let OpenAIMessage::Assistant { reasoning, .. } = &wire[0] else {
            panic!("expected Assistant");
        };
        assert!(
            reasoning.is_none(),
            "reasoning must NOT appear on next user-initiated turn"
        );
    }

    #[test]
    fn lifecycle_multi_iteration_concatenates_reasoning_within_turn() {
        // Within a single user turn that spans multiple tool-use
        // iterations, the assistant emits reasoning at each iteration.
        // Each iteration's AssistantTurn carries its OWN reasoning
        // ProviderOpaque, and the loop driver replays them sequentially
        // (NOT concatenated into one block). This preserves the
        // model-emitted boundaries.
        let messages = vec![
            ApiMessage::user_text("multi-step"),
            ApiMessage::Assistant {
                content: vec![
                    reasoning_block("step 1: need to check status"),
                    Block::ToolCall {
                        id: "call_1".to_string(),
                        name: "git_status".to_string(),
                        args: json!({}),
                        provider_opaque: None,
                    },
                ],
            },
            ApiMessage::user_tool_results(vec![Block::ToolResult {
                call_id: "call_1".to_string(),
                content: "clean".to_string(),
                is_error: false,
                images: Vec::new(),
            }]),
            ApiMessage::Assistant {
                content: vec![
                    reasoning_block("step 2: now check log"),
                    Block::ToolCall {
                        id: "call_2".to_string(),
                        name: "git_log".to_string(),
                        args: json!({}),
                        provider_opaque: None,
                    },
                ],
            },
        ];
        let wire = ir_messages_to_wire(&messages).unwrap();
        let OpenAIMessage::Assistant {
            reasoning: r1, ..
        } = &wire[1]
        else {
            panic!("expected Assistant at idx 1");
        };
        let OpenAIMessage::Assistant {
            reasoning: r2, ..
        } = &wire[3]
        else {
            panic!("expected Assistant at idx 3");
        };
        // Each iteration's reasoning is preserved verbatim, NOT
        // concatenated into a single block.
        assert_eq!(r1.as_deref(), Some("step 1: need to check status"));
        assert_eq!(r2.as_deref(), Some("step 2: now check log"));
    }

    #[test]
    fn lifecycle_reasoning_never_emitted_to_user_via_text_field() {
        // Defensive: even if a translator bug accidentally pushed
        // reasoning into the visible content path, this round-trip
        // test asserts it lands in `reasoning`, NOT `content`.
        let assistant = ApiMessage::Assistant {
            content: vec![
                reasoning_block("private CoT"),
                Block::Text("public answer".to_string()),
            ],
        };
        let wire = ir_messages_to_wire(&[assistant]).unwrap();
        let OpenAIMessage::Assistant {
            content, reasoning, ..
        } = &wire[0]
        else {
            panic!("expected Assistant");
        };
        assert_eq!(content.as_deref(), Some("public answer"));
        assert_eq!(reasoning.as_deref(), Some("private CoT"));
        // The visible content must NEVER contain the CoT text.
        assert!(!content.as_deref().unwrap_or("").contains("private CoT"));
    }
}
