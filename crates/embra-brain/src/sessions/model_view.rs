//! What the model sees of a session's history.
//!
//! A session's history is persisted as the operator's words and the
//! assistant's words, one message each. A turn the operator stopped
//! before any text arrived has no words of the assistant's, so
//! `final_assistant_text` (`grpc_service.rs`) writes
//! [`OPERATOR_STOP_MARKER`] in their place: the replay and the session
//! tools show the stop where it happened.
//!
//! Handed to the model in the assistant's slot, that marker reads as a
//! reply of its own. On 2026-10-15, after two stops in a row on short
//! prompts, Gemini 4 Argon answered the next four prompts with the
//! marker itself (six output tokens, no thinking, no tool call): the
//! pattern "short prompt, then `(turn stopped by operator)`" stood in
//! its context twice, and it completed it. So the model never sees the
//! marker as an assistant message: [`fold_stopped_turns`] runs over
//! every message list the brain assembles and folds a no-text stop into
//! the operator's next message as [`OPERATOR_STOP_NOTE`], between the
//! operator's two messages. Those two messages become one, so the roles
//! keep alternating (Gemini requires it), and the fold leaves one text
//! block per run of text (the OpenAI-compat path joins a turn's text
//! blocks with nothing). A stop that cut a reply mid-text keeps the
//! assistant's words and their suffix: those are its words.
//!
//! A turn whose model call failed before any text had arrived leaves a
//! marker alone in the same slot, and is folded the same way, with a note
//! of its own. [`BARE_MARKERS`] is the list: a marker is matched whole,
//! so none of them carries a variable part, and each is one more string a
//! model could take for a reply of its own if it were shown as one.
//!
//! The stored history does not change; only what the model reads does.

use crate::provider::ir::{ApiMessage, Block};

/// The assistant text persisted for a turn the operator stopped before
/// any text had arrived. `final_assistant_text` writes it; the console
/// and the mobile chat replay it as the assistant's row.
pub const OPERATOR_STOP_MARKER: &str = "(turn stopped by operator)";

/// What the model reads in the operator's next message in place of the
/// marker. "The message above" is the operator's message the stopped
/// turn was answering; the note sits right under it.
pub const OPERATOR_STOP_NOTE: &str =
    "[Your reply to the message above was stopped by the operator before you had written anything.]";

/// The assistant text persisted for a turn whose model call failed before
/// any text had arrived: a request refused or lost, a server that sent
/// nothing for the whole wait, a stream that broke. `final_assistant_text`
/// writes it. What the server said is in the console and the log, never
/// here: a marker with a variable part could not be matched whole.
pub const CALL_FAILED_MARKER: &str = "(turn interrupted by a failed model call)";

/// What follows the text of a turn whose model call failed later, in the
/// assistant's own slot, as a stop's suffix does.
pub const CALL_FAILED_SUFFIX: &str = "(response interrupted by a failed model call)";

/// What the model reads in the operator's next message in place of
/// [`CALL_FAILED_MARKER`]. The turn's tool calls are on record whether or
/// not a word was written.
pub const CALL_FAILED_NOTE: &str =
    "[Your reply to the message above was cut by a failed model call before you had written anything. Tool calls of that turn may have run; turn_trace shows them.]";

/// The assistant text a turn is saved with when the process ended while
/// it was running, before any text: a reboot, a restart of the brain, the
/// power. `open_turn::recover` writes it at the next boot.
pub const RESTART_MARKER: &str = "(turn interrupted by an embraOS restart)";

/// What follows the text such a turn had.
pub const RESTART_SUFFIX: &str = "(response interrupted by an embraOS restart)";

/// What the model reads in the operator's next message in place of
/// [`RESTART_MARKER`]. A tool call that was running when the process ended
/// left no record.
pub const RESTART_NOTE: &str =
    "[Your reply to the message above was cut by a restart of embraOS before you had written anything. Tool calls of that turn may have run; turn_trace shows the ones that finished.]";

