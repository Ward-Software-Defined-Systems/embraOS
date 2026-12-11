//! The kinds of message, as the brain acts on them.
//!
//! The service keeps the rule of every kind (`embra_swarm::frame`): who may
//! send it, whether it is answered, how large it may be. The brain asks the
//! same table before it sends, so the intelligence is told the rule in a
//! sentence instead of meeting a refusal from the service, and it adds two
//! things of its own: which message that arrives starts a turn here, and
//! what the answer to it is called.
//!
//! Two kinds the intelligence writes are no message of the work but an act
//! of the leader's: `frame`, the frame's next version, and `declare`, the
//! epoch's end. The brain carries each to the service as that act.

use embra_common::proto::swarm::Frame;
use embra_swarm::frame::{self as rules, Class, Who};

use super::Role;

/// The leader's next version of the frame, as the intelligence names it.
/// In the epoch's log it is the service's `ratify`.
pub(crate) const FRAME: &str = "frame";
/// The leader ends the epoch.
pub(crate) const DECLARE: &str = "declare";

/// The kinds of the work every epoch has, in the order the intelligence is
/// told them, with the two acts of the leader's after them.
pub(crate) const TOLD: [&str; 10] = [rules::TASK, rules::ASK, rules::ANSWER, rules::REPORT, rules::DECLINE, rules::FINDING, rules::POLL, rules::PROPOSE, FRAME, DECLARE];

/// Where a message of the intelligence goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// A message of the work: the service's `Send`.
    Work { expects_answer: bool, max_bytes: usize },
    /// The frame's next version: the body is the frame.
    Ratify,
    /// The epoch's end: the body says how and why.
    Declare,
}

/// Whether an instance in `role` may send `kind` under `frame`, and where
/// it goes. The error is the sentence the intelligence is told: it names
/// the rule and what to do instead.
pub(crate) fn route(frame: &Frame, kind: &str, role: Role) -> Result<Route, String> {
    let leaders = |what: &str| format!("refused: {what} is the leader's to send, and this instance is a member of the epoch. {}", MEMBERS_WAY);
    if kind == FRAME || kind == DECLARE {
        return match role {
            Role::Leader if kind == FRAME => Ok(Route::Ratify),
            Role::Leader => Ok(Route::Declare),
            Role::Member => Err(leaders(&format!("kind \"{kind}\""))),
        };
    }
    match rules::rule(frame, kind) {
        Some(rule) if rule.class == Class::State => {
            Err(format!("refused: \"{kind}\" is no kind of message: it is the swarm service's own record. The kinds are {}.", told(frame)))
        }
        Some(rule) if rule.may_send == Who::Leader && role == Role::Member => Err(leaders(&format!("kind \"{kind}\""))),
        Some(rule) => Ok(Route::Work { expects_answer: rule.expects_answer, max_bytes: rule.max_bytes }),
        None => Err(format!("refused: the frame declares no kind \"{kind}\". The kinds are {}. A new kind is proposed with kind \"propose\" and exists once the leader ratified it.", told(frame))),
    }
}

const MEMBERS_WAY: &str = "A member asks with \"ask\", answers with \"answer\" or \"report\", declines with \"decline\", publishes with \"finding\" and proposes a change of the frame with \"propose\".";

/// The kinds an instance may name, built in and declared, as one list.
pub(crate) fn told(frame: &Frame) -> String {
    TOLD.iter().copied().chain(frame.kinds.iter().map(|kind| kind.name.as_str())).collect::<Vec<_>>().join(", ")
}

/// Whether a message of `kind` that arrives for an instance in `role`
/// starts a turn there by itself.
///
/// At a member it does when the kind expects an answer: a task, a question,
/// a poll, or a declared kind that says so. Everything else is read with
/// the next turn or by `swarm_await`. At the leader every message of the
/// work does: the leader directs, and a report, a decline or a finding is
/// what it decides on next. A kind this frame does not have starts nothing:
/// the service delivers no such message, and a frame that changed since
/// leaves none behind.
pub(crate) fn wakes(frame: &Frame, kind: &str, role: Role) -> bool {
    match rules::rule(frame, kind) {
        Some(rule) if rule.class == Class::Work => role == Role::Leader || rule.expects_answer,
        Some(_) | None => false,
    }
}

