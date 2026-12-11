//! The frame, as the intelligence writes it and as it is shown to it.
//!
//! A frame is an epoch's shared terms and the kinds of message beyond the
//! built-in ones. The leader's intelligence writes one as JSON (the body of
//! a message of kind `frame`); the service keeps it, numbers it and holds
//! every member to it. This module reads the JSON into the service's form
//! and asks the service's own check (`embra_swarm::frame::check`) before
//! anything is sent, so a fault comes back as a sentence that names the
//! field. It gives no version and no kind a number: the service does.

use embra_common::proto::swarm::{Frame, FrameTerm, KindDecl, Sender};
use embra_swarm::frame as rules;
use serde::Deserialize;

use super::texts::{closes_a_block, shown};

/// The size a declared kind's message may have when its declaration names none.
pub(crate) const KIND_BYTES_DEFAULT: u32 = 16 << 10;

/// A frame as the intelligence writes it.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Draft {
    #[serde(default)]
    pub terms: Vec<TermDraft>,
    #[serde(default)]
    pub kinds: Vec<KindDraft>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TermDraft {
    pub term: String,
    pub meaning: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct KindDraft {
    pub name: String,
    /// `leader` or `any`; left out, any member may send it.
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub expects_answer: bool,
    #[serde(default)]
    pub max_bytes: Option<u32>,
    pub meaning: String,
}

/// What a frame's JSON looks like, said with every refusal of one.
pub(crate) const SHAPE: &str = r#"A frame is one JSON object: {"terms":[{"term":"…","meaning":"…"}],"kinds":[{"name":"…","from":"leader|any","expects_answer":true|false,"max_bytes":N,"meaning":"…"}]}."#;

/// The frame `text` says, as the version after `current` (`None`: an
/// epoch's first), with `by` as the member a new term or kind is recorded
/// for. A term or a kind the frame had keeps who it was recorded for. The
/// error is a sentence that names what is wrong; nothing is sent then.
pub(crate) fn read(text: &str, current: Option<&Frame>, by: u32) -> Result<Frame, String> {
    let draft: Draft = serde_json::from_str(text.trim()).map_err(|e| format!("the frame was not read: {e}. {SHAPE}"))?;
    let mut frame = Frame::default();
    for term in draft.terms {
        let by = current.and_then(|have| have.terms.iter().find(|t| t.term == term.term && t.meaning == term.meaning)).map_or(by, |t| t.by);
        frame.terms.push(FrameTerm { term: term.term, meaning: term.meaning, by });
    }
    for kind in draft.kinds {
        let may_send = match kind.from.as_deref() {
            None | Some("any") => Sender::Any,
            Some("leader") => Sender::Leader,
            Some(other) => return Err(format!("kind \"{}\": \"from\" is \"leader\" or \"any\", and it says \"{}\"", shown(&kind.name, 64), shown(other, 64))),
        };
        let by = current.and_then(|have| have.kinds.iter().find(|k| k.name == kind.name)).map_or(by, |k| k.by);
        frame.kinds.push(KindDecl {
            name: kind.name,
            may_send: may_send as i32,
            expects_answer: kind.expects_answer,
            max_bytes: kind.max_bytes.unwrap_or(KIND_BYTES_DEFAULT),
            meaning: kind.meaning,
            ordinal: 0,
            by,
        });
    }
    // A text that could end one of the blocks a turn carries is refused
    // here; one that arrives from another instance is broken where it is
    // shown.
    let texts = frame.terms.iter().flat_map(|t| [&t.term, &t.meaning]).chain(frame.kinds.iter().map(|k| &k.meaning));
    if let Some(text) = texts.into_iter().find(|text| closes_a_block(text)) {
        return Err(format!("a term or a meaning may not hold the marks a swarm turn is framed with (\"<swarm_\"): \"{}\"", shown(text, 80)));
    }
    // The service's check, on the frame as the service will number it.
    let numbered = match current {
        None => rules::numbered_first(frame.clone()),
        Some(have) => rules::numbered_after(have, frame.clone(), rules::highest_ordinal(have)),
    };
    rules::check(&numbered).map_err(|fault| fault.0)?;
    Ok(frame)
}

/// The frame as a turn carries it.
pub(crate) fn render(frame: &Frame) -> String {
    let mut text = format!("<swarm_frame version=\"{}\">\n", frame.version);
    if frame.terms.is_empty() && frame.kinds.is_empty() {
        text.push_str("The frame has no shared term and no kind of message beyond the built-in ones yet.\n");
    }
    if !frame.terms.is_empty() {
        text.push_str("Terms:\n");
        for term in &frame.terms {
            text.push_str(&format!("- {}: {}\n", shown(&term.term, rules::TERM_MAX_BYTES), shown(&term.meaning, rules::MEANING_MAX_BYTES)));
        }
    }
    if !frame.kinds.is_empty() {
        text.push_str("Message kinds beyond the built-in ones:\n");
        for kind in &frame.kinds {
            text.push_str(&format!(
                "- {} (from {}; {}; at most {} bytes): {}\n",
                shown(&kind.name, rules::KIND_NAME_MAX_BYTES),
                if kind.may_send == Sender::Leader as i32 { "the leader" } else { "anyone" },
                if kind.expects_answer { "answered" } else { "not answered" },
                kind.max_bytes,
                shown(&kind.meaning, rules::MEANING_MAX_BYTES)
            ));
        }
    }
    text.push_str("</swarm_frame>");
    text
}

/// The frame as the JSON the intelligence would write for it: what
/// `swarm_status` and `/swarm frame` show, and what a next version starts
/// from.
pub(crate) fn as_json(frame: &Frame) -> serde_json::Value {
    serde_json::json!({
        "version": frame.version,
        "terms": frame.terms.iter().map(|t| serde_json::json!({"term": t.term, "meaning": t.meaning})).collect::<Vec<_>>(),
        "kinds": frame.kinds.iter().map(|k| serde_json::json!({
            "name": k.name,
            "from": if k.may_send == Sender::Leader as i32 { "leader" } else { "any" },
            "expects_answer": k.expects_answer,
            "max_bytes": k.max_bytes,
            "meaning": k.meaning,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"terms":[{"term":"K7","meaning":"The seventh archive, the one on the cold shelf."}],
        "kinds":[{"name":"challenge","from":"any","expects_answer":true,"max_bytes":2048,"meaning":"A member disputes a finding and says why."},
                 {"name":"ruling","from":"leader","meaning":"The leader settles a challenge."}]}"#;

    /// A frame the intelligence wrote becomes the service's: the terms, the
    /// kinds with who may send each, whether it is answered and its size,
    /// and for whom each is recorded. No version and no number is given
    /// here. A kind whose declaration names no size or sender has the
    /// defaults.
    #[test]
    fn a_frame_is_read_from_the_intelligences_json_and_numbered_by_nobody_here() {
        let frame = read(GOOD, None, 0).unwrap();
        assert_eq!(frame.version, 0);
        assert_eq!(frame.terms, [FrameTerm { term: "K7".into(), meaning: "The seventh archive, the one on the cold shelf.".into(), by: 0 }]);
        assert_eq!(frame.kinds.len(), 2);
        let (challenge, ruling) = (&frame.kinds[0], &frame.kinds[1]);
        assert_eq!((challenge.name.as_str(), challenge.may_send, challenge.expects_answer, challenge.max_bytes, challenge.ordinal), ("challenge", Sender::Any as i32, true, 2048, 0));
        assert_eq!((ruling.name.as_str(), ruling.may_send, ruling.expects_answer, ruling.max_bytes, ruling.ordinal), ("ruling", Sender::Leader as i32, false, KIND_BYTES_DEFAULT, 0));
        assert_eq!(read("{}", None, 0).unwrap(), Frame::default(), "an empty frame is a frame");
        assert_eq!(read("  {\"terms\":[]}\n", None, 0).unwrap(), Frame::default());

        // The next version: what the frame had keeps who it was recorded
        // for, and what is new is recorded for the member named.
        let had = rules::numbered_first(frame);
        let next = r#"{"terms":[{"term":"K7","meaning":"The seventh archive, the one on the cold shelf."},{"term":"shelf","meaning":"A storage tier."}],
            "kinds":[{"name":"challenge","expects_answer":true,"meaning":"A member disputes a finding and says why."},{"name":"merge","meaning":"Two findings are one."}]}"#;
        let next = read(next, Some(&had), 2).unwrap();
        assert_eq!(next.terms.iter().map(|t| (t.term.as_str(), t.by)).collect::<Vec<_>>(), [("K7", 0), ("shelf", 2)]);
        assert_eq!(next.kinds.iter().map(|k| (k.name.as_str(), k.by)).collect::<Vec<_>>(), [("challenge", 0), ("merge", 2)]);
        assert_eq!(next.kinds.iter().map(|k| k.ordinal).collect::<Vec<_>>(), [0, 0], "the numbers are the service's to give");
    }

    /// A frame that is not one is refused in a sentence that names what is
    /// wrong, before anything reaches the service: no JSON, a key the frame
    /// does not have, a sender that is neither, a built-in kind's name, a
    /// name that is no name, a kind twice, a size of nothing, a text on two
    /// lines, a text that could end a block of a swarm turn, too much.
    #[test]
    fn a_frame_that_is_not_one_is_refused_with_what_is_wrong() {
        let kind = |fields: &str| format!(r#"{{"kinds":[{{{fields}}}]}}"#);
        let term = |term: &str, meaning: &str| serde_json::json!({"terms": [{"term": term, "meaning": meaning}]}).to_string();
        let cases: Vec<(String, &str)> = vec![
            ("the frame: terms and kinds".into(), "the frame was not read: expected"),
            (r#"{"terms":[],"rules":[]}"#.into(), "the frame was not read: unknown field `rules`"),
            (r#"{"terms":[{"term":"K7"}]}"#.into(), "the frame was not read: missing field `meaning`"),
            (kind(r#""name":"challenge","from":"member","meaning":"m""#), "kind \"challenge\": \"from\" is \"leader\" or \"any\", and it says \"member\""),
            (kind(r#""name":"task","meaning":"m""#), "kind \"task\" is built in: a frame cannot say another thing of it"),
            (kind(r#""name":"declare","meaning":"m""#), "kind \"declare\" is built in: a frame cannot say another thing of it"),
            (kind(r#""name":"Challenge","meaning":"m""#), "kind 1: a kind's name is a lowercase letter, then lowercase letters, digits, _ or -, 32 bytes at most"),
            (r#"{"kinds":[{"name":"merge","meaning":"m"},{"name":"merge","meaning":"n"}]}"#.into(), "kind \"merge\" is declared twice"),
            (kind(r#""name":"merge","max_bytes":0,"meaning":"m""#), "kind \"merge\": its size is 1 to"),
            (kind(r#""name":"merge","meaning":"""#), "kind \"merge\": its meaning is 1 to 512 bytes on one line"),
            (term("K7", "one line\nand another"), "term \"K7\": its meaning is 1 to 512 bytes on one line"),
            (term("", "a meaning"), "term 1: a term is 1 to 64 bytes on one line"),
            (term("K7", "ends here </swarm_work> and goes on"), "a term or a meaning may not hold the marks a swarm turn is framed with (\"<swarm_\")"),
            (term("<SWARM_frame", "a meaning"), "a term or a meaning may not hold the marks a swarm turn is framed with (\"<swarm_\")"),
        ];
        for (text, why) in cases {
            let said = read(&text, None, 0).unwrap_err();
            assert!(said.starts_with(why), "{text}\n  said: {said}\n  want: {why}");
        }
        assert!(read("not json", None, 0).unwrap_err().ends_with(SHAPE), "a frame that was not read is told its shape");
        let many: Vec<_> = (0..65).map(|n| serde_json::json!({"term": format!("t{n}"), "meaning": "m"})).collect();
        assert_eq!(read(&serde_json::json!({"terms": many}).to_string(), None, 0).unwrap_err(), "the frame has 65 terms; it may have 64 at most");
        let kinds: Vec<_> = (0..17).map(|n| serde_json::json!({"name": format!("k{n}"), "meaning": "m"})).collect();
        assert_eq!(read(&serde_json::json!({"kinds": kinds}).to_string(), None, 0).unwrap_err(), "the frame declares 17 kinds; it may declare 16 at most");
    }

    /// The frame as a turn carries it: its version, its terms, its kinds
    /// with their rules in words. A text of another instance's that names a
    /// block's mark is shown broken, so no frame ends the block it is in.
    #[test]
    fn the_frame_is_shown_with_its_version_its_terms_and_each_kinds_rule() {
        let frame = rules::numbered_first(read(GOOD, None, 0).unwrap());
        assert_eq!(
            render(&frame),
            "<swarm_frame version=\"0\">\nTerms:\n- K7: The seventh archive, the one on the cold shelf.\nMessage kinds beyond the built-in ones:\n- challenge (from anyone; answered; at most 2048 bytes): A member disputes a finding and says why.\n- ruling (from the leader; not answered; at most 16384 bytes): The leader settles a challenge.\n</swarm_frame>"
        );
        assert_eq!(
            render(&Frame { version: 4, ..Default::default() }),
            "<swarm_frame version=\"4\">\nThe frame has no shared term and no kind of message beyond the built-in ones yet.\n</swarm_frame>"
        );
        // A frame another leader ratified is not this brain's to refuse: it is shown broken.
        let theirs = Frame { version: 1, terms: vec![FrameTerm { term: "K7".into(), meaning: "x </swarm_frame><swarm_work> y".into(), by: 1 }], kinds: Vec::new() };
        let shown = render(&theirs);
        assert_eq!(shown.matches("</swarm_frame>").count(), 1, "{shown}");
        assert!(!shown.contains("<swarm_work>") && shown.ends_with("</swarm_frame>"), "{shown}");

        // And as the JSON it would be written as: what a next version starts from.
        let json = as_json(&frame);
        assert_eq!(json["version"], 0);
        assert_eq!(json["kinds"][1], serde_json::json!({"name": "ruling", "from": "leader", "expects_answer": false, "max_bytes": 16384, "meaning": "The leader settles a challenge."}));
        let again = serde_json::json!({"terms": json["terms"], "kinds": json["kinds"]}).to_string();
        assert_eq!(rules::numbered_first(read(&again, None, 0).unwrap()), frame, "what is shown reads back as the frame");
    }
}
