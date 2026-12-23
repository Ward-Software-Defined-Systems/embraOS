//! The call ids a member's text cites, checked against the calls that were
//! made.
//!
//! A report says which read each of its values came from by the id of the
//! tool call. A turn that ran no tool has written such reports all the
//! same, with ids of its own making (the first count of them: 33 between
//! 2026-12-20 and 2026-12-23, from five models). embraOS knows every call
//! a turn made, so before a member's text leaves for the epoch its cited
//! ids are held against them, and a text that cites an id no call has
//! leaves with a first line that says so, in the brain's own words. The
//! text is not held back and the turn is not run again: the members read
//! it knowing what it rests on.
//!
//! No list of providers is kept here. What an id looks like is learned
//! from the ids of the calls that were made: a call id of Ollama's is
//! `call_` and eight letters and digits, the native model server's 32
//! letters and digits, Anthropic's `toolu_` and more of them. An id's
//! **shape** is the text up to its last `_` or `-`, the length of what
//! follows and the characters it is made of; a word of the same shape in a
//! text is a cited id. An id is **known** when a call has it, or when it
//! stands in something the intelligence was sent: the history, a member's
//! message, a tool's answer. Quoting a peer's id, or an id of an earlier
//! turn, is no invention.
//!
//! Two shapes are not looked for, because ordinary text is full of words
//! like them: a number without a prefix, and letters and digits of one
//! case without a prefix (every hash in hexadecimal is that). The native
//! server's ids are told from a hash by their two cases.

use std::collections::HashSet;

use crate::provider::ir::{ApiMessage, Block};

/// What ids look like here, and which ones exist.
#[derive(Debug, Default)]
pub(crate) struct Calls {
    shapes: Vec<Shape>,
    known: HashSet<String>,
    /// No tool of the turn had answered when this was counted.
    ran_no_tool: bool,
}

/// What an id is made of after its prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    Digits,
    /// Digits and letters of one case.
    OneCase,
    /// Digits and letters of both cases.
    TwoCases,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Shape {
    /// Up to and with the id's last `_` or `-`; empty for an id without
    /// one.
    prefix: String,
    /// How long the rest is.
    rest: usize,
    made: Made,
}

fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn made_of(rest: &str) -> Option<Made> {
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let (upper, lower) = (rest.chars().any(|c| c.is_ascii_uppercase()), rest.chars().any(|c| c.is_ascii_lowercase()));
    Some(match (upper, lower) {
        (false, false) => Made::Digits,
        (true, true) => Made::TwoCases,
        _ => Made::OneCase,
    })
}

impl Shape {
    /// The shape of a call's id; none for an id that is no word of letters,
    /// digits, `_` and `-`, or whose shape ordinary text is full of.
    fn of(id: &str) -> Option<Self> {
        if !id.chars().all(is_id_char) {
            return None;
        }
        let cut = id.rfind(['_', '-']).map_or(0, |at| at + 1);
        let (prefix, rest) = id.split_at(cut);
        let made = made_of(rest)?;
        // Without a prefix, only an id of both cases is told from a number,
        // a word or a hash; and a few characters after a prefix are a
        // word's ending as often as an id.
        if (prefix.is_empty() && made != Made::TwoCases) || rest.len() < 6 {
            return None;
        }
        Some(Self { prefix: prefix.to_string(), rest: rest.len(), made })
    }

    /// Whether `word`, a whole run of id characters, is an id of this
    /// shape. A cited id holds a digit, which tells it from a name such as
    /// `call_function`, and an id of both cases holds both.
    fn fits(&self, word: &str) -> bool {
        let Some(rest) = word.strip_prefix(self.prefix.as_str()) else { return false };
        if rest.len() != self.rest || !rest.chars().all(|c| c.is_ascii_alphanumeric()) || !rest.chars().any(|c| c.is_ascii_digit()) {
            return false;
        }
        match self.made {
            Made::Digits => rest.chars().all(|c| c.is_ascii_digit()),
            Made::OneCase => !(rest.chars().any(|c| c.is_ascii_uppercase()) && rest.chars().any(|c| c.is_ascii_lowercase())),
            Made::TwoCases => rest.chars().any(|c| c.is_ascii_uppercase()) && rest.chars().any(|c| c.is_ascii_lowercase()),
        }
    }
}