/// What the answer to a message of `kind` is called: a task is reported
/// on, and every other message that expects an answer is answered.
pub(crate) fn reply_kind(kind: &str) -> &'static str {
    if kind == rules::TASK { rules::REPORT } else { rules::ANSWER }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_common::proto::swarm::{KindDecl, Sender};

    fn framed() -> Frame {
        let decl = |name: &str, may_send: Sender, expects_answer: bool| KindDecl {
            name: name.into(),
            may_send: may_send as i32,
            expects_answer,
            max_bytes: 2048,
            meaning: "A kind of this epoch.".into(),
            ordinal: 0,
            by: 0,
        };
        Frame { version: 3, terms: Vec::new(), kinds: vec![decl("challenge", Sender::Any, true), decl("ruling", Sender::Leader, false)] }
    }

    /// The table of who sends what, as the intelligence meets it: a
    /// leader's kind from a member, the service's own records and a kind
    /// the frame does not have are each refused in a sentence that names
    /// the kinds there are. `frame` and `declare` are the leader's acts and
    /// no message of the work.
    #[test]
    fn a_kind_goes_where_its_rule_says_and_a_refusal_names_the_rule() {
        let frame = framed();
        let work = |expects_answer, max_bytes| Ok(Route::Work { expects_answer, max_bytes });
        assert_eq!(route(&frame, "task", Role::Leader), work(true, 64 << 10));
        assert_eq!(route(&frame, "ask", Role::Member), work(true, 64 << 10));
        assert_eq!(route(&frame, "poll", Role::Member), work(true, 64 << 10), "a poll is any member's");
        assert_eq!(route(&frame, "report", Role::Member), work(false, 256 << 10));
        assert_eq!(route(&frame, "decline", Role::Member), work(false, 16 << 10));
        assert_eq!(route(&frame, "finding", Role::Member), work(false, 64 << 10));
        assert_eq!(route(&frame, "propose", Role::Member), work(false, 8 << 10));
        assert_eq!(route(&frame, "challenge", Role::Member), work(true, 2048));
        assert_eq!(route(&frame, "ruling", Role::Leader), work(false, 2048));
        assert_eq!(route(&frame, FRAME, Role::Leader), Ok(Route::Ratify));
        assert_eq!(route(&frame, DECLARE, Role::Leader), Ok(Route::Declare));

        for leaders in ["task", "ruling", FRAME, DECLARE] {
            let why = route(&frame, leaders, Role::Member).unwrap_err();
            assert!(why.starts_with(&format!("refused: kind \"{leaders}\" is the leader's to send")) && why.contains("proposes a change of the frame with \"propose\""), "{why}");
        }
        for own in ["key", "gone", "claim", "ratify", "remove", "rekey", "pause", "resume", "void"] {
            for role in [Role::Leader, Role::Member] {
                let why = route(&frame, own, role).unwrap_err();
                assert!(why.starts_with(&format!("refused: \"{own}\" is no kind of message")), "{own}: {why}");
            }
        }
        let why = route(&frame, "verdict", Role::Leader).unwrap_err();
        assert_eq!(
            why,
            "refused: the frame declares no kind \"verdict\". The kinds are task, ask, answer, report, decline, finding, poll, propose, frame, declare, challenge, ruling. A new kind is proposed with kind \"propose\" and exists once the leader ratified it."
        );
        assert!(route(&Frame::default(), "challenge", Role::Member).is_err(), "a kind of another frame is none of this one");
    }

    /// What the intelligence is told are the kinds: every kind of the work
    /// the service has, once each, and the two acts of the leader's.
    #[test]
    fn the_kinds_told_are_the_services_kinds_of_the_work_and_the_leaders_two_acts() {
        let work: Vec<&str> = rules::BUILT_IN.iter().filter(|(_, rule)| rule.class == Class::Work).map(|(name, _)| *name).collect();
        let mut told: Vec<&str> = TOLD.to_vec();
        assert_eq!(told.split_off(8), [FRAME, DECLARE]);
        let mut sorted = (work.clone(), told.clone());
        sorted.0.sort_unstable();
        sorted.1.sort_unstable();
        assert_eq!(sorted.0, sorted.1, "the built-in kinds of the work, each once");
        assert!(rules::built_in(FRAME).is_none(), "\"frame\" is the brain's name for the service's ratify");
        assert_eq!(rules::built_in(DECLARE).map(|rule| (rule.class, rule.may_send)), Some((Class::State, Who::Leader)));
    }

    /// Which message that arrives starts a turn: at a member the ones that
    /// expect an answer, at the leader every message of the work, and
    /// nowhere a record of the service's or a kind the frame does not have.
    #[test]
    fn a_message_that_expects_an_answer_starts_a_turn_and_the_leader_is_woken_by_all_of_the_work() {
        let frame = framed();
        let table = [
            ("task", true, true),
            ("ask", true, true),
            ("poll", true, true),
            ("challenge", true, true),
            ("answer", false, true),
            ("report", false, true),
            ("decline", false, true),
            ("finding", false, true),
            ("propose", false, true),
            ("ruling", false, true),
            ("ratify", false, false),
            ("pause", false, false),
            ("declare", false, false),
            ("key", false, false),
            ("verdict", false, false),
        ];
        for (kind, member, leader) in table {
            assert_eq!(wakes(&frame, kind, Role::Member), member, "{kind} at a member");
            assert_eq!(wakes(&frame, kind, Role::Leader), leader, "{kind} at the leader");
        }
        assert!(!wakes(&Frame::default(), "challenge", Role::Leader), "a kind of a frame that is no longer the epoch's");
    }

    #[test]
    fn a_task_is_reported_on_and_a_question_is_answered() {
        assert_eq!(reply_kind("task"), "report");
        for kind in ["ask", "poll", "challenge"] {
            assert_eq!(reply_kind(kind), "answer", "{kind}");
        }
    }
}
