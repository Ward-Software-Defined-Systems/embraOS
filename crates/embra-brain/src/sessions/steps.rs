//! A turn's tool steps: saved as they were sent, read back the same.
//!
//! A turn that runs tools is several messages on the wire: what the model
//! wrote in a call, what its tools answered, what it wrote next, and so on
//! to its last words. Saved as those last words and the remarks before
//! them joined into one text, the turn comes back in every later prompt as
//! a reply the model wrote without a single read behind it, and after
//! enough of them a model writes its next report the same way, call ids
//! and all (33 such reports between 2026-12-20 and 2026-12-23, from five
//! models). It also comes back as another text than the one a model server
//! kept of the turn's last request, so a local server reads the turn again
//! instead of resuming from it.
//!
//! So a turn that ran tools is saved with its steps ([`of_turn`]) and read
//! back as them ([`to_api`]): the model calls and the tools' answers, in
//! order, as the turn's own requests carried them. What a provider attached
//! to a call for itself (a thinking block, a signature, an encrypted
//! reasoning item) is that provider's for the turn it was made in and is
//! not kept: every provider takes an earlier turn's calls without it. A
//! tool's images are not kept either: they are in the MEDIA store, and a
//! later turn that wants one asks for it again.

use crate::brain::{ModelStep, Part, Step, ToolAnswer};
use crate::provider::ir::{ApiMessage, Block};
use crate::provider::openai_compat::conv::{reasoning_block, reasoning_of};

/// The steps a turn is saved with, from its own messages: the ones after
/// the operator's, as the turn's requests carried them, with the last model
/// call's at the end. `None` for a turn that ran no tool, which is saved as
/// its text alone, and for a list that is not model call and answers in
/// turn (a call a pause resumed): such a turn is saved as before.
///
/// `keeps_reasoning`: each call's reasoning is kept with it, for a model
/// that is sent the reasoning of earlier turns back. `closing` stands as
/// the last call's text where the model wrote none: no provider takes a
/// message without content, and nothing was sent after it.
///
/// The last call's own tool calls are left out: they were not run (the
/// reply ended at its length, or the iteration cap ended the turn), and a
/// call without its answer is refused by every provider.
///
/// `recorded` gives a call's arguments as every record of a call carries
/// them (`tool_calls::arguments_for_record`: a credential header masked, a
/// stored secret replaced by its kind). The answers need none: a tool's
/// output had the stored secrets taken out before the model was sent it.
pub fn of_turn(own: &[ApiMessage], keeps_reasoning: bool, closing: &str, recorded: &dyn Fn(&serde_json::Value) -> serde_json::Value) -> Option<Vec<Step>> {
    // A model call, then answers and a model call for every round of tools.
    if own.len() < 3 || own.len().is_multiple_of(2) {
        return None;
    }
    let last = own.len() - 1;
    let mut steps = Vec::with_capacity(own.len());
    // The ids the model call before asked for, in its order.
    let mut asked: Vec<&str> = Vec::new();
    for (at, message) in own.iter().enumerate() {
        match (at % 2, message) {
            (0, ApiMessage::Assistant { content }) => {
                let mut step = ModelStep { reasoning: reasoning_of(content).filter(|_| keeps_reasoning), parts: Vec::new() };
                asked.clear();
                for block in content {
                    match block {
                        Block::Text(text) => step.parts.push(Part::Text(text.clone())),
                        Block::ToolCall { id, name, args, .. } if at < last => {
                            asked.push(id);
                            step.parts.push(Part::Call { id: id.clone(), name: name.clone(), args: recorded(args) });
                        }
                        Block::ToolCall { .. } | Block::ProviderOpaque(_) | Block::Image(_) => {}
                        Block::ToolResult { .. } => return None,
                    }
                }
                if at < last && asked.is_empty() {
                    return None;
                }
                if at == last && !says_something(&step) {
                    step.parts.push(Part::Text(closing.to_string()));
                }
                steps.push(Step::Model(step));
            }
            (1, ApiMessage::User { content }) => {
                let mut answers = Vec::with_capacity(content.len());
                for block in content {
                    let Block::ToolResult { call_id, content, is_error, .. } = block else {
                        return None;
                    };
                    answers.push(ToolAnswer { id: call_id.clone(), content: content.clone(), is_error: *is_error });
                }
                // One answer a call, in the calls' order, and no other.
                if !answers.iter().map(|answer| answer.id.as_str()).eq(asked.iter().copied()) {
                    return None;
                }
                steps.push(Step::Tools(answers));
            }
            _ => return None,
        }
    }
    Some(steps)
}