/// The marker a failed continuation left until the turn loop wrote
/// [`CALL_FAILED_MARKER`]: after the turn's text, or alone when the turn
/// had none. No code writes it any more; histories hold it.
pub const STREAM_FAILED_MARKER: &str = "(turn ended by a provider error; see the error above)";

/// What the model reads in place of [`STREAM_FAILED_MARKER`] standing
/// alone.
pub const STREAM_FAILED_NOTE: &str =
    "[Your reply to the message above was cut by a provider error before you had written anything. Tool calls of that turn may have run; turn_trace shows them.]";

/// The assistant text of a turn the provider declined before any text: a
/// refusal, or a prompt it blocked. `final_assistant_text` writes it, as it
/// does the next.
pub const REFUSED_MARKER: &str = "(request declined by provider: refusal)";

/// What the model reads in the operator's next message in place of
/// [`REFUSED_MARKER`].
pub const REFUSED_NOTE: &str = "[Your reply to the message above was declined by the provider before you had written anything.]";

/// The assistant text of a turn that ended without a word and without a
/// tool call.
pub const NO_RESPONSE_MARKER: &str = "(no response)";

/// What the model reads in the operator's next message in place of
/// [`NO_RESPONSE_MARKER`]. The model ended such a turn, or its length or the
/// provider did.
pub const NO_RESPONSE_NOTE: &str = "[Your reply to the message above came without a word.]";

/// The assistant text of an answer of Learning Mode's that was the phase's
/// marker alone (`learning_turn_outcome`).
pub const PHASE_COMPLETE_MARKER: &str = "(phase complete)";

/// What the model reads in the next message in place of
/// [`PHASE_COMPLETE_MARKER`].
pub const PHASE_COMPLETE_NOTE: &str = "[You completed that phase in reply to the message above, without a word beside it.]";

/// Every marker that can stand alone in the assistant's slot, with the
/// note the model reads in its place.
const BARE_MARKERS: &[(&str, &str)] = &[
    (REFUSED_MARKER, REFUSED_NOTE),
    (NO_RESPONSE_MARKER, NO_RESPONSE_NOTE),
    (PHASE_COMPLETE_MARKER, PHASE_COMPLETE_NOTE),
    (OPERATOR_STOP_MARKER, OPERATOR_STOP_NOTE),
    (CALL_FAILED_MARKER, CALL_FAILED_NOTE),
    (RESTART_MARKER, RESTART_NOTE),
    (STREAM_FAILED_MARKER, STREAM_FAILED_NOTE),
];

/// Whether `text` is one of the markers and no word of the assistant's.
pub fn is_a_marker(text: &str) -> bool {
    BARE_MARKERS.iter().any(|(marker, _)| *marker == text.trim())
}

/// Fold every turn that ended without a word of the assistant's (a stop, a
/// failed model call) into the operator's next message.
///
/// `operator A, marker, operator B` becomes the one operator message
/// `A, note, B`. Two such turns in a row fold into one message with two
/// notes. A marker that is the last message, or that does not sit
/// between two operator messages, stays as it is: the roles must keep
/// alternating, and the brain never sends a list that does not end on
/// the operator's own turn.
pub fn fold_stopped_turns(messages: Vec<ApiMessage>) -> Vec<ApiMessage> {
    let mut out: Vec<ApiMessage> = Vec::with_capacity(messages.len());
    for message in messages {
        let content = match message {
            ApiMessage::User { content } => content,
            other => {
                out.push(other);
                continue;
            }
        };
        let n = out.len();
        let note = if n >= 2 && matches!(out[n - 2], ApiMessage::User { .. }) {
            bare_marker_note(&out[n - 1])
        } else {
            None
        };
        let Some(note) = note else {
            out.push(ApiMessage::User { content });
            continue;
        };
        let marker = out.pop();
        match out.pop() {
            Some(ApiMessage::User { content: before }) => {
                out.push(ApiMessage::User { content: merge(before, note, content) });
            }
            // `foldable` checked this message; kept total rather than
            // panicking in a turn.
            other => {
                out.extend(other);
                out.extend(marker);
                out.push(ApiMessage::User { content });
            }
        }
    }
    out
}

