//! The frame: the kinds of message an epoch has, and who may send each.
//!
//! Some kinds are built in and every epoch has them: the kinds the service
//! itself writes to keep the epoch's state (a start's key, a claim, a
//! removal, the end), and the kinds of the work (a task, a question, an
//! answer, a report, a decline, a finding, a poll, a proposal). The
//! intelligences add to them: the epoch's frame declares further kinds and
//! the terms the members share, and the leader ratifies each change as the
//! frame's next version. An entry of a kind the frame in effect does not
//! declare is refused, by every member alike.

use crate::proto::{Frame, KindDecl, Sender};
use crate::wire::ENVELOPE_MAX;

/// Who may send a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// The term's leader alone.
    Leader,
    /// Any member.
    Any,
}

/// What a kind is to the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// The epoch's state: the service writes and reads its payload.
    State,
    /// The work: the payload is a member's text, bounded and not read here.
    Work,
}

/// A kind's rule, built in or declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub may_send: Who,
    pub expects_answer: bool,
    pub max_bytes: usize,
    pub class: Class,
}

const fn state(may_send: Who) -> Rule {
    Rule { may_send, expects_answer: false, max_bytes: ENVELOPE_MAX, class: Class::State }
}

const fn work(may_send: Who, expects_answer: bool, max_bytes: usize) -> Rule {
    Rule { may_send, expects_answer, max_bytes, class: Class::Work }
}

/// A start's first entry: its bus key, vouched for by the member's
/// certificate.
pub const KEY: &str = "key";
/// A member finds the leader unable, and counts for it no longer.
pub const GONE: &str = "gone";
/// The leader of a new term says so.
pub const CLAIM: &str = "claim";
/// The frame's next version.
pub const RATIFY: &str = "ratify";
/// A member is out of the charter: itself (it leaves), or by the leader.
pub const REMOVE: &str = "remove";
/// The bus has a new key generation.
pub const REKEY: &str = "rekey";
/// The leader pauses the epoch's work, and resumes it.
pub const PAUSE: &str = "pause";
pub const RESUME: &str = "resume";
/// The leader ends the epoch: satisfied, or broken.
pub const DECLARE: &str = "declare";
/// Any member's operator ends the epoch.
pub const VOID: &str = "void";

pub const TASK: &str = "task";
pub const ASK: &str = "ask";
pub const POLL: &str = "poll";
pub const ANSWER: &str = "answer";
pub const REPORT: &str = "report";
pub const DECLINE: &str = "decline";
pub const FINDING: &str = "finding";

/// Whether an entry of `kind` answers the work it names (`re`): an answer,
/// a report or a decline, the kinds the brain sends when it is done with
/// what it was handed. A finding that names what it speaks of answers
/// nothing.
pub fn answers(kind: &str) -> bool {
    matches!(kind, ANSWER | REPORT | DECLINE)
}
pub const PROPOSE: &str = "propose";

/// The kinds every epoch has. A frame can neither take one away nor say
/// another thing of it.
pub const BUILT_IN: &[(&str, Rule)] = &[
    (KEY, state(Who::Any)),
    (GONE, state(Who::Any)),
    (CLAIM, state(Who::Leader)),
    (RATIFY, state(Who::Leader)),
    (REMOVE, state(Who::Any)),
    (REKEY, state(Who::Leader)),
    (PAUSE, state(Who::Leader)),
    (RESUME, state(Who::Leader)),
    (DECLARE, state(Who::Leader)),
    (VOID, state(Who::Any)),
    (TASK, work(Who::Leader, true, 64 << 10)),
    (ASK, work(Who::Any, true, 64 << 10)),
    (POLL, work(Who::Any, true, 64 << 10)),
    (ANSWER, work(Who::Any, false, 256 << 10)),
    (REPORT, work(Who::Any, false, 256 << 10)),
    (DECLINE, work(Who::Any, false, 16 << 10)),
    (FINDING, work(Who::Any, false, 64 << 10)),
    (PROPOSE, work(Who::Any, false, FRAME_MAX_BYTES)),
];

