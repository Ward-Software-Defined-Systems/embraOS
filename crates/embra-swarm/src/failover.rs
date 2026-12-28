//! Who leads when the leader is gone.
//!
//! A term has one possible leader (`order[(term - 1) mod n]`), so no vote
//! decides who leads. What a majority has to agree on is that the leader
//! is gone, and each member says so in its own log:
//!
//! - **`gone`.** A member that finds the leaders of the terms up to `upto`
//!   unable writes a `gone` entry. The entry is also a promise: from then
//!   on the member's pulses carry `upto`, and a leader of a term up to it
//!   settles nothing with what that member holds of its log. The entry
//!   names what the member held of every log when it wrote it. A machine
//!   says the same of a term of its own that it can claim no more
//!   (`Member::cannot_claim`): nobody waits for it to take that term.
//! - **`claim`.** The machine that leads the next term claims it once it
//!   holds the `gone` entries of a majority, and every log as far as those
//!   entries name. The claim names what the claimant held of every log;
//!   for the leader before, that is where its log ends for the epoch (the
//!   fence).
//!
//! So an entry a leader settled is inside every later claim's fence: the
//! majority that held it and the majority the claim rests on share a
//! member, and that member either held the entry before its `gone` entry
//! (which then names it, and the claimant fetched it) or after (and then
//! the leader did not count it).
//!
//! Whether a claim holds is a function of the claim and of the logs as far
//! as the claim names them, so every member reaches the same answer,
//! whenever it reads the claim. The epoch follows the claim of the highest
//! term that holds, and through it the claims that one was built on.
//!
//! A claim may name entries no member can get: its author and the one
//! other holder are lost with their disks, or its author's service
//! misbehaves and the entries were never written. Such a claim is judged
//! by nobody, and it holds up nothing:
//!
//! - **It is passed by.** A claim is built on the claim of the highest
//!   term among those its author held *and could judge*: one that names
//!   more of a log than the later claim's author held was judged by nobody
//!   there, and is no part of what the later claim is built on
//!   ([`reaches`]). Which claims are passed by is read from the two claims
//!   alone, so every member passes the same ones by, whether it could
//!   judge them itself or not.
//! - **Its term settled nothing.** A member counts for the leader of the
//!   term it is in (`Member::counts`), and it is in a term once it judged
//!   that term's claim, which takes every log as far as the claim names
//!   it. So a leader that settled an entry was followed by a majority, the
//!   `gone` entries a later claim rests on share a member with it, that
//!   member's entry names every log as far as the leader's claim did, and
//!   the later claim's author held as much: it could judge the leader's
//!   claim and does not pass it by.
//! - **A word is left out the same way.** A claim rests on the `gone`
//!   entries whose logs its author holds as far as they name them, a
//!   majority of them, and on no other.

use std::collections::BTreeMap;

use prost::Message as _;

use crate::charter::Sealed;
use crate::frame;
use crate::log::AuthorLog;
use crate::proto::{Claim, Gone};
use crate::state::EpochState;

/// How far a leader's log is held by a majority: the highest entry that
/// at least `majority` of the `held` heads reach. `held` has one head per
/// member that counts, the leader's own among them.
pub fn settled_mark(held: &[u64], majority: usize) -> u64 {
    if majority == 0 || held.len() < majority {
        return 0;
    }
    let mut heads = held.to_vec();
    heads.sort_unstable_by(|a, b| b.cmp(a));
    heads[majority - 1]
}

/// The last term whose leader a member finds gone, counted from the term
/// it is in: the leaders of `term`, `term + 1` and so on, while each is
/// gone. `gone(machine, i)` says whether the leader of `term + i` is: no
/// member any more, or unable for as long as its place asks. `None` when
/// the leader of `term` itself is not gone. At most one round of the
/// order.
pub fn gone_upto(term: u64, machines: usize, leader_of: impl Fn(u64) -> usize, gone: impl Fn(usize, u64) -> bool) -> Option<u64> {
    let mut upto = None;
    for i in 0..machines as u64 {
        if !gone(leader_of(term + i), i) {
            break;
        }
        upto = Some(term + i);
    }
    upto
}