/// The note for an assistant message that is one of the markers and
/// nothing else but the reasoning that was kept of its turn
/// (`media::replay::put_back_reasoning`); `None` for any other message.
fn bare_marker_note(message: &ApiMessage) -> Option<&'static str> {
    let ApiMessage::Assistant { content } = message else {
        return None;
    };
    let mut said = content.iter().filter(|block| !matches!(block, Block::ProviderOpaque(_)));
    let (Some(Block::Text(text)), None) = (said.next(), said.next()) else {
        return None;
    };
    let text = text.trim();
    BARE_MARKERS.iter().find(|(marker, _)| *marker == text).map(|(_, note)| *note)
}

/// `before`, the note, `after`, with adjacent text blocks joined by a
/// blank line: one text block per run; images and their labels stay
/// where they were.
fn merge(before: Vec<Block>, note: &str, after: Vec<Block>) -> Vec<Block> {
    let note = std::iter::once(Block::Text(note.to_string()));
    let mut out: Vec<Block> = Vec::with_capacity(before.len() + after.len() + 1);
    for block in before.into_iter().chain(note).chain(after) {
        if let Block::Text(text) = &block
            && let Some(Block::Text(last)) = out.last_mut()
        {
            last.push_str("\n\n");
            last.push_str(text);
            continue;
        }
        out.push(block);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ir::ImageData;
    use std::sync::Arc;

    fn user(text: &str) -> ApiMessage {
        ApiMessage::user_text(text)
    }

    fn assistant(text: &str) -> ApiMessage {
        ApiMessage::Assistant { content: vec![Block::Text(text.to_string())] }
    }

    fn marker() -> ApiMessage {
        assistant(OPERATOR_STOP_MARKER)
    }

    fn texts(m: &ApiMessage) -> Vec<&str> {
        m.content()
            .iter()
            .filter_map(|b| match b {
                Block::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A turn that reasoned and ended without a word keeps its reasoning
    /// for a model that is sent it back: the marker beside it is a marker.
    #[test]
    fn a_marker_beside_the_reasoning_of_its_turn_is_folded_as_one_alone() {
        let reasoned = ApiMessage::Assistant { content: vec![Block::ProviderOpaque(serde_json::json!({"reasoning": "hm"})), Block::Text(NO_RESPONSE_MARKER.to_string())] };
        let out = fold_stopped_turns(vec![user("Are you there?"), reasoned, user("And now?")]);
        assert_eq!(out.len(), 1);
        assert_eq!(texts(&out[0]), [format!("Are you there?\n\n{NO_RESPONSE_NOTE}\n\nAnd now?")]);
        // A reply of the model's own beside its reasoning stays.
        let replied = ApiMessage::Assistant { content: vec![Block::ProviderOpaque(serde_json::json!({"reasoning": "hm"})), Block::Text("Yes.".to_string())] };
        assert_eq!(fold_stopped_turns(vec![user("Are you there?"), replied, user("And now?")]).len(), 3);
    }

    #[test]
    fn a_stop_without_text_is_told_in_the_operators_next_message() {
        let out = fold_stopped_turns(vec![user("Run a slow tool"), marker(), user("Ok, try again")]);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], ApiMessage::User { .. }));
        let expected = format!("Run a slow tool\n\n{OPERATOR_STOP_NOTE}\n\nOk, try again");
        assert_eq!(texts(&out[0]), vec![expected.as_str()]);
    }

    /// A model that reads a marker in its own place answers with it. Each
    /// that stands there alone is told in the next message instead: what a
    /// turn was declined with, what an empty one was saved as, and a phase of
    /// Learning Mode's that ended with its marker alone.
    #[test]
    fn no_marker_that_stands_alone_is_read_as_a_reply() {
        use crate::provider::ir::{EarlyStopReason, TurnOutcome};
        let of_the_turn = |outcome| crate::grpc_service::final_assistant_text("", &[], outcome);
        for (marker, note) in [
            (of_the_turn(TurnOutcome::EarlyStop(EarlyStopReason::Refusal)), REFUSED_NOTE),
            (of_the_turn(TurnOutcome::EarlyStop(EarlyStopReason::PromptBlocked)), REFUSED_NOTE),
            (of_the_turn(TurnOutcome::EndTurn), NO_RESPONSE_NOTE),
            (PHASE_COMPLETE_MARKER.to_string(), PHASE_COMPLETE_NOTE),
        ] {
            let out = fold_stopped_turns(vec![user("A"), assistant(&marker), user("B")]);
            assert_eq!(out.len(), 1, "{marker}");
            assert_eq!(texts(&out[0]), [format!("A\n\n{note}\n\nB")]);
            assert!(!note.contains(marker.trim_matches(['(', ')'])), "the note does not repeat it: {note}");
        }
    }

    #[test]
    fn two_stops_in_a_row_fold_into_one_message_with_two_notes() {
        let out = fold_stopped_turns(vec![user("A"), marker(), user("B"), marker(), user("C")]);
        assert_eq!(out.len(), 1);
        let expected = format!("A\n\n{OPERATOR_STOP_NOTE}\n\nB\n\n{OPERATOR_STOP_NOTE}\n\nC");
        assert_eq!(texts(&out[0]), vec![expected.as_str()]);
    }

    #[test]
    fn a_stop_that_cut_a_reply_keeps_the_assistants_words() {
        let partial = "Here is what I found\n\n(response interrupted by operator stop)";
        let out = fold_stopped_turns(vec![user("A"), assistant(partial), user("B")]);
        assert_eq!(out.len(), 3);
        assert_eq!(texts(&out[1]), vec![partial]);
    }

    #[test]
    fn a_marker_with_no_operator_message_after_it_stays() {
        let out = fold_stopped_turns(vec![user("A"), marker()]);
        assert_eq!(out.len(), 2);
        assert!(bare_marker_note(&out[1]).is_some());
    }

    #[test]
    fn a_marker_that_does_not_follow_an_operator_message_stays() {
        let out = fold_stopped_turns(vec![marker(), user("A")]);
        assert_eq!(out.len(), 2);
        assert!(bare_marker_note(&out[0]).is_some());
        let out = fold_stopped_turns(vec![user("A"), assistant("hi"), marker(), user("B")]);
        assert_eq!(out.len(), 4);
        assert!(bare_marker_note(&out[2]).is_some());
    }

    #[test]
    fn the_fold_changes_nothing_without_a_marker() {
        let out = fold_stopped_turns(vec![user("A"), assistant("hi"), user("B")]);
        assert_eq!(out.len(), 3);
        assert_eq!(texts(&out[0]), vec!["A"]);
        assert_eq!(texts(&out[1]), vec!["hi"]);
        assert_eq!(texts(&out[2]), vec!["B"]);
    }

    #[test]
    fn the_merged_turn_keeps_its_images_and_one_text_block_per_run() {
        let img = ImageData {
            media_type: "image/png".into(),
            data_b64: Arc::from("AAAA"),
            width: 1,
            height: 1,
            name: "a.png".into(),
        };
        let out = fold_stopped_turns(vec![
            user("A"),
            marker(),
            ApiMessage::user_with_images(vec![img], "look"),
        ]);
        assert_eq!(out.len(), 1);
        let blocks = out[0].content();
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        let lead = format!("A\n\n{OPERATOR_STOP_NOTE}");
        assert!(matches!(&blocks[0], Block::Text(t) if *t == lead));
        assert!(matches!(blocks[1], Block::Image(_)));
        assert!(matches!(&blocks[2], Block::Text(t) if t == "look"));
        // Never two text blocks side by side: the OpenAI-compat path
        // joins them with nothing.
        assert!(!blocks.windows(2).any(|w| matches!(w, [Block::Text(_), Block::Text(_)])));
    }

    /// A turn whose model call failed before any text leaves its marker
    /// alone in the assistant's slot, where a model reads it as a reply of
    /// its own (the header's incident). It is told as a note, like a stop;
    /// after text the suffix stays the assistant's.
    #[test]
    fn a_turn_cut_by_a_failed_call_before_any_text_is_told_in_the_operators_next_message() {
        let out = fold_stopped_turns(vec![
            user("Read the three files"),
            assistant(CALL_FAILED_MARKER),
            user("What happened?"),
        ]);
        assert_eq!(out.len(), 1);
        let expected = format!("Read the three files\n\n{CALL_FAILED_NOTE}\n\nWhat happened?");
        assert_eq!(texts(&out[0]), vec![expected.as_str()]);

        let partial = format!("I have read two of them.\n\n{CALL_FAILED_SUFFIX}");
        let out = fold_stopped_turns(vec![user("A"), assistant(&partial), user("B")]);
        assert_eq!(out.len(), 3);
        assert_eq!(texts(&out[1]), vec![partial.as_str()]);
    }

    /// A turn the process did not live to finish, written at the next
    /// boot: its marker alone is told as a note like the others.
    #[test]
    fn a_turn_cut_by_a_restart_before_any_text_is_told_in_the_operators_next_message() {
        let out = fold_stopped_turns(vec![user("Read the three files"), assistant(RESTART_MARKER), user("Hello?")]);
        assert_eq!(out.len(), 1);
        let expected = format!("Read the three files\n\n{RESTART_NOTE}\n\nHello?");
        assert_eq!(texts(&out[0]), vec![expected.as_str()]);

        let partial = format!("Two are read.\n\n{RESTART_SUFFIX}");
        let out = fold_stopped_turns(vec![user("A"), assistant(&partial), user("B")]);
        assert_eq!(out.len(), 3);
        assert_eq!(texts(&out[1]), vec![partial.as_str()]);
    }

    /// The marker the turn loop wrote before: histories hold it, alone
    /// where the turn had no text and after the text where it had.
    #[test]
    fn a_marker_of_the_old_wording_folds_like_the_new_one() {
        let out = fold_stopped_turns(vec![
            user("Read the three files"),
            assistant(STREAM_FAILED_MARKER),
            user("What happened?"),
        ]);
        assert_eq!(out.len(), 1);
        let expected = format!("Read the three files\n\n{STREAM_FAILED_NOTE}\n\nWhat happened?");
        assert_eq!(texts(&out[0]), vec![expected.as_str()]);

        let partial = format!("I have read two of them.\n\n{STREAM_FAILED_MARKER}");
        let out = fold_stopped_turns(vec![user("A"), assistant(&partial), user("B")]);
        assert_eq!(out.len(), 3);
        assert_eq!(texts(&out[1]), vec![partial.as_str()]);
    }

    #[test]
    fn a_stop_and_a_failed_call_in_a_row_each_keep_their_own_note() {
        let out = fold_stopped_turns(vec![
            user("A"),
            marker(),
            user("B"),
            assistant(CALL_FAILED_MARKER),
            user("C"),
        ]);
        assert_eq!(out.len(), 1);
        let expected = format!("A\n\n{OPERATOR_STOP_NOTE}\n\nB\n\n{CALL_FAILED_NOTE}\n\nC");
        assert_eq!(texts(&out[0]), vec![expected.as_str()]);
    }

    /// A note sits in the operator's message and is never one of the
    /// strings the fold looks for; no two markers are the same string.
    #[test]
    fn no_note_reads_as_a_marker() {
        for (i, (marker, note)) in BARE_MARKERS.iter().enumerate() {
            assert!(note.starts_with('[') && note.ends_with(']'), "{note}");
            for (other, _) in BARE_MARKERS {
                assert!(!note.contains(other), "{note} carries {other}");
            }
            assert!(!note.contains(CALL_FAILED_SUFFIX), "{note} carries the suffix");
            assert!(!note.contains(RESTART_SUFFIX), "{note} carries the suffix");
            assert!(
                BARE_MARKERS.iter().skip(i + 1).all(|(later, _)| later != marker),
                "{marker} is listed twice"
            );
        }
    }
}