/// A frame's encoded size at most: it rides in every swarm turn of every
/// member.
pub const FRAME_MAX_BYTES: usize = 8 << 10;
pub const FRAME_MAX_TERMS: usize = 64;
pub const FRAME_MAX_KINDS: usize = 16;
/// A kind's number: an epoch gives them one after another, each once.
pub const ORDINAL_MAX: u32 = 1 << 20;
pub const TERM_MAX_BYTES: usize = 64;
pub const MEANING_MAX_BYTES: usize = 512;
pub const KIND_NAME_MAX_BYTES: usize = 32;

/// The rule of a built-in kind.
pub fn built_in(kind: &str) -> Option<Rule> {
    BUILT_IN.iter().find(|(name, _)| *name == kind).map(|(_, rule)| *rule)
}

/// The rule of `kind` under `frame`: a built-in kind's own, or the one the
/// frame declares. `None` is a kind the frame does not have.
pub fn rule(frame: &Frame, kind: &str) -> Option<Rule> {
    built_in(kind).or_else(|| frame.kinds.iter().find(|decl| decl.name == kind).map(declared))
}

fn declared(decl: &KindDecl) -> Rule {
    let may_send = if decl.may_send == Sender::Leader as i32 { Who::Leader } else { Who::Any };
    work(may_send, decl.expects_answer, decl.max_bytes as usize)
}

/// Why a frame is not taken: a sentence that names what is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameFault(pub String);

impl std::fmt::Display for FrameFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn fault<T>(text: String) -> Result<T, FrameFault> {
    Err(FrameFault(text))
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// A declared kind's name: a lowercase letter, then lowercase letters,
/// digits, `_` and `-`.
pub fn kind_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && name.len() <= KIND_NAME_MAX_BYTES
}

/// Whether `frame` is one an epoch can have: within its bounds, every term
/// and kind well formed and named once, no built-in kind named. The brain
/// asks before it sends a frame; the service asks of every frame that
/// arrives, the charter's first among them.
pub fn check(frame: &Frame) -> Result<(), FrameFault> {
    use prost::Message as _;
    let size = frame.encoded_len();
    if size > FRAME_MAX_BYTES {
        return fault(format!("the frame is {size} bytes; it may be {FRAME_MAX_BYTES} at most"));
    }
    if frame.terms.len() > FRAME_MAX_TERMS {
        return fault(format!("the frame has {} terms; it may have {FRAME_MAX_TERMS} at most", frame.terms.len()));
    }
    if frame.kinds.len() > FRAME_MAX_KINDS {
        return fault(format!("the frame declares {} kinds; it may declare {FRAME_MAX_KINDS} at most", frame.kinds.len()));
    }
    for (index, term) in frame.terms.iter().enumerate() {
        if term.term.trim().is_empty() || term.term.len() > TERM_MAX_BYTES || has_control(&term.term) {
            return fault(format!("term {}: a term is 1 to {TERM_MAX_BYTES} bytes on one line", index + 1));
        }
        if term.meaning.trim().is_empty() || term.meaning.len() > MEANING_MAX_BYTES || has_control(&term.meaning) {
            return fault(format!("term \"{}\": its meaning is 1 to {MEANING_MAX_BYTES} bytes on one line", term.term));
        }
        if frame.terms[..index].iter().any(|earlier| earlier.term == term.term) {
            return fault(format!("term \"{}\" is there twice", term.term));
        }
    }
    for (index, kind) in frame.kinds.iter().enumerate() {
        if !kind_name_ok(&kind.name) {
            return fault(format!(
                "kind {}: a kind's name is a lowercase letter, then lowercase letters, digits, _ or -, {KIND_NAME_MAX_BYTES} bytes at most",
                index + 1
            ));
        }
        if built_in(&kind.name).is_some() {
            return fault(format!("kind \"{}\" is built in: a frame cannot say another thing of it", kind.name));
        }
        if frame.kinds[..index].iter().any(|earlier| earlier.name == kind.name) {
            return fault(format!("kind \"{}\" is declared twice", kind.name));
        }
        if frame.kinds[..index].iter().any(|earlier| earlier.ordinal == kind.ordinal) {
            return fault(format!("kind \"{}\" has the number of another kind", kind.name));
        }
        if kind.ordinal > ORDINAL_MAX {
            return fault(format!("kind \"{}\": its number is {ORDINAL_MAX} at most", kind.name));
        }
        if Sender::try_from(kind.may_send).is_err() {
            return fault(format!("kind \"{}\": who may send it is the leader, or anyone", kind.name));
        }
        if kind.max_bytes == 0 || kind.max_bytes as usize > ENVELOPE_MAX {
            return fault(format!("kind \"{}\": its size is 1 to {ENVELOPE_MAX} bytes", kind.name));
        }
        if kind.meaning.trim().is_empty() || kind.meaning.len() > MEANING_MAX_BYTES || has_control(&kind.meaning) {
            return fault(format!("kind \"{}\": its meaning is 1 to {MEANING_MAX_BYTES} bytes on one line", kind.name));
        }
    }
    Ok(())
}