impl Calls {
    /// What a turn may cite. `before` is everything the turn was sent at
    /// its start, the operator's or the swarm's message with it; `own` is
    /// what came after: the turn's own model calls and its tools' answers.
    /// `made_earlier` are ids of calls this session made that the messages
    /// may not show (a turn saved before its steps were kept).
    ///
    /// A call has its id whether its message is in `before` or in `own`. Of
    /// the turn's own messages the tools' answers are something the
    /// intelligence was sent; what it wrote itself in the turn is not, or
    /// an id it made up in a remark would be known by the time it is cited.
    pub(crate) fn of(before: &[ApiMessage], own: &[ApiMessage], made_earlier: &[String]) -> Self {
        let mut calls = Self { ran_no_tool: !own.iter().flat_map(ApiMessage::content).any(|block| matches!(block, Block::ToolResult { .. })), ..Self::default() };
        for id in made_earlier {
            calls.made(id);
        }
        for block in before.iter().chain(own).flat_map(ApiMessage::content) {
            match block {
                Block::ToolCall { id, .. } => calls.made(id),
                Block::ToolResult { call_id, .. } => calls.made(call_id),
                _ => {}
            }
        }
        for message in before {
            for block in message.content() {
                match block {
                    Block::Text(text) => calls.sent(text),
                    Block::ToolResult { content, .. } => calls.sent(content),
                    Block::ToolCall { args, .. } => calls.sent(&args.to_string()),
                    Block::Image(_) | Block::ProviderOpaque(_) => {}
                }
            }
        }
        for block in own.iter().flat_map(ApiMessage::content) {
            if let Block::ToolResult { content, .. } = block {
                calls.sent(content);
            }
        }
        calls
    }

    /// A call was made under `id`.
    fn made(&mut self, id: &str) {
        if let Some(shape) = Shape::of(id)
            && !self.shapes.contains(&shape)
        {
            self.shapes.push(shape);
        }
        self.known.insert(id.to_string());
    }

    /// The intelligence was sent `text`: an id in it is one it may cite.
    fn sent(&mut self, text: &str) {
        let cited: Vec<String> = self.cited(text).map(str::to_string).collect();
        self.known.extend(cited);
    }

    /// Every word of `text` that is an id by one of the shapes.
    fn cited<'a>(&'a self, text: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        text.split(|c: char| !is_id_char(c)).filter(|word| !word.is_empty() && self.shapes.iter().any(|shape| shape.fits(word)))
    }

    /// Whether the turn had run no tool when this was counted.
    pub(crate) fn ran_no_tool(&self) -> bool {
        self.ran_no_tool
    }

    /// The ids `text` cites that no call has and nothing sent holds, each
    /// once, in the order they stand.
    pub(crate) fn unknown_in(&self, text: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for word in self.cited(text) {
            if !self.known.contains(word) && !found.iter().any(|seen| seen == word) {
                found.push(word.to_string());
            }
        }
        found
    }
}

/// How many of a session's newest tool-call records a swarm turn reads at
/// its start for their ids.
pub(crate) const RECORDS_READ: u32 = 40;

/// How many ids the note names; the rest it counts.
const NAMED: usize = 8;