fn says_something(step: &ModelStep) -> bool {
    step.parts.iter().any(|part| matches!(part, Part::Text(text) if !text.trim().is_empty()))
}

/// How many messages a stored message is read back as: its steps, or one.
pub fn messages_of(stored: &crate::brain::Message) -> usize {
    read_as(stored).map_or(1, <[Step]>::len)
}

/// The steps a stored message is read back as; none for an operator's
/// message, for a turn without them and for a list that is empty.
pub fn read_as(stored: &crate::brain::Message) -> Option<&[Step]> {
    stored.steps.as_deref().filter(|steps| stored.role == "assistant" && !steps.is_empty())
}

/// A turn's saved steps as the messages they were: every model call with
/// its text and its tool calls, every answer under the id of its call.
/// The calls' reasoning is put back by `media::replay::put_back_reasoning`,
/// for a model that reads it.
pub fn to_api(steps: &[Step]) -> Vec<ApiMessage> {
    steps
        .iter()
        .map(|step| match step {
            Step::Model(model) => ApiMessage::assistant_blocks(
                model
                    .parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => Block::Text(text.clone()),
                        Part::Call { id, name, args } => Block::ToolCall { id: id.clone(), name: name.clone(), args: args.clone(), provider_opaque: None },
                    })
                    .collect(),
            ),
            Step::Tools(answers) => ApiMessage::user_tool_results(
                answers
                    .iter()
                    .map(|answer| Block::ToolResult { call_id: answer.id.clone(), content: answer.content.clone(), is_error: answer.is_error, images: Vec::new() })
                    .collect(),
            ),
        })
        .collect()
}