/// Whether `next` may follow `frame` as the epoch's frame: it is the next
/// version, it is a frame an epoch can have, a kind that stays keeps its
/// number, and a kind that is new has a number no kind had before
/// (`used` is the highest number given so far). A number is never given
/// twice, so a kind's colour on every page of every instance is its own.
pub fn check_next(frame: &Frame, next: &Frame, used: u32) -> Result<(), FrameFault> {
    if next.version != frame.version + 1 {
        return fault(format!("the frame's next version is {}; this one says {}", frame.version + 1, next.version));
    }
    check(next)?;
    for kind in &next.kinds {
        match frame.kinds.iter().find(|earlier| earlier.name == kind.name) {
            Some(earlier) if earlier.ordinal != kind.ordinal => {
                return fault(format!("kind \"{}\" keeps its number {}", kind.name, earlier.ordinal));
            }
            Some(_) => {}
            None if kind.ordinal <= used => {
                return fault(format!("kind \"{}\" is new and takes a number above {used}", kind.name));
            }
            None => {}
        }
    }
    Ok(())
}

/// An epoch's first frame: version 0, its kinds numbered from 1 in the
/// order they are written. Whoever drafts a frame names its kinds; the
/// numbers are given here and nowhere else.
pub fn numbered_first(mut frame: Frame) -> Frame {
    frame.version = 0;
    for (index, kind) in frame.kinds.iter_mut().enumerate() {
        kind.ordinal = index as u32 + 1;
    }
    frame
}

/// `next` as the version after `frame`, its kinds numbered: a kind that
/// stays keeps its number, and a new one takes the next that no kind of
/// the epoch had (`used` is the highest number given so far).
pub fn numbered_after(frame: &Frame, mut next: Frame, mut used: u32) -> Frame {
    next.version = frame.version + 1;
    for kind in &mut next.kinds {
        match frame.kinds.iter().find(|have| have.name == kind.name) {
            Some(have) => kind.ordinal = have.ordinal,
            None => {
                used = used.saturating_add(1);
                kind.ordinal = used;
            }
        }
    }
    next
}

/// The highest number a kind of `frame` has.
pub fn highest_ordinal(frame: &Frame) -> u32 {
    frame.kinds.iter().map(|kind| kind.ordinal).max().unwrap_or(0)
}


