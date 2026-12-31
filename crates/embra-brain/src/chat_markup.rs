//! Control markup of a chat format, where it stands as text.
//!
//! A model's chat template frames its reasoning and its tool calls with
//! tags, and its turns with special tokens. Written out as text they are
//! structure to the next reader: a model server that splits a reply by its
//! text ends the reasoning at the first closing tag the model writes,
//! whoever wrote it first, and a server that reads tokens takes such text
//! in a prompt for the token itself. So no text another instance wrote is
//! shown to an intelligence with such markup in it (`swarm::texts`), no
//! message the intelligence sends itself leaves with it (`tools::swarm`), and
//! a reply whose visible text begins with it is no reply
//! (`provider::openai_compat::spill`).
//!
//! What is recognised is a shape, never a model: a special token
//! (`<|name|>`, the same between full-width bars, with a slash before it
//! where it closes a tag, and the two halves of a pair, `<|name>` and
//! `<name|>`), and a tag by one of the names such formats use, opening or closing, with one space allowed
//! after its `<` and after its `/` (a tag spelt apart is read as the tag
//! by the model that meets it), under a namespace or not.

use std::ops::Range;

/// The names of the tags, longest first where one begins another, and
/// whether a tag of that name opens bare (`<think>`). The tags of a call's
/// parts open with a value or an attribute (`<function=name>`, `<parameter
/// name="x">`): bare, `<function>` is a type in somebody's code.
const NAMES: &[(&str, bool)] = &[
    ("thinking", true),
    ("think", true),
    ("tool_response", true),
    ("tool_result", true),
    ("tool_output", true),
    ("tool_call", true),
    ("function_calls", true),
    ("function", false),
    ("invoke", false),
    ("parameter", false),
    ("start_of_turn", true),
    ("end_of_turn", true),
];

/// A special token's name, in characters, at most.
const TOKEN_NAME_MAX: usize = 40;

/// How far a tag's own text runs to its `>`, in bytes, at most.
const TAG_REACH: usize = 200;

/// The length in bytes of the markup that begins `text`, when it begins
/// with any.
pub(crate) fn at(text: &str) -> Option<usize> {
    let rest = text.strip_prefix('<')?;
    // Tags that begin with a special token close with a slash before it.
    let closing = || rest.strip_prefix('/').and_then(special_token).map(|len| len + 1);
    special_token(rest).or_else(|| closing_half(rest)).or_else(|| tag(rest)).or_else(closing).map(|len| len + 1)
}

/// `<name|>` after its `<`: the half that closes what `<|name>` opened.
fn closing_half(rest: &str) -> Option<usize> {
    let name = rest.find(|c: char| !is_name_char(c))?;
    (is_token_name(&rest[..name]) && rest[name..].starts_with("|>")).then_some(name + 2)
}

/// A name as such a token has one: a letter or `_`, then letters, digits,
/// `_` and `-`.
fn is_token_name(name: &str) -> bool {
    name.len() <= TOKEN_NAME_MAX && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(is_name_char)
}