/// A model step's reasoning as the block it was sent back in; none where
/// the step kept none.
pub fn reasoning_of_step(step: &Step) -> Option<Block> {
    match step {
        Step::Model(ModelStep { reasoning: Some(reasoning), .. }) if !reasoning.trim().is_empty() => Some(reasoning_block(reasoning)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::openai_compat::conv::ir_messages_to_wire;
    use serde_json::json;

    fn call(id: &str, name: &str, args: serde_json::Value) -> Block {
        Block::ToolCall { id: id.into(), name: name.into(), args, provider_opaque: Some(json!({"type": "thinking", "thinking": "", "signature": "c2ln"})) }
    }

    fn answer(id: &str, content: &str) -> Block {
        Block::ToolResult { call_id: id.into(), content: content.into(), is_error: false, images: Vec::new() }
    }

    /// A turn of two rounds of tools, as its requests carried it.
    fn turn() -> Vec<ApiMessage> {
        vec![
            ApiMessage::assistant_blocks(vec![
                reasoning_block("Two reads first."),
                Block::Text("Reading tide.rs and confirming HEAD.".into()),
                call("call_a1b2c3d4", "file_read", json!({"path": "/embra/workspace/tide.rs"})),
                call("call_e5f6g7h8", "git_log", json!({"limit": 1, "repo": "harbor"})),
            ]),
            ApiMessage::user_tool_results(vec![
                answer("call_a1b2c3d4", "=== tide.rs (1214 bytes) ===\npub const TIDE_LIMIT: u32 = 37;"),
                Block::ToolResult { call_id: "call_e5f6g7h8".into(), content: "no such repository".into(), is_error: true, images: Vec::new() },
            ]),
            ApiMessage::assistant_blocks(vec![reasoning_block("The log failed. The trace next."), Block::Text("tide.rs is in hand.".into()), call("call_i9j0k1l2", "turn_trace", json!({}))]),
            ApiMessage::user_tool_results(vec![answer("call_i9j0k1l2", "[]")]),
            ApiMessage::assistant_blocks(vec![reasoning_block("Report."), Block::Text("tide.rs is 1,214 bytes (call_a1b2c3d4).".into())]),
        ]
    }

    /// The arguments as the model wrote them: no secret is stored here.
    fn as_sent(args: &serde_json::Value) -> serde_json::Value {
        args.clone()
    }

    fn wire(messages: &[ApiMessage]) -> serde_json::Value {
        serde_json::to_value(ir_messages_to_wire(messages).expect("a wire form")).expect("JSON")
    }

    /// The saved steps read back as the messages the turn's requests
    /// carried, byte for byte on the local servers' wire: with each call's
    /// reasoning for a model that is sent it back, and without for another,
    /// which was sent it within the turn and is sent none after it.
    #[test]
    fn a_turns_steps_read_back_as_the_messages_its_requests_carried() {
        let sent = turn();
        let steps = of_turn(&sent, true, "unused", &as_sent).expect("a turn that ran tools has steps");
        assert_eq!(steps.len(), 5);
        let mut back = to_api(&steps);
        for (message, step) in back.iter_mut().zip(&steps) {
            if let (ApiMessage::Assistant { content }, Some(reasoning)) = (message, reasoning_of_step(step)) {
                content.insert(0, reasoning);
            }
        }
        assert_eq!(wire(&back), wire(&sent), "as it was sent");

        let without = to_api(&of_turn(&sent, false, "unused", &as_sent).unwrap());
        let wire_without = wire(&without);
        for message in wire_without.as_array().unwrap() {
            assert!(message.get("reasoning").is_none(), "no reasoning is kept for a model that is sent none: {message}");
        }
        assert_eq!(wire_without[0]["tool_calls"], wire(&sent)[0]["tool_calls"], "the calls are the same");
        assert_eq!(wire_without[1], wire(&sent)[1], "and so are the answers");
    }

    /// What a provider attached to a call for itself is not kept, and a
    /// failed call keeps its mark.
    #[test]
    fn a_call_is_kept_without_its_providers_state_and_a_failed_answer_with_its_mark() {
        let steps = of_turn(&turn(), false, "unused", &as_sent).unwrap();
        let json = serde_json::to_value(&steps).unwrap();
        assert!(!json.to_string().contains("c2ln"), "no signature is stored: {json}");
        assert_eq!(json[0]["model"]["parts"][1], json!({"call": {"id": "call_a1b2c3d4", "name": "file_read", "args": {"path": "/embra/workspace/tide.rs"}}}));
        assert_eq!(json[1]["tools"][0], json!({"id": "call_a1b2c3d4", "content": "=== tide.rs (1214 bytes) ===\npub const TIDE_LIMIT: u32 = 37;"}), "a call that worked carries no mark");
        assert_eq!(json[1]["tools"][1], json!({"id": "call_e5f6g7h8", "content": "no such repository", "is_error": true}));
        let back: Vec<Step> = serde_json::from_value(json).unwrap();
        assert_eq!(back, steps, "and reads back as it was written");
        for message in to_api(&back) {
            for block in message.content() {
                if let Block::ToolCall { provider_opaque, .. } = block {
                    assert!(provider_opaque.is_none());
                }
            }
        }
    }

    /// A call's arguments are kept as every record of a call keeps them:
    /// what the caller's mask makes of them. A credential the model passed
    /// in a header, or a stored secret it wrote into an argument, is not
    /// saved with the turn and is not sent again with it.
    #[test]
    fn a_calls_arguments_are_kept_as_a_record_keeps_them() {
        let secrets = {
            let mut set = embra_tools_core::SecretSet::new();
            set.add("a stored token", "kestrel-made-up-secret");
            set
        };
        let sent = vec![
            ApiMessage::assistant_blocks(vec![call(
                "call_h1",
                "http_request",
                json!({"url": "https://example.test/x", "headers": {"Authorization": "Bearer made-up-for-this-test"}, "body": "the token is kestrel-made-up-secret"}),
            )]),
            ApiMessage::user_tool_results(vec![answer("call_h1", "refused: the input holds a stored secret")]),
            ApiMessage::assistant_blocks(vec![Block::Text("It was refused.".into())]),
        ];
        let steps = of_turn(&sent, false, "unused", &|args| crate::tool_calls::arguments_for_record(args, &secrets)).unwrap();
        let stored = serde_json::to_string(&steps).unwrap();
        assert!(!stored.contains("kestrel-made-up-secret") && !stored.contains("made-up-for-this-test"), "{stored}");
        assert!(stored.contains("[a stored token redacted]"), "the secret's kind stands in its place: {stored}");
        assert!(stored.contains("https://example.test/x"), "what is no secret is kept: {stored}");
    }

    /// A turn that ran no tool has no steps: it is saved as its text, as
    /// it always was.
    #[test]
    fn a_turn_that_ran_no_tool_has_no_steps() {
        assert_eq!(of_turn(&[ApiMessage::assistant_blocks(vec![Block::Text("Four.".into())])], true, "unused", &as_sent), None);
        assert_eq!(of_turn(&[], true, "unused", &as_sent), None);
    }

    /// A call is never kept without its answer. The last model call's own
    /// tool calls were not run and are left out; a list in which an earlier
    /// call has no answer, an answer has no call, or two model calls follow
    /// each other is not kept as steps at all.
    #[test]
    fn a_call_is_never_kept_without_its_answer() {
        let mut ended_at_its_length = turn();
        ended_at_its_length[4] = ApiMessage::assistant_blocks(vec![Block::Text("One more read".into()), call("call_m3n4o5p6", "file_read", json!({"path": "/x"}))]);
        let steps = of_turn(&ended_at_its_length, false, "unused", &as_sent).expect("the turn keeps its finished steps");
        assert_eq!(steps[4], Step::Model(ModelStep { reasoning: None, parts: vec![Part::Text("One more read".into())] }));

        let mut unanswered = turn();
        unanswered[1] = ApiMessage::user_tool_results(vec![answer("call_a1b2c3d4", "x")]);
        assert_eq!(of_turn(&unanswered, false, "unused", &as_sent), None, "a call without its answer");
        let mut uncalled = turn();
        uncalled[3] = ApiMessage::user_tool_results(vec![answer("call_i9j0k1l2", "[]"), answer("call_zzzzzzzz", "?")]);
        assert_eq!(of_turn(&uncalled, false, "unused", &as_sent), None, "an answer without its call");
        let mut reordered = turn();
        reordered[1] = ApiMessage::user_tool_results(vec![answer("call_e5f6g7h8", "y"), answer("call_a1b2c3d4", "x")]);
        assert_eq!(of_turn(&reordered, false, "unused", &as_sent), None, "the answers in another order than they were sent in");
        let resumed = vec![
            ApiMessage::assistant_blocks(vec![Block::Text("Paused.".into())]),
            ApiMessage::assistant_blocks(vec![Block::Text("Resumed.".into())]),
            ApiMessage::assistant_blocks(vec![Block::Text("Done.".into())]),
        ];
        assert_eq!(of_turn(&resumed, false, "unused", &as_sent), None, "two model calls in a row");
        let mut words_between = turn();
        words_between[1] = ApiMessage::user_text("an operator's message where the answers belong");
        assert_eq!(of_turn(&words_between, false, "unused", &as_sent), None);
        assert_eq!(of_turn(&turn()[..4], false, "unused", &as_sent), None, "a list that ends on the tools' answers");
    }

    /// A last call that said nothing is read back with the closing words in
    /// its place: no provider takes a message without content.
    #[test]
    fn a_last_call_that_said_nothing_is_read_back_with_the_closing_words() {
        let mut silent = turn();
        silent[4] = ApiMessage::assistant_blocks(vec![reasoning_block("All of it stays in here."), Block::Text("  \n".into())]);
        let steps = of_turn(&silent, true, "[tool calls: file_read, git_log, turn_trace]", &as_sent).unwrap();
        let Step::Model(last) = &steps[4] else { panic!("a model step") };
        assert_eq!(last.parts.last(), Some(&Part::Text("[tool calls: file_read, git_log, turn_trace]".into())));
        assert_eq!(last.reasoning.as_deref(), Some("All of it stays in here."));
        let spoken = of_turn(&turn(), true, "never used", &as_sent).unwrap();
        assert!(!serde_json::to_string(&spoken).unwrap().contains("never used"), "a last call that spoke keeps its own words alone");
    }

    /// A stored message is read back as its steps only where it is an
    /// assistant's and holds some.
    #[test]
    fn only_an_assistants_message_with_steps_is_read_back_as_them() {
        let steps = of_turn(&turn(), false, "unused", &as_sent);
        let with = crate::brain::Message::assistant("tide.rs is 1,214 bytes (call_a1b2c3d4).").with_steps(steps.clone());
        assert_eq!(messages_of(&with), 5);
        assert_eq!(messages_of(&crate::brain::Message::assistant("Four.")), 1);
        assert_eq!(messages_of(&crate::brain::Message::assistant("Four.").with_steps(Some(Vec::new()))), 1, "an empty list is none");
        let mut operators = crate::brain::Message::user("hello");
        operators.steps = steps;
        assert_eq!(messages_of(&operators), 1, "an operator's message has none, whatever the field holds");
    }
}