/// What a version of the frame changed from the one before it: the terms
/// and the kinds added, changed (a meaning, or a kind's rule) and removed,
/// by name. Empty when nothing differs. A version's list of names cannot
/// say this: a meaning rewritten leaves the list as it was.
pub fn changed_from(before: &Frame, after: &Frame) -> String {
    let mut said = Vec::new();
    let mut say = |what: &str, names: Vec<&str>| {
        if !names.is_empty() {
            said.push(format!("{what} {}", names.join(", ")));
        }
    };
    let term = |frame: &Frame, name: &str| frame.terms.iter().find(|term| term.term == name).map(|term| term.meaning.clone());
    say("terms added:", after.terms.iter().filter(|t| term(before, &t.term).is_none()).map(|t| t.term.as_str()).collect());
    say("terms changed:", after.terms.iter().filter(|t| term(before, &t.term).is_some_and(|meaning| meaning != t.meaning)).map(|t| t.term.as_str()).collect());
    say("terms removed:", before.terms.iter().filter(|t| term(after, &t.term).is_none()).map(|t| t.term.as_str()).collect());
    let shape = |kind: &KindDecl| (kind.may_send, kind.expects_answer, kind.max_bytes, kind.meaning.clone());
    let kind = |frame: &Frame, name: &str| frame.kinds.iter().find(|kind| kind.name == name).map(shape);
    say("kinds added:", after.kinds.iter().filter(|k| kind(before, &k.name).is_none()).map(|k| k.name.as_str()).collect());
    say("kinds changed:", after.kinds.iter().filter(|k| kind(before, &k.name).is_some_and(|was| was != shape(k))).map(|k| k.name.as_str()).collect());
    say("kinds removed:", before.kinds.iter().filter(|k| kind(after, &k.name).is_none()).map(|k| k.name.as_str()).collect());
    said.join("; ")
}