/// The first term after `after` that `machine` leads.
pub fn next_term_of(machine: usize, after: u64, machines: usize, leader_of: impl Fn(u64) -> usize) -> Option<u64> {
    (after + 1..=after + machines as u64).find(|term| leader_of(*term) == machine)
}

/// A claim that holds, and the state its term starts from.
#[derive(Clone, Debug, PartialEq)]
pub struct Standing {
    pub term: u64,
    /// The term the claimant was in: the claim of that term is the one
    /// this one is built on.
    pub left: u64,
    pub author: usize,
    pub seq: u64,
    pub by_operator: bool,
    /// Where the log of the leader before ends for the epoch.
    pub fence: u64,
    /// What the claim says its author held of every log.
    pub held: Vec<u64>,
    /// The coordinated state as the term begins: the claims this one is
    /// built on, the log of the leader before applied to its fence, and
    /// this claim taken.
    pub start: EpochState,
}

/// A claim in a log held here that is not judged: it names more of a log
/// than this machine holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Unjudged {
    pub author: usize,
    pub seq: u64,
    /// The term it claims.
    pub term: u64,
    /// The highest term an earlier claim in its author's log names.
    pub claimed_before: u64,
    /// What it says its author held of every log.
    pub held: Vec<u64>,
}

/// What a claim is judged on: the logs as this machine holds them.
pub struct Ground<'a> {
    pub sealed: &'a Sealed,
    pub logs: &'a [AuthorLog],
    /// How far each log is on disk here.
    pub durable: &'a [u64],
    /// How far each log was read for claims.
    pub read: &'a [u64],
    /// The claims that hold, by term.
    pub standing: &'a BTreeMap<u64, Standing>,
    /// The claims read and not judged.
    pub unjudged: &'a [Unjudged],
}

/// What a claim at `seq` of `author`'s log says its author held of every
/// log: its own to the entry before the claim, every other as far as the
/// claim's fences say. `None` when it names a log twice, its own, or one
/// of no machine.
pub fn named(claim: &Claim, author: usize, seq: u64, machines: usize) -> Option<Vec<u64>> {
    let mut held = vec![0u64; machines];
    let mut named = 0u32;
    for fence in &claim.fences {
        let of = fence.author as usize;
        if of >= machines || of == author || named & (1 << of) != 0 {
            return None;
        }
        named |= 1 << of;
        held[of] = fence.seq;
    }
    held[author] = seq.saturating_sub(1);
    Some(held)
}

/// Whether `held` goes as far as `named` in every log: a machine that held
/// the one could judge a claim that names the other.
pub fn reaches(held: &[u64], named: &[u64]) -> bool {
    held.len() == named.len() && held.iter().zip(named).all(|(held, named)| held >= named)
}

/// The judgment of a claim.
#[derive(Clone, Debug, PartialEq)]
pub enum Judged {
    /// It cannot be told yet: these logs are wanted as far as named first,
    /// or (with none named) a claim it may be built on is not judged yet.
    Waits(Vec<(usize, u64)>),
    Refused(String),
    Holds(Box<Standing>),
}

fn refused<T: Into<String>>(why: T) -> Judged {
    Judged::Refused(why.into())
}