/// What a text that cites unknown ids is sent with, as its first line: the
/// brain's words, for [`super::texts::brains_own`]. `ran_no_tool`: the turn
/// had run no tool when the text was written.
pub(crate) fn note(unknown: &[String], ran_no_tool: bool) -> Option<String> {
    if unknown.is_empty() {
        return None;
    }
    let named = unknown.iter().take(NAMED).map(String::as_str).collect::<Vec<_>>().join(", ");
    let more = match unknown.len().saturating_sub(NAMED) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    let (count, ids) = if unknown.len() == 1 { ("a call id".to_string(), "id") } else { (format!("{} call ids", unknown.len()), "ids") };
    let ran = if ran_no_tool { "The turn that wrote the text below ran no tool. " } else { "" };
    Some(format!("{ran}The text below cites {count} that no tool call of this instance's session has, and that stood in nothing its intelligence was sent: {named}{more}. What it says of the {ids} rests on no read embraOS has on record."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str) -> Block {
        Block::ToolCall { id: id.into(), name: "file_read".into(), args: json!({"path": "/embra/workspace/tide.rs"}), provider_opaque: None }
    }

    fn answer(id: &str, content: &str) -> Block {
        Block::ToolResult { call_id: id.into(), content: content.into(), is_error: false, images: Vec::new() }
    }

    /// A session that made calls on an Ollama server, and the task of a turn.
    fn before() -> Vec<ApiMessage> {
        vec![
            ApiMessage::user_text("Round 1: read tide.rs."),
            ApiMessage::assistant_blocks(vec![Block::Text("Reading.".into()), call("call_a1b2c3d4")]),
            ApiMessage::user_tool_results(vec![answer("call_a1b2c3d4", "pub const TIDE_LIMIT: u32 = 37;")]),
            ApiMessage::assistant_blocks(vec![Block::Text("tide.rs holds TIDE_LIMIT = 37 (call_a1b2c3d4).".into())]),
            ApiMessage::user_text("Round 2: read berth.rs. Meridian cited call_zz99yy88 for the same file; check it."),
        ]
    }

    /// A report that cites the id of a call the turn made, of a call an
    /// earlier turn made and of a call a member's message named is left
    /// alone. One that cites an id no call has and nothing sent holds is
    /// named, each such id once.
    #[test]
    fn an_id_no_call_has_is_named_and_a_real_or_a_quoted_one_is_not() {
        let own = vec![ApiMessage::assistant_blocks(vec![Block::Text("Reading berth.rs.".into()), call("call_e5f6g7h8")]), ApiMessage::user_tool_results(vec![answer("call_e5f6g7h8", "pub const BERTH_LIMIT: u32 = 90;")])];
        let calls = Calls::of(&before(), &own, &[]);
        let honest = "berth.rs holds BERTH_LIMIT = 90 (call_e5f6g7h8), as tide.rs held 37 (`call_a1b2c3d4`). Meridian's call_zz99yy88 is another read.";
        assert_eq!(calls.unknown_in(honest), [] as [String; 0]);
        let invented = "berth.rs is 1,214 bytes (call_x7k2m9qd), HEAD is 4be1c07a (call_q4w8e2r6); the limit is on line 9 (call_x7k2m9qd).";
        assert_eq!(calls.unknown_in(invented), ["call_x7k2m9qd", "call_q4w8e2r6"]);
    }

    /// A turn that ran no tool, in a session whose earlier calls the
    /// history shows: the ids of its report are held against those.
    #[test]
    fn a_turn_that_ran_no_tool_is_held_against_the_sessions_calls() {
        let calls = Calls::of(&before(), &[], &[]);
        assert_eq!(calls.unknown_in("berth.rs read whole, 16,738 bytes (call_m3n4o5p6)."), ["call_m3n4o5p6"]);
        assert_eq!(calls.unknown_in("As round 1 found (call_a1b2c3d4), the limit is 37."), [] as [String; 0]);
    }

    /// An id the intelligence made up in a remark of the same turn is not
    /// known by the time its report cites it: what it wrote in the turn is
    /// nothing it was sent. An id a tool answered with is.
    #[test]
    fn what_the_turn_wrote_itself_makes_no_id_known() {
        let own = vec![
            ApiMessage::assistant_blocks(vec![Block::Text("berth.rs is in hand (call_k1l2m3n4). Capturing the trace.".into()), call("call_t1r2a3c4")]),
            ApiMessage::user_tool_results(vec![answer("call_t1r2a3c4", r#"[{"tool":"swarm_status","id":"call_p0o9i8u7"}]"#)]),
        ];
        let calls = Calls::of(&before(), &own, &[]);
        assert_eq!(calls.unknown_in("berth.rs: 90 (call_k1l2m3n4). The trace is call_t1r2a3c4 and lists call_p0o9i8u7."), ["call_k1l2m3n4"]);
    }

    /// What an id looks like is learned from the calls that were made, on
    /// any provider: no word is taken for an id where no call was made, a
    /// native model's ids of 32 letters and digits are told from a hash by
    /// their two cases, and a name that begins as an id does is no id.
    #[test]
    fn the_shape_of_an_id_is_learned_from_the_calls_that_were_made() {
        let none = Calls::of(&[ApiMessage::user_text("Round 1.")], &[], &[]);
        assert_eq!(none.unknown_in("tide.rs (call_x7k2m9qd)"), [] as [String; 0], "nothing to hold an id against");

        let native = Calls::of(&[], &[], &["u5HqT2mZ8aKc0LwX4rYbN7eJ1sVd3PfG".to_string()]);
        let md5 = "9e107d9d372bb6826bd81d3542a419d6";
        assert_eq!(native.unknown_in(&format!("the file's md5 is {md5}; read under B7tQ1nXc5zLm9KpR3vWd8HyJ2sFg6AeU.")), ["B7tQ1nXc5zLm9KpR3vWd8HyJ2sFg6AeU"]);

        let anthropic = Calls::of(&[], &[], &["toolu_01A09q90qw90lq917835lq9".to_string()]);
        assert_eq!(anthropic.unknown_in("read under toolu_01B18r81rx81mr028946mr0, not toolu_01A09q90qw90lq917835lq9"), ["toolu_01B18r81rx81mr028946mr0"]);

        let ollama = Calls::of(&[], &[], &["call_a1b2c3d4".to_string()]);
        for word in ["call_function", "call_once", "call_site", "call_a1b2c3d4e", "call_a1b2", "recall_a1b2c3d9x", "call_a1b2c3d4_x", "CALL_A1B2C3D9"] {
            assert_eq!(ollama.unknown_in(&format!("see {word} for it")), [] as [String; 0], "{word}");
        }
        assert_eq!(ollama.unknown_in("see (call_z9y8x7w6)."), ["call_z9y8x7w6"]);

        // A number without a prefix, and letters and digits of one case
        // without one, are in every text: no shape is learned from them.
        let numbered = Calls::of(&[], &[], &["365174485".to_string(), "0a1b2c3d4e5f60718293a4b5c6d7e8f9".to_string()]);
        assert_eq!(numbered.unknown_in("134217728 bytes, commit 4be1c07a9d2e3f405162738495a6b7c8"), [] as [String; 0]);
    }

    /// The note names the ids, counts the ones past the eighth, and says
    /// when the turn ran no tool; there is none for a text that cites
    /// nothing unknown.
    #[test]
    fn the_note_names_the_ids_and_says_when_no_tool_ran() {
        assert_eq!(note(&[], true), None);
        let one = note(&["call_x7k2m9qd".to_string()], false).unwrap();
        assert_eq!(one, "The text below cites a call id that no tool call of this instance's session has, and that stood in nothing its intelligence was sent: call_x7k2m9qd. What it says of the id rests on no read embraOS has on record.");
        let ids: Vec<String> = (0..11).map(|n| format!("call_a1b2c3d{n:x}")).collect();
        let many = note(&ids, true).unwrap();
        assert!(many.starts_with("The turn that wrote the text below ran no tool. The text below cites 11 call ids that"), "{many}");
        assert!(many.contains("call_a1b2c3d7 and 3 more."), "{many}");
        assert!(!many.contains("call_a1b2c3d8"), "{many}");
    }
}