/// What an entry of the epoch's own (a record, not a message of the work)
/// says, in a line: what a watcher's row shows in place of a body, since a
/// record is no text. `name_of` names a member by its number. Empty for a
/// kind that says nothing more than its name, or a payload that does not
/// read. `before`: for a version of the frame, the frame it was written
/// under, so that the line says what the version changed.
pub fn record_said(kind: &str, payload: &[u8], before: Option<&Frame>, name_of: impl Fn(u32) -> String) -> String {
    use crate::proto::{Claim, Declare, Outcome, Ratify, Remove};
    use prost::Message as _;
    let names = |names: Vec<&str>| if names.is_empty() { "none".to_string() } else { names.join(", ") };
    match kind {
        RATIFY => Ratify::decode(payload)
            .map(|ratify| {
                let frame = ratify.frame.unwrap_or_default();
                // What changed comes first, where a cut line keeps it.
                let changed = match before.map(|before| changed_from(before, &frame)) {
                    Some(changed) if changed.is_empty() => " (no change)".to_string(),
                    Some(changed) => format!(" ({changed})"),
                    None => String::new(),
                };
                let mut said = format!(
                    "frame version {}{changed}: terms {}; kinds {}",
                    frame.version,
                    names(frame.terms.iter().map(|term| term.term.as_str()).collect()),
                    names(frame.kinds.iter().map(|kind| kind.name.as_str()).collect())
                );
                if let Some(proposal) = ratify.proposal {
                    said.push_str(&format!("; taking proposal {}.{}", proposal.author, proposal.seq));
                }
                said
            })
            .unwrap_or_default(),
        DECLARE | VOID => Declare::decode(payload)
            .map(|declare| {
                let how = match Outcome::try_from(declare.outcome) {
                    Ok(Outcome::Satisfied) => "satisfied",
                    Ok(Outcome::Broken) => "broken",
                    Ok(Outcome::Voided) => "voided",
                    _ => "ended",
                };
                if declare.note.is_empty() { format!("the epoch ends: {how}") } else { format!("the epoch ends: {how}: {}", declare.note) }
            })
            .unwrap_or_default(),
        REMOVE => Remove::decode(payload)
            .map(|remove| if remove.reason.is_empty() { format!("{} is out of the epoch", name_of(remove.member)) } else { format!("{} is out of the epoch: {}", name_of(remove.member), remove.reason) })
            .unwrap_or_default(),
        CLAIM => Claim::decode(payload).map(|claim| format!("takes the lead of term {}{}", claim.term, if claim.by_operator { ", on its operator's word" } else { "" })).unwrap_or_default(),
        PAUSE => "the epoch's work pauses".to_string(),
        RESUME => "the epoch's work resumes".to_string(),
        REKEY => "the bus takes a new key".to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    /// A record of the epoch's own is said in a line for a watcher's row:
    /// the frame's version with its terms and kinds and the proposal it
    /// takes, the end with how and why, a member out, a claim of the lead,
    /// a pause, a resume and a new key; and nothing for what does not read.
    #[test]
    fn a_record_is_said_in_a_line() {
        use crate::proto::{Claim, Declare, EntryRef, Frame, FrameTerm, KindDecl, Outcome, Ratify, Remove};
        use prost::Message as _;
        let name = |member: u32| ["atlas", "boreas"][member as usize].to_string();
        let frame = Frame { version: 3, terms: vec![FrameTerm { term: "K7".into(), meaning: "m".into(), by: 0 }], kinds: vec![KindDecl { name: "challenge".into(), ..Default::default() }] };
        assert_eq!(record_said(RATIFY, &Ratify { proposal: Some(EntryRef { author: 1, seq: 4 }), frame: Some(frame) }.encode_to_vec(), None, name), "frame version 3: terms K7; kinds challenge; taking proposal 1.4");
        assert_eq!(record_said(RATIFY, &Ratify { proposal: None, frame: Some(Frame::default()) }.encode_to_vec(), None, name), "frame version 0: terms none; kinds none");
        assert_eq!(record_said(DECLARE, &Declare { outcome: Outcome::Satisfied as i32, note: "the map is whole".into(), ..Default::default() }.encode_to_vec(), None, name), "the epoch ends: satisfied: the map is whole");
        assert_eq!(record_said(VOID, &Declare { outcome: Outcome::Voided as i32, note: String::new(), ..Default::default() }.encode_to_vec(), None, name), "the epoch ends: voided");
        assert_eq!(record_said(REMOVE, &Remove { member: 1, reason: "it answers nothing".into() }.encode_to_vec(), None, name), "boreas is out of the epoch: it answers nothing");
        assert_eq!(record_said(CLAIM, &Claim { term: 2, by_operator: true, ..Default::default() }.encode_to_vec(), None, name), "takes the lead of term 2, on its operator's word");
        assert_eq!([record_said(PAUSE, &[], None, name), record_said(RESUME, &[], None, name), record_said(REKEY, &[], None, name)], ["the epoch's work pauses", "the epoch's work resumes", "the bus takes a new key"]);
        assert_eq!(record_said(RATIFY, &[0xff, 0xff, 0xff], None, name), "", "a record that does not read says nothing");
        assert_eq!(record_said("task", b"Read K7.", None, name), "", "a message of the work is no record");
    }

    /// A version of the frame says what it changed from the frame it was
    /// written under: a meaning rewritten leaves the list of names as it
    /// was, and two versions read alike without it (the swarm tracker's
    /// #56 and #35).
    #[test]
    fn a_versions_line_says_what_it_changed() {
        use crate::proto::{Frame, FrameTerm, KindDecl, Ratify};
        use prost::Message as _;
        let name = |member: u32| ["atlas", "boreas"][member as usize].to_string();
        let term = |term: &str, meaning: &str| FrameTerm { term: term.into(), meaning: meaning.into(), by: 0 };
        let v4 = Frame { version: 4, terms: vec![term("K7", "The seventh archive."), term("check", "Two members read it.")], kinds: vec![KindDecl { name: "challenge".into(), max_bytes: 2048, ..Default::default() }] };
        let v5 = Frame { version: 5, terms: vec![term("K7", "The seventh archive."), term("check", "Three members read it.")], ..v4.clone() };
        let said = |frame: &Frame, before: Option<&Frame>| record_said(RATIFY, &Ratify { proposal: None, frame: Some(frame.clone()) }.encode_to_vec(), before, name);
        assert_eq!(said(&v5, None), "frame version 5: terms K7, check; kinds challenge", "the names alone read as version 4's did");
        assert_eq!(said(&v5, Some(&v4)), "frame version 5 (terms changed: check): terms K7, check; kinds challenge");
        let v6 = Frame { version: 6, terms: vec![term("check", "Three members read it."), term("shelf", "A storage tier.")], kinds: vec![KindDecl { name: "challenge".into(), max_bytes: 4096, ..Default::default() }, KindDecl { name: "ruling".into(), ..Default::default() }] };
        assert_eq!(said(&v6, Some(&v5)), "frame version 6 (terms added: shelf; terms removed: K7; kinds added: ruling; kinds changed: challenge): terms check, shelf; kinds challenge, ruling");
        assert_eq!(said(&v6, Some(&v6)), "frame version 6 (no change): terms check, shelf; kinds challenge, ruling");
    }

    use super::*;
    use crate::proto::FrameTerm;

    fn kind(name: &str, ordinal: u32) -> KindDecl {
        KindDecl {
            name: name.to_string(),
            may_send: Sender::Any as i32,
            expects_answer: true,
            max_bytes: 4096,
            meaning: "a challenge to a finding".to_string(),
            ordinal,
            by: 1,
        }
    }

    /// A kind's number is bounded, so the next one can always be given: a
    /// frame whose kind has the highest number there is would leave no
    /// number after it.
    #[test]
    fn a_kinds_number_leaves_room_for_the_next() {
        let frame = Frame { version: 1, kinds: vec![kind("census", ORDINAL_MAX)], ..Frame::default() };
        assert_eq!(check(&frame), Ok(()));
        let past = Frame { kinds: vec![kind("census", ORDINAL_MAX + 1)], ..frame.clone() };
        assert!(check(&past).unwrap_err().to_string().contains("its number is"), "{:?}", check(&past));
        let next = numbered_after(&frame, Frame { kinds: vec![kind("census", 0), kind("tally", 0)], ..Frame::default() }, u32::MAX);
        assert_eq!(next.kinds.iter().map(|kind| kind.ordinal).collect::<Vec<_>>(), [ORDINAL_MAX, u32::MAX]);
    }

    fn term(term: &str) -> FrameTerm {
        FrameTerm { term: term.to_string(), meaning: "the cache-invalidation hypothesis".to_string(), by: 0 }
    }

    /// Every epoch has the built-in kinds: the leader alone sends a task
    /// and ends the epoch, anyone asks, answers, reports, declines,
    /// publishes and proposes. What expects an answer starts a turn on its
    /// receiver.
    #[test]
    fn the_built_in_kinds_say_who_sends_what_and_what_is_answered() {
        let empty = Frame::default();
        for leaders in [TASK, DECLARE, RATIFY, REKEY, PAUSE, RESUME, CLAIM] {
            assert_eq!(rule(&empty, leaders).map(|r| r.may_send), Some(Who::Leader), "{leaders}");
        }
        for anyones in [ASK, ANSWER, REPORT, DECLINE, FINDING, POLL, PROPOSE, KEY, VOID, REMOVE, GONE] {
            assert_eq!(rule(&empty, anyones).map(|r| r.may_send), Some(Who::Any), "{anyones}");
        }
        let answered: Vec<&str> = BUILT_IN.iter().filter(|(_, r)| r.expects_answer).map(|(name, _)| *name).collect();
        assert_eq!(answered, [TASK, ASK, POLL]);
        let work: Vec<&str> = BUILT_IN.iter().filter(|(_, r)| r.class == Class::Work).map(|(name, _)| *name).collect();
        assert_eq!(work, [TASK, ASK, POLL, ANSWER, REPORT, DECLINE, FINDING, PROPOSE]);
        for (name, rule) in BUILT_IN {
            assert!(rule.max_bytes <= ENVELOPE_MAX && rule.max_bytes > 0, "{name}");
            assert_eq!(BUILT_IN.iter().filter(|(other, _)| other == name).count(), 1, "{name} is named once");
        }
        assert_eq!(rule(&empty, "challenge"), None, "a kind the frame does not declare");
    }

    /// The swarm page gives every kind of the work a number, and with it
    /// a look. Its list is this table's kinds of the work, in this order:
    /// a kind added here without a place there would be drawn as one the
    /// frame does not declare.
    #[test]
    fn the_page_numbers_every_built_in_kind_of_the_work() {
        let work: Vec<&str> = BUILT_IN.iter().filter(|(_, rule)| rule.class == Class::Work).map(|(name, _)| *name).collect();
        assert_eq!(work, embra_tools_core::swarm::BUILT_IN_KINDS);
    }

    /// A frame adds kinds to the built-in ones: a declared kind has the
    /// rule the frame gives it, and is of the work.
    #[test]
    fn a_declared_kind_has_the_rule_its_frame_gives_it() {
        let mut challenge = kind("challenge", 1);
        challenge.may_send = Sender::Leader as i32;
        let frame = Frame { version: 1, terms: vec![term("K7")], kinds: vec![challenge, kind("yield", 2)] };
        assert_eq!(check(&frame), Ok(()));
        assert_eq!(
            rule(&frame, "challenge"),
            Some(Rule { may_send: Who::Leader, expects_answer: true, max_bytes: 4096, class: Class::Work })
        );
        assert_eq!(rule(&frame, "yield").map(|r| r.may_send), Some(Who::Any));
        assert_eq!(rule(&frame, TASK), built_in(TASK), "a built-in kind is the same under every frame");
    }

    /// One way a frame is wrong: what the refusal says first, and the
    /// change that makes a good frame wrong that way.
    type Wrong = (&'static str, Box<dyn Fn(&mut Frame)>);

    /// A frame that an epoch cannot have is refused with a sentence that
    /// names what is wrong.
    #[test]
    fn a_frame_an_epoch_cannot_have_is_refused_with_what_is_wrong() {
        let good = Frame { version: 0, terms: vec![term("K7")], kinds: vec![kind("challenge", 1)] };
        assert_eq!(check(&good), Ok(()));
        let faults: Vec<Wrong> = vec![
            ("kind \"task\" is built in", Box::new(|f| f.kinds[0].name = "task".into())),
            ("kind 1: a kind's name is a lowercase letter", Box::new(|f| f.kinds[0].name = "Challenge".into())),
            ("kind 1: a kind's name is a lowercase letter", Box::new(|f| f.kinds[0].name = "9lives".into())),
            ("kind 1: a kind's name is a lowercase letter", Box::new(|f| f.kinds[0].name = "x".repeat(33))),
            ("kind \"challenge\" is declared twice", Box::new(|f| f.kinds.push(kind("challenge", 2)))),
            ("kind \"yield\" has the number of another kind", Box::new(|f| f.kinds.push(kind("yield", 1)))),
            ("kind \"challenge\": its size is 1 to", Box::new(|f| f.kinds[0].max_bytes = 0)),
            ("kind \"challenge\": its size is 1 to", Box::new(|f| f.kinds[0].max_bytes = (ENVELOPE_MAX + 1) as u32)),
            ("kind \"challenge\": who may send it", Box::new(|f| f.kinds[0].may_send = 9)),
            ("kind \"challenge\": its meaning", Box::new(|f| f.kinds[0].meaning = "two\nlines".into())),
            ("term 1: a term is 1 to 64 bytes", Box::new(|f| f.terms[0].term = " ".into())),
            ("term \"K7\": its meaning", Box::new(|f| f.terms[0].meaning = "m".repeat(513))),
            ("term \"K7\" is there twice", Box::new(|f| f.terms.push(term("K7")))),
            ("the frame has 65 terms", Box::new(|f| f.terms = (0..65).map(|n| term(&format!("t{n}"))).collect())),
            ("the frame declares 17 kinds", Box::new(|f| f.kinds = (1..=17).map(|n| kind(&format!("k{n}"), n)).collect())),
        ];
        for (says, change) in faults {
            let mut frame = good.clone();
            change(&mut frame);
            let Err(FrameFault(why)) = check(&frame) else { panic!("{says}: refused") };
            assert!(why.starts_with(says), "{why}");
        }
        // Within every count and too large as a whole.
        let mut large = good.clone();
        large.terms = (0..40).map(|n| FrameTerm { term: format!("t{n}"), meaning: "m".repeat(500), by: 0 }).collect();
        let Err(FrameFault(why)) = check(&large) else { panic!("a frame over its size") };
        assert!(why.starts_with("the frame is ") && why.ends_with("it may be 8192 at most"), "{why}");
    }

    /// A frame's change is its next version. A kind that stays keeps its
    /// number, and a new kind takes one that no kind had before, also not a
    /// kind that was taken out since.
    #[test]
    fn a_kinds_number_is_its_own_for_the_epochs_life() {
        let first = Frame { version: 1, terms: vec![], kinds: vec![kind("challenge", 1), kind("yield", 2)] };
        let used = highest_ordinal(&first);
        assert_eq!(used, 2);

        let next = Frame { version: 2, terms: vec![term("K7")], kinds: vec![kind("challenge", 1), kind("merge", 3)] };
        assert_eq!(check_next(&first, &next, used), Ok(()), "one kind out, one in, one stays");

        let mut wrong = next.clone();
        wrong.version = 3;
        assert_eq!(check_next(&first, &wrong, used), Err(FrameFault("the frame's next version is 2; this one says 3".into())));
        let mut wrong = next.clone();
        wrong.kinds[0].ordinal = 5;
        assert_eq!(check_next(&first, &wrong, used), Err(FrameFault("kind \"challenge\" keeps its number 1".into())));
        let mut wrong = next.clone();
        wrong.kinds[1].ordinal = 2;
        assert_eq!(
            check_next(&first, &wrong, used),
            Err(FrameFault("kind \"merge\" is new and takes a number above 2".into())),
            "the number of the kind that was taken out"
        );
        let mut wrong = next;
        wrong.kinds[1].name = "task".into();
        assert!(check_next(&first, &wrong, used).is_err(), "and it is a frame an epoch can have");
    }

    /// Whoever writes a frame names its kinds and gives none a number: the
    /// numbers are given where the frame is taken. A first frame is
    /// version 0 with its kinds numbered from 1; a later one is the next
    /// version, in which a kind that stays keeps its number and a new one
    /// takes the next no kind of the epoch had, also when a kind that was
    /// taken out had a higher one.
    #[test]
    fn a_frames_kinds_are_numbered_where_the_frame_is_taken() {
        let drafted = Frame { version: 7, terms: vec![term("K7")], kinds: vec![kind("challenge", 0), kind("yield", 0)] };
        assert!(check(&drafted).is_err(), "as drafted, two kinds have one number");
        let first = numbered_first(drafted);
        assert_eq!((first.version, first.kinds.iter().map(|k| k.ordinal).collect::<Vec<_>>()), (0, vec![1, 2]));
        assert_eq!(check(&first), Ok(()));

        // "yield" goes, "merge" comes: it is 3, never 2 again.
        let next = numbered_after(&first, Frame { version: 0, terms: vec![], kinds: vec![kind("merge", 0), kind("challenge", 0)] }, 2);
        assert_eq!(next.version, 1);
        assert_eq!(next.kinds.iter().map(|k| (k.name.as_str(), k.ordinal)).collect::<Vec<_>>(), [("merge", 3), ("challenge", 1)]);
        assert_eq!(check_next(&first, &next, 2), Ok(()));
        // "yield" comes back after it was out: a new kind, with a new number.
        let again = numbered_after(&next, Frame { version: 0, terms: vec![], kinds: vec![kind("yield", 0), kind("merge", 0)] }, 3);
        assert_eq!(again.kinds.iter().map(|k| (k.name.as_str(), k.ordinal)).collect::<Vec<_>>(), [("yield", 4), ("merge", 3)]);
        assert_eq!(check_next(&next, &again, 3), Ok(()));
    }
}