/// `<|name|>` after its `<`, or the same between full-width bars, whose
/// `>` some writers leave out, or the half `<|name>`.
fn special_token(rest: &str) -> Option<usize> {
    let (bar, wide) = match rest.chars().next()? {
        '|' => ('|', false),
        '｜' => ('｜', true),
        _ => return None,
    };
    let mut len = bar.len_utf8();
    // `name`: how many characters of the token's name came before `c`.
    for (name, c) in rest[len..].chars().enumerate() {
        if c == bar {
            if name == 0 {
                return None;
            }
            len += c.len_utf8();
            return match rest[len..].chars().next() {
                Some('>') => Some(len + 1),
                _ if wide => Some(len),
                _ => None,
            };
        }
        if c == '>' && !wide {
            return is_token_name(&rest[bar.len_utf8()..len]).then_some(len + 1);
        }
        if c == '>' || c.is_whitespace() || name == TOKEN_NAME_MAX {
            return None;
        }
        len += c.len_utf8();
    }
    None
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// A tag after its `<`.
fn tag(rest: &str) -> Option<usize> {
    let mut at = 0;
    let space = |at: &mut usize| {
        if rest[*at..].starts_with(' ') {
            *at += 1;
        }
    };
    space(&mut at);
    let closing = rest[at..].starts_with('/');
    if closing {
        at += 1;
        space(&mut at);
    }
    // A namespace: a short word and a colon.
    let word = rest[at..].find(|c: char| !is_name_char(c)).unwrap_or(rest.len() - at);
    if (1..=16).contains(&word) && rest[at + word..].starts_with(':') {
        at += word + 1;
    }
    let lower = rest[at..].get(..rest[at..].len().min(16)).map(str::to_ascii_lowercase).unwrap_or_else(|| {
        // Sixteen bytes in is no character's boundary: the name is ASCII,
        // so what is compared is the ASCII before it.
        rest[at..].chars().take_while(char::is_ascii).take(16).collect::<String>().to_ascii_lowercase()
    });
    let (name, opens_bare) = NAMES.iter().find(|(name, _)| lower.starts_with(name))?;
    at += name.len();
    let after = &rest[at..];
    // A text that ends in the name ends in a tag that was never finished.
    let Some(next) = after.chars().next() else { return Some(at) };
    if is_name_char(next) {
        return None;
    }
    // To the tag's own `>` on its line, where it has one in reach.
    let closes = |from: usize| {
        let reach = &rest[from..];
        let end = reach.char_indices().take_while(|(i, c)| *i < TAG_REACH && *c != '\n').find(|(_, c)| *c == '>').map(|(i, _)| i);
        end.map(|end| from + end + 1)
    };
    match next {
        '>' => (closing || *opens_bare).then_some(at + 1),
        // `<function=name>`: its value is part of it, and its `>` where
        // there is one.
        '=' if !closing => Some(closes(at).unwrap_or_else(|| at + after.find(char::is_whitespace).unwrap_or(after.len()))),
        ' ' | '\t' => {
            let inner = after.trim_start_matches([' ', '\t']);
            let skipped = after.len() - inner.len();
            if inner.starts_with('>') {
                return (closing || *opens_bare).then_some(at + skipped + 1);
            }
            if closing {
                return None;
            }
            // An attribute, as `<parameter name="x">` has one.
            let word = inner.find(|c: char| !is_name_char(c)).unwrap_or(inner.len());
            (word > 0 && inner[word..].starts_with('=')).then(|| closes(at).unwrap_or(at + skipped + word + 1))
        }
        _ => None,
    }
}

/// Where `text` holds such markup: each run of it, a run being the pieces
/// that only white space parts.
pub(crate) fn runs(text: &str) -> Vec<Range<usize>> {
    let mut found: Vec<Range<usize>> = Vec::new();
    let mut from = 0;
    while let Some(lead) = text[from..].find('<') {
        let start = from + lead;
        let Some(len) = at(&text[start..]) else {
            from = start + 1;
            continue;
        };
        let end = start + len;
        match found.last_mut() {
            Some(last) if text[last.end..start].chars().all(char::is_whitespace) => last.end = end,
            _ => found.push(start..end),
        }
        from = end;
    }
    found
}

/// Whether `text` holds a tag a reasoning is framed with, opening or
/// closing, anywhere.
pub(crate) fn holds_reasoning_tag(text: &str) -> bool {
    let mut from = 0;
    while let Some(lead) = text[from..].find('<') {
        let start = from + lead;
        if let Some(len) = at(&text[start..]) {
            let name: String = text[start..start + len].chars().filter(|c| !matches!(c, '<' | '/' | ' ')).take(5).collect();
            if name.eq_ignore_ascii_case("think") {
                return true;
            }
        }
        from = start + 1;
    }
    false
}

/// Whether `text` holds any: what the tests of the places that remove or
/// refuse such markup ask of a result.
#[cfg(test)]
pub(crate) fn holds(text: &str) -> bool {
    let mut from = 0;
    while let Some(lead) = text[from..].find('<') {
        if at(&text[from + lead..]).is_some() {
            return true;
        }
        from += lead + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tags of the formats in use, opening and closing, are markup:
    /// the reasoning's, a tool call's in both spellings, a namespaced
    /// one's, and each with its value or its attribute.
    #[test]
    fn the_tags_a_chat_format_frames_reasoning_and_tool_calls_with_are_markup() {
        for whole in [
            "<think>",
            "</think>",
            "<thinking>",
            "</thinking>",
            "<tool_call>",
            "</tool_call>",
            "<tool_response>",
            "</tool_response>",
            "<function=swarm_send>",
            "</function>",
            "<parameter=in_reply_to>",
            "</parameter>",
            "<function_calls>",
            "<invoke name=\"file_read\">",
            "<parameter name=\"path\">",
            "</invoke>",
            "<atem:function_calls>",
            "<atem:invoke name=\"x\">",
            "</atem:parameter>",
            "<THINK>",
            "</Tool_Call>",
        ] {
            assert_eq!(at(whole), Some(whole.len()), "{whole}");
            let then = format!("{whole} and more");
            assert_eq!(at(&then), Some(whole.len()), "{then}");
        }
    }

    /// A tag spelt apart is read as the tag by the model that meets it:
    /// one space after the `<` and after the `/` changes nothing.
    #[test]
    fn a_tag_spelt_with_a_space_after_its_bracket_is_markup_too() {
        for whole in ["< think>", "< /think>", "</ think>", "< / think>", "< tool_call>", "< function=swarm_send>", "</think >"] {
            assert_eq!(at(whole), Some(whole.len()), "{whole}");
        }
        assert_eq!(at("<  think>"), None, "two spaces are prose");
    }

    /// A special token is markup by its shape, whatever its name, and so
    /// is the same between full-width bars, with its `>` or without.
    #[test]
    fn a_special_token_is_markup_by_its_shape() {
        for whole in ["<|im_end|>", "<|im_start|>", "<|end_message|>", "<|content_thinking|>", "<|eom|>", "<|x|>", "<｜end▁of▁sentence｜>", "<｜tool▁calls▁begin｜>"] {
            assert_eq!(at(whole), Some(whole.len()), "{whole}");
        }
        assert_eq!(at("<｜User｜ and"), Some("<｜User｜".len()));
        for prose in ["<|>", "<||>", "<| x |>", "<|im end>", "<|a b|>", &format!("<|{}|>", "x".repeat(41))] {
            assert_eq!(at(prose), None, "{prose}");
        }
    }

    /// Some formats frame a turn, its reasoning and its calls with the two
    /// halves of a pair, each with one bar. Each half is markup, and so is
    /// the tag a tool's answer stands in.
    #[test]
    fn the_halves_of_a_pair_are_markup_each() {
        for whole in ["<|turn>", "<turn|>", "<|channel>", "<channel|>", "<|tool_call>", "<tool_call|>", "<|tool>", "<tool|>", "<|tool_response>", "<tool_response|>", "<|im_end>", "<tool_result>", "</tool_result>"] {
            assert_eq!(at(whole), Some(whole.len()), "{whole}");
            assert_eq!(at(&format!("{whole}model")), Some(whole.len()), "{whole}");
        }
        for prose in ["<|1>", "<string|number>", "<a|b>", "<x |>", "<1|>", "f <| x > y", "<|>|>", "< turn|>", &format!("<|{}>", "x".repeat(41)), &format!("<{}|>", "x".repeat(41))] {
            assert_eq!(at(prose), None, "{prose}");
        }
    }

    /// The marks that frame a turn, its reasoning, a call and a tool's
    /// answer in the formats of the models the manual names, as llama.cpp's
    /// own copies of their templates have them (models/templates of the
    /// build the image pins). None of them reaches an intelligence as such
    /// in another instance's words.
    #[test]
    fn the_marks_of_every_family_the_manual_names_are_markup() {
        for (family, marks) in [
            ("Qwen3.6, Qwen3.8, Qwen4 and Bonsai", &["<|im_start|>", "<|im_end|>", "<think>", "</think>", "<tool_call>", "</tool_call>", "<function=web_search>", "</function>", "<parameter=query>", "</parameter>", "<tool_response>", "</tool_response>"][..]),
            ("Gemma 4", &["<|turn>", "<turn|>", "<|channel>", "<channel|>", "<|think|>", "<|tool_call>", "<tool_call|>", "<|tool_response>", "<tool_response|>", "<|tool>", "<tool|>", "<|\"|>"]),
            ("Gemma before it", &["<start_of_turn>", "<end_of_turn>"]),
            ("Inkling 2", &["<|message_user|>", "<|message_model|>", "<|content_thinking|>", "<|content_text|>", "<|content_invoke_tool_json|>", "<|content_model_end_sampling|>", "<|end_message|>"]),
            ("Muse Glimmer", &["<|start|>", "<|message|>", "<|eom|>", "<|eot|>", "<atem:function_calls>", "</atem:function_calls>", "<atem:invoke name=\"web_search\">", "</atem:invoke>", "<atem:parameter name=\"query\">", "</atem:parameter>", "<tool_output>", "</tool_output>"]),
            ("Nemotron 3", &["<|im_start|>", "<|im_end|>", "<think>", "</think>", "<tool_call>", "<function=web_search>", "<parameter=query>", "<tool_response>"]),
            ("DeepSeek V4", &["<\u{ff5c}User\u{ff5c}>", "<\u{ff5c}Assistant\u{ff5c}>", "<\u{ff5c}DSML\u{ff5c}", "</\u{ff5c}DSML\u{ff5c}", "<think>", "</think>", "<tool_result>", "</tool_result>"]),
            ("DeepSeek R1", &["<\u{ff5c}User\u{ff5c}>", "<\u{ff5c}Assistant\u{ff5c}>", "<\u{ff5c}end\u{2581}of\u{2581}sentence\u{ff5c}>", "<\u{ff5c}tool\u{2581}calls\u{2581}begin\u{ff5c}>", "<\u{ff5c}tool\u{2581}outputs\u{2581}end\u{ff5c}>", "<think>", "</think>"]),
            ("gpt-oss", &["<|start|>", "<|channel|>", "<|message|>", "<|constrain|>", "<|call|>", "<|return|>", "<|end|>"]),
            ("GLM", &["<|user|>", "<|assistant|>", "<|observation|>", "<think>", "</think>", "<tool_call>", "</tool_call>", "<tool_response>"]),
            ("Kimi", &["<|open|>", "<|close|>", "<|sep|>", "<|end_of_msg|>", "<|tool_calls_section_begin|>", "<|tool_call_begin|>"]),
        ] {
            for mark in marks {
                assert_eq!(at(mark), Some(mark.len()), "{family}: {mark}");
                assert_eq!(runs(&format!("before {mark} after")).as_slice(), std::slice::from_ref(&(7..7 + mark.len())), "{family}: {mark}");
            }
        }
    }

    /// Prose and code with a `<` in them are no markup: a comparison, a
    /// tag of another name, a name that only begins as one of these, a
    /// word after the name that is no attribute.
    #[test]
    fn prose_and_code_with_an_angle_bracket_are_no_markup() {
        for prose in [
            "< 3",
            "a < b",
            "<div>",
            "<thinker>",
            "<think about it>",
            "<function of x>",
            "< function of x > y",
            "<parameters>",
            "<tool_calls>",
            "<functional>",
            "</think about>",
            "<-",
            "<",
            "<=",
            "<http://example.org>",
            "<string, function>",
            "<function>",
            "<parameter>",
            "<invoke>",
            "< function >",
        ] {
            assert_eq!(at(prose), None, "{prose}");
        }
        assert!(!holds("Vec<function> and a < b, then x <think about it> and a swarm of bees <| 3"));
    }

    /// A tag the text ends in is taken as far as it goes: a call that was
    /// never finished ends that way.
    #[test]
    fn an_unfinished_tag_at_the_texts_end_is_markup() {
        assert_eq!(at("</think"), Some(7));
        assert_eq!(at("<function=swarm_send"), Some(20));
        assert_eq!(at("<function=swarm_send\n<parameter=body>"), Some(20), "a value ends with its line");
        assert_eq!(at("<parameter name="), Some(16));
    }

    /// The pieces that only white space parts are one run, and prose
    /// between two pieces makes two: the ending of a message whose call
    /// went wrong is one run, to the last tag.
    #[test]
    fn markup_is_found_in_runs_that_only_white_space_parts() {
        let ending = "started 09:12:20, elapsed_ms=1\n</think>\n\n<tool_call>\n<function=swarm_send>\n<parameter=in_reply_to>\n0.4";
        let found = runs(ending);
        assert_eq!(found.len(), 1);
        assert_eq!(&ending[found[0].clone()], "</think>\n\n<tool_call>\n<function=swarm_send>\n<parameter=in_reply_to>");
        let two = "a <think> b </think> c";
        assert_eq!(runs(two).iter().map(|run| &two[run.clone()]).collect::<Vec<_>>(), ["<think>", "</think>"]);
        assert!(runs("nothing here < at all").is_empty());
        assert!(holds(ending) && holds(two) && !holds("nothing here < at all"));
        assert!(holds_reasoning_tag("it closes with </think> and") && holds_reasoning_tag("< THINKING >") && holds_reasoning_tag("x </ think>"));
        assert!(!holds_reasoning_tag(ending.split("</think>").nth(1).unwrap()) && !holds_reasoning_tag("I think <|im_end|> ends it"));
        // A character of several bytes on either side is no boundary's trouble.
        let wide = "é<|im_end|>é <think>→";
        assert_eq!(runs(wide).iter().map(|run| &wide[run.clone()]).collect::<Vec<_>>(), ["<|im_end|>", "<think>"]);
    }
}