/// Judges the claim at `seq` of `author`'s log. `claimed_before` is the
/// highest term an earlier claim in that log names (0 for none): a machine
/// claims a term once, and each of its claims a later one.
pub fn judge_claim(ground: &Ground<'_>, author: usize, seq: u64, claim: &Claim, claimed_before: u64) -> Judged {
    let machines = ground.logs.len();
    let order = &ground.sealed.view.charter.order;
    let leader_of = |term: u64| order[((term.max(1) - 1) % order.len() as u64) as usize] as usize;
    if claim.left == 0 || claim.term <= claim.left {
        return refused("a claim is of a later term than the one its author was in");
    }
    if leader_of(claim.term) != author {
        return refused(format!("term {} is machine {}'s to claim", claim.term, leader_of(claim.term)));
    }
    if claim.term <= claimed_before {
        return refused(format!("its author claimed term {claimed_before} before it"));
    }
    // Its machine's next term and no later one: a machine leads one term
    // in every round of the order. An operator's claim rests on no member's
    // word, and any later term its machine leads was taken: after a claim
    // of a term near the top of the range no machine had a term to claim,
    // and the lead could not pass again.
    let after = claim.left.max(claimed_before);
    if claim.term - after > order.len() as u64 {
        return refused(format!("it names term {}, more than a round after term {after}: a machine claims its next term", claim.term));
    }

    // What the claimant held: its own log to the entry before the claim,
    // and every other log as far as the claim says.
    let Some(held) = named(claim, author, seq, machines) else {
        return refused("it names a log twice, its own, or one of no machine");
    };
    let wanted: Vec<(usize, u64)> = (0..machines).filter(|of| ground.durable[*of] < held[*of]).map(|of| (of, held[of])).collect();
    if !wanted.is_empty() {
        return Judged::Waits(wanted);
    }
    for fence in &claim.fences {
        let of = fence.author as usize;
        if fence.seq > 0 && ground.logs[of].get(fence.seq).is_none_or(|entry| entry.hash != fence.hash.as_slice()) {
            return refused(format!("it names an entry of machine {of}'s log, and this machine holds another one there"));
        }
    }

    // The claim it is built on: the one of the highest term among those
    // the claimant held and could judge. A claim that names more of a log
    // than this one's author held was judged by nobody there: it is passed
    // by, here as on every machine, whether this machine judged it or not.
    // The operator's word builds on the term its machine was in, whatever
    // else it held.
    let within = |standing: &Standing| standing.seq <= held[standing.author] && reaches(&held, &standing.held);
    let all_read = (0..machines).all(|of| ground.read[of] >= held[of])
        && !ground.unjudged.iter().any(|waits| waits.seq <= held[waits.author] && reaches(&held, &waits.held));
    let base = if claim.by_operator {
        match ground.standing.get(&claim.left).filter(|standing| within(standing)) {
            Some(standing) => Some(standing),
            None if claim.left == 1 => None,
            None if all_read => return refused(format!("it leaves term {}, which no claim that holds began", claim.left)),
            None => return Judged::Waits(Vec::new()),
        }
    } else {
        if !all_read {
            return Judged::Waits(Vec::new());
        }
        let highest = ground.standing.values().rfind(|standing| within(standing));
        let term = highest.map_or(1, |standing| standing.term);
        if term != claim.left {
            return refused(format!("it leaves term {}; its author held the claim of term {term}", claim.left));
        }
        highest
    };

    // The state where the log of the leader before ends.
    let mut state = base.map_or_else(|| EpochState::new(ground.sealed), |standing| standing.start.clone());
    let former = state.leader();
    let fence = held[former];
    if fence < state.applied() {
        return refused(format!("its author did not hold the claim of term {}", claim.left));
    }
    // What the leader before wrote inside its fence is in effect, the end
    // of the epoch among it: the term then begins ended.
    for entry in ground.logs[former].range(state.applied() + 1, fence) {
        state.apply(entry);
    }
    let view = state.current();
    if !view.is_member(author) {
        return refused("its author is no member where the log of the leader before ends");
    }

    if !claim.by_operator {
        let mut said = 0u32;
        for at in &claim.gone {
            let of = at.author as usize;
            if of >= machines || at.seq == 0 || at.seq > held[of] {
                return refused("it rests on an entry its author did not hold");
            }
            let gone = ground.logs[of].get(at.seq).filter(|entry| entry.body.kind == frame::GONE).and_then(|entry| Gone::decode(entry.body.payload.as_slice()).ok());
            let Some(gone) = gone else {
                return refused(format!("it rests on an entry of machine {of} that says nobody is gone"));
            };
            if gone.upto.saturating_add(1) < claim.term {
                return refused(format!("machine {of} finds the leaders gone up to term {}; the claim needs term {}", gone.upto, claim.term - 1));
            }
            if said & (1 << of) != 0 {
                return refused(format!("it counts machine {of} twice"));
            }
            if let Some((log, head)) = gone.heads.iter().enumerate().take(machines).find(|(log, head)| **head > held[*log]) {
                return refused(format!("machine {of} held machine {log}'s log to entry {head}, and the claimant less"));
            }
            if view.is_member(of) {
                said |= 1 << of;
            }
        }
        let said = said.count_ones() as usize;
        if said < view.majority() {
            return refused(format!("it rests on the word of {said} of {} members; a majority is {}", view.count(), view.majority()));
        }
    }

    if !state.adopt(claim.term, seq) {
        return refused(format!("term {} is not later than the term it leaves", claim.term));
    }
    Judged::Holds(Box::new(Standing { term: claim.term, left: claim.left, author, seq, by_operator: claim.by_operator, fence, held, start: state }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{EntryRef, Fence, Remove};
    use crate::state::test_support::{chained, sealed_of_three};

    /// A leader's entry is settled when a majority holds it: the mark is
    /// the highest entry that many heads reach.
    #[test]
    fn a_leaders_log_is_settled_as_far_as_a_majority_holds_it() {
        assert_eq!(settled_mark(&[9, 7, 4], 2), 7, "two of three hold seven");
        assert_eq!(settled_mark(&[9, 9, 4], 2), 9);
        assert_eq!(settled_mark(&[9], 2), 0, "the leader alone is no majority of three");
        assert_eq!(settled_mark(&[9, 3], 2), 3);
        assert_eq!(settled_mark(&[5, 5, 5, 5, 5], 3), 5);
        assert_eq!(settled_mark(&[], 1), 0);
    }

    /// A member finds the leaders gone term by term, from the one it is
    /// in, and stops at the first that is not: that machine is the one to
    /// take over. With the leader itself heard, nobody is gone.
    #[test]
    fn the_leaders_are_found_gone_term_by_term_up_to_the_first_that_is_not() {
        let leader_of = |term: u64| ((term - 1) % 3) as usize;
        assert_eq!(gone_upto(1, 3, leader_of, |machine, _| machine == 0), Some(1), "the leader of term 1; machine 1 takes term 2");
        assert_eq!(gone_upto(1, 3, leader_of, |machine, _| machine <= 1), Some(2), "and the one after it: machine 2 takes term 3");
        assert_eq!(gone_upto(1, 3, leader_of, |machine, _| machine == 1), None, "the leader is heard");
        assert_eq!(gone_upto(3, 3, leader_of, |machine, _| machine != 1), Some(4), "the order goes round: terms 3 and 4 are machines 2 and 0");
        assert_eq!(gone_upto(1, 3, leader_of, |_, _| true), Some(3), "one round of the order at most");
        // A machine's place decides how long it has to be gone.
        assert_eq!(gone_upto(1, 3, leader_of, |_, place| place == 0), Some(1));

        assert_eq!(next_term_of(1, 1, 3, leader_of), Some(2));
        assert_eq!(next_term_of(0, 1, 3, leader_of), Some(4), "the leader's own next term is a round later");
        assert_eq!(next_term_of(2, 5, 3, leader_of), Some(6));
        assert_eq!(next_term_of(7, 1, 3, leader_of), None);
    }

    /// Three machines' logs: the leader's has four entries, the others say
    /// it is gone, and machine 1 claims term 2.
    struct Logs {
        sealed: Sealed,
        logs: Vec<AuthorLog>,
        standing: BTreeMap<u64, Standing>,
        unjudged: Vec<Unjudged>,
    }

    impl Logs {
        fn new() -> Self {
            let mut logs = vec![AuthorLog::default(); 3];
            for (author, log) in logs.iter_mut().enumerate() {
                chained(log, author as u32, 1, 0, frame::KEY, Vec::new());
            }
            for _ in 0..3 {
                chained(&mut logs[0], 0, 1, 0, frame::FINDING, b"text".to_vec());
            }
            Self { sealed: sealed_of_three(), logs, standing: BTreeMap::new(), unjudged: Vec::new() }
        }

        fn gone(&mut self, author: usize, upto: u64, heads: [u64; 3]) -> EntryRef {
            let payload = Gone { upto, heads: heads.to_vec() }.encode_to_vec();
            chained(&mut self.logs[author], author as u32, 1, 0, frame::GONE, payload)
        }

        /// What `author` holds of every other log, as a claim names it.
        fn fences(&self, author: usize) -> Vec<Fence> {
            (0..3)
                .filter(|of| *of != author)
                .map(|of| {
                    let seq = self.logs[of].head();
                    Fence { author: of as u32, seq, hash: self.logs[of].head_hash().map(|hash| hash.to_vec()).unwrap_or_default() }
                })
                .collect()
        }

        fn claim(&mut self, author: usize, claim: &Claim) -> u64 {
            chained(&mut self.logs[author], author as u32, 1, 0, frame::CLAIM, claim.encode_to_vec()).seq
        }

        fn judge(&self, author: usize, seq: u64, claim: &Claim) -> Judged {
            let heads: Vec<u64> = self.logs.iter().map(AuthorLog::head).collect();
            let ground = Ground { sealed: &self.sealed, logs: &self.logs, durable: &heads, read: &heads, standing: &self.standing, unjudged: &self.unjudged };
            judge_claim(&ground, author, seq, claim, 0)
        }
    }

    fn why(judged: Judged) -> String {
        match judged {
            Judged::Refused(why) => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// The machine that leads the next term claims it with the `gone`
    /// entries of a majority. The term begins at the claim, and the log of
    /// the leader before ends where the claimant held it.
    #[test]
    fn a_claim_that_rests_on_the_word_of_a_majority_holds() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [4, 1, 1]);
        let second = logs.gone(2, 1, [4, 1, 1]);
        let claim = Claim { term: 2, left: 1, fences: logs.fences(1), gone: vec![first, second], by_operator: false };
        let seq = logs.claim(1, &claim);
        let Judged::Holds(standing) = logs.judge(1, seq, &claim) else { panic!("the claim holds") };
        assert_eq!((standing.term, standing.left, standing.author, standing.seq, standing.fence), (2, 1, 1, seq, 4));
        assert_eq!((standing.start.term(), standing.start.leader(), standing.start.applied()), (2, 1, seq));
        assert_eq!(standing.start.fence(1), Some(4), "the first leader's log ends at its fourth entry");
    }

    /// One member's word is no majority of three, and neither is one
    /// member's word twice.
    #[test]
    fn a_claim_without_the_word_of_a_majority_is_refused() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [4, 1, 1]);
        let claim = Claim { term: 2, left: 1, fences: logs.fences(1), gone: vec![first], by_operator: false };
        let seq = logs.claim(1, &claim);
        assert_eq!(why(logs.judge(1, seq, &claim)), "it rests on the word of 1 of 3 members; a majority is 2");

        let twice = Claim { gone: vec![first, first], ..claim.clone() };
        assert_eq!(why(logs.judge(1, seq, &twice)), "it counts machine 1 twice");
        let none = Claim { gone: Vec::new(), ..claim };
        assert_eq!(why(logs.judge(1, seq, &none)), "it rests on the word of 0 of 3 members; a majority is 2");
    }

    /// The operator's word needs nobody else's.
    #[test]
    fn the_operators_claim_holds_without_anyones_word() {
        let mut logs = Logs::new();
        let claim = Claim { term: 3, left: 1, fences: logs.fences(2), gone: Vec::new(), by_operator: true };
        let seq = logs.claim(2, &claim);
        let Judged::Holds(standing) = logs.judge(2, seq, &claim) else { panic!("the claim holds") };
        assert_eq!((standing.term, standing.start.leader(), standing.by_operator), (3, 2, true));
    }

    /// A claim is its term's one leader's, of a later term than the one it
    /// leaves, and a machine claims a term once.
    #[test]
    fn a_claim_is_its_terms_one_leaders_and_of_a_later_term() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [4, 1, 1]);
        let second = logs.gone(2, 1, [4, 1, 1]);
        let claim = Claim { term: 2, left: 1, fences: logs.fences(2), gone: vec![first, second], by_operator: false };
        let seq = logs.claim(2, &claim);
        assert_eq!(why(logs.judge(2, seq, &claim)), "term 2 is machine 1's to claim");

        let fences = logs.fences(1);
        let earlier = Claim { term: 1, left: 1, fences: fences.clone(), gone: vec![first, second], by_operator: false };
        assert_eq!(why(logs.judge(1, 3, &earlier)), "a claim is of a later term than the one its author was in");

        let again = Claim { term: 2, left: 1, fences, gone: vec![first, second], by_operator: false };
        let heads: Vec<u64> = logs.logs.iter().map(AuthorLog::head).collect();
        let ground = Ground { sealed: &logs.sealed, logs: &logs.logs, durable: &heads, read: &heads, standing: &logs.standing, unjudged: &[] };
        assert_eq!(why(judge_claim(&ground, 1, 3, &again, 2)), "its author claimed term 2 before it");
    }

    /// A claim is judged on the logs as far as it names them: a machine
    /// that holds less waits and fetches, and one that holds another
    /// entry where the claim names one refuses.
    #[test]
    fn a_claim_waits_for_the_logs_it_names() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [4, 1, 1]);
        let second = logs.gone(2, 1, [4, 1, 1]);
        let claim = Claim { term: 2, left: 1, fences: logs.fences(1), gone: vec![first, second], by_operator: false };
        let seq = logs.claim(1, &claim);

        // This machine holds two entries of the leader's log, and one of the third machine's.
        let durable = [2, logs.logs[1].head(), 1];
        let ground = Ground { sealed: &logs.sealed, logs: &logs.logs, durable: &durable, read: &durable, standing: &logs.standing, unjudged: &[] };
        assert_eq!(judge_claim(&ground, 1, seq, &claim, 0), Judged::Waits(vec![(0, 4), (2, 2)]));

        // The logs are here and not read yet: a claim in them may be the one this is built on.
        let heads: Vec<u64> = logs.logs.iter().map(AuthorLog::head).collect();
        let read = [4, seq - 1, 1];
        let ground = Ground { sealed: &logs.sealed, logs: &logs.logs, durable: &heads, read: &read, standing: &logs.standing, unjudged: &[] };
        assert_eq!(judge_claim(&ground, 1, seq, &claim, 0), Judged::Waits(Vec::new()));

        let mut other = claim.clone();
        other.fences[0].hash = vec![9; 32];
        assert_eq!(why(logs.judge(1, seq, &other)), "it names an entry of machine 0's log, and this machine holds another one there");
    }

    /// What a claim says its author held, and whether a machine that held
    /// one set of logs could judge a claim that names another.
    #[test]
    fn a_claim_names_what_its_author_held_of_every_log() {
        let logs = Logs::new();
        let claim = Claim { term: 2, left: 1, fences: logs.fences(1), gone: Vec::new(), by_operator: true };
        assert_eq!(named(&claim, 1, 7, 3), Some(vec![4, 6, 1]), "its own log to the entry before the claim");
        let twice = Claim { fences: vec![claim.fences[0].clone(), claim.fences[0].clone()], ..claim.clone() };
        assert_eq!(named(&twice, 1, 7, 3), None);
        let own = Claim { fences: vec![Fence { author: 1, seq: 3, hash: Vec::new() }], ..claim.clone() };
        assert_eq!(named(&own, 1, 7, 3), None);
        assert!(reaches(&[4, 6, 1], &[4, 6, 1]) && reaches(&[5, 6, 1], &[4, 6, 1]));
        assert!(!reaches(&[9, 9, 0], &[4, 6, 1]), "one log short is short");
        assert!(!reaches(&[9, 9], &[4, 6, 1]) && !reaches(&[9, 9, 9, 9], &[4, 6, 1]), "of other machines");
    }

    /// A claim that is read and not judged yet is waited for by a later
    /// claim whose author held every log as far as it names them: that
    /// author could judge it, so it may be what the later claim is built
    /// on. One that names more than the later claim's author held is
    /// passed by: the judgment does not wait for it.
    #[test]
    fn a_claim_in_reach_that_is_not_judged_yet_is_waited_for() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [4, 1, 1]);
        let second = logs.gone(2, 1, [4, 1, 1]);
        let two = Claim { term: 2, left: 1, fences: logs.fences(1), gone: vec![first, second], by_operator: false };
        let at = logs.claim(1, &two);
        let third = logs.gone(2, 2, [4, at, 2]);
        let fourth = logs.gone(0, 2, [4, at, 2]);
        let three = Claim { term: 3, left: 1, fences: logs.fences(2), gone: vec![third, fourth], by_operator: false };
        let seq = logs.claim(2, &three);

        // The claim of term 2 is read here and not judged; the claimant of term 3 held all it names.
        let held = named(&two, 1, at, 3).unwrap();
        logs.unjudged.push(Unjudged { author: 1, seq: at, term: 2, claimed_before: 0, held });
        assert_eq!(logs.judge(2, seq, &three), Judged::Waits(Vec::new()));

        // Judged, it holds, and the claim of term 3 left the wrong term.
        logs.unjudged.clear();
        let Judged::Holds(standing) = logs.judge(1, at, &two) else { panic!("the claim of term 2 holds") };
        logs.standing.insert(2, *standing);
        assert_eq!(why(logs.judge(2, seq, &three)), "it leaves term 1; its author held the claim of term 2");

        // A claim that names more of the first log than the claimant of term 3 held is no part of that judgment.
        logs.standing.clear();
        let mut far = named(&two, 1, at, 3).unwrap();
        far[0] = 99;
        logs.unjudged.push(Unjudged { author: 1, seq: at, term: 2, claimed_before: 0, held: far.clone() });
        assert!(matches!(logs.judge(2, seq, &three), Judged::Holds(_)), "passed by while it is not judged");
        let Judged::Holds(mut standing) = logs.judge(1, at, &two) else { panic!("the claim of term 2 holds") };
        standing.held = far;
        logs.unjudged.clear();
        logs.standing.insert(2, *standing);
        let Judged::Holds(built) = logs.judge(2, seq, &three) else { panic!("passed by where it holds, too") };
        assert_eq!((built.term, built.left, built.start.former_leaders()), (3, 1, vec![(1, 0), (3, 2)]));
    }

    /// What a member held when it said the leader was gone, the claimant
    /// holds too: an entry the leader settled with that member is then
    /// inside the fence.
    #[test]
    fn a_claim_holds_every_log_as_far_as_the_word_it_rests_on_names() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [3, 1, 1]);
        let second = logs.gone(2, 1, [4, 1, 1]);
        let mut fences = logs.fences(1);
        // The claimant held three entries of the leader's log; the third machine had held four.
        fences[0] = Fence { author: 0, seq: 3, hash: logs.logs[0].get(3).unwrap().hash.to_vec() };
        let claim = Claim { term: 2, left: 1, fences, gone: vec![first, second], by_operator: false };
        let seq = logs.claim(1, &claim);
        assert_eq!(why(logs.judge(1, seq, &claim)), "machine 2 held machine 0's log to entry 4, and the claimant less");

        let stale = Claim { gone: vec![first, EntryRef { author: 2, seq: 9 }], ..claim.clone() };
        assert_eq!(why(logs.judge(1, seq, &stale)), "it rests on an entry its author did not hold");
        let no_word = Claim { gone: vec![first, EntryRef { author: 2, seq: 1 }], ..claim };
        assert_eq!(why(logs.judge(1, seq, &no_word)), "it rests on an entry of machine 2 that says nobody is gone");
    }

    /// A member's word counts for the terms it names: one that found the
    /// first leader gone says nothing of the second.
    #[test]
    fn a_members_word_counts_for_the_terms_it_names() {
        let mut logs = Logs::new();
        let first = logs.gone(0, 1, [4, 1, 1]);
        let second = logs.gone(1, 1, [5, 1, 1]);
        let claim = Claim { term: 3, left: 1, fences: logs.fences(2), gone: vec![first, second], by_operator: false };
        let seq = logs.claim(2, &claim);
        assert_eq!(why(logs.judge(2, seq, &claim)), "machine 0 finds the leaders gone up to term 1; the claim needs term 2");

        let further = logs.gone(0, 2, [5, 2, 2]);
        let more = logs.gone(1, 2, [6, 2, 2]);
        let claim = Claim { term: 3, left: 1, fences: logs.fences(2), gone: vec![further, more], by_operator: false };
        let seq = logs.claim(2, &claim);
        assert!(matches!(logs.judge(2, seq, &claim), Judged::Holds(_)));
    }

    /// The members are those where the log of the leader before ends: a
    /// machine that leader removed inside the fence has no word, and
    /// claims nothing.
    #[test]
    fn the_members_are_those_where_the_log_of_the_leader_before_ends() {
        let mut logs = Logs::new();
        chained(&mut logs.logs[0], 0, 1, 4, frame::REMOVE, Remove { member: 2, reason: "it left".into() }.encode_to_vec());
        let first = logs.gone(1, 1, [5, 1, 1]);
        let second = logs.gone(2, 1, [5, 1, 1]);
        let claim = Claim { term: 2, left: 1, fences: logs.fences(1), gone: vec![first, second], by_operator: false };
        let seq = logs.claim(1, &claim);
        assert_eq!(why(logs.judge(1, seq, &claim)), "it rests on the word of 1 of 2 members; a majority is 2");

        let own = Claim { term: 3, left: 1, fences: logs.fences(2), gone: Vec::new(), by_operator: true };
        let seq = logs.claim(2, &own);
        assert_eq!(why(logs.judge(2, seq, &own)), "its author is no member where the log of the leader before ends");
    }

    /// A claim is built on the claim of the highest term its author held.
    /// One that leaves an earlier term, though its author held a later
    /// claim, is refused; the operator's word builds on the term its
    /// machine was in.
    #[test]
    fn a_claim_is_built_on_the_claim_of_the_highest_term_its_author_held() {
        let mut logs = Logs::new();
        let first = logs.gone(1, 1, [4, 1, 1]);
        let second = logs.gone(2, 1, [4, 1, 1]);
        let two = Claim { term: 2, left: 1, fences: logs.fences(1), gone: vec![first, second], by_operator: false };
        let seq = logs.claim(1, &two);
        let Judged::Holds(standing) = logs.judge(1, seq, &two) else { panic!("the claim holds") };
        logs.standing.insert(2, *standing);

        // The third machine and the first find the second gone too, and the third claims term 3.
        let third = logs.gone(2, 2, [4, seq, 2]);
        let fourth = logs.gone(0, 2, [4, seq, 2]);
        let skipping = Claim { term: 3, left: 1, fences: logs.fences(2), gone: vec![third, fourth], by_operator: false };
        let at = logs.claim(2, &skipping);
        assert_eq!(why(logs.judge(2, at, &skipping)), "it leaves term 1; its author held the claim of term 2");

        let building = Claim { term: 3, left: 2, fences: logs.fences(2), gone: vec![third, fourth], by_operator: false };
        let at = logs.claim(2, &building);
        let Judged::Holds(standing) = logs.judge(2, at, &building) else { panic!("the claim holds") };
        assert_eq!((standing.start.term(), standing.start.fence(1), standing.start.fence(2)), (3, Some(4), Some(logs.logs[1].head())));
        assert_eq!(standing.start.former_leaders(), [(1, 0), (2, 1), (3, 2)]);

        // The operator's word on a machine that never held the claim of term 2 builds on term 1.
        let mut apart = Logs::new();
        let own = Claim { term: 3, left: 1, fences: apart.fences(2), gone: Vec::new(), by_operator: true };
        let at = apart.claim(2, &own);
        assert!(matches!(apart.judge(2, at, &own), Judged::Holds(_)));
        let unknown = Claim { left: 2, ..own };
        assert_eq!(why(apart.judge(2, at, &unknown)), "it leaves term 2, which no claim that holds began");
    }
}
