//! The epoch's coordinated state, and the verdict on an entry.
//!
//! What every member has to agree on is written by the term's leader alone,
//! in its own log: the frame's versions, who was removed, a pause, a new
//! key generation, the end. A term has one possible leader
//! (`CharterView::leader_of`), and it becomes the leader by its `claim`,
//! which also names where each former leader's log ends for the epoch (the
//! fence). So the state is a fold over the leaders' logs, term by term, and
//! nothing is ever merged.
//!
//! Every entry names the state its author had applied when it wrote: the
//! term, and how far into that term's leader's log. The verdict on an
//! entry (in effect, or refused, and why) is a function of the entry and
//! of that state alone, never of when the entry arrived, so every member
//! reaches the same one.

use std::collections::BTreeMap;

use prost::Message as _;

use crate::charter::Sealed;
use crate::frame::{self, Class, Who};
use crate::id::Generation;
use crate::log::Entry;
use crate::proto::{Claim, Declare, Frame, Outcome, Ratify, Rekey, Remove};

/// The coordinated state at one point of the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    /// Bit `i`: machine `i` is a member.
    pub members: u32,
    /// The frame's version in effect.
    pub frame: u32,
    /// The leader paused the epoch's work.
    pub paused: bool,
}

impl View {
    pub fn is_member(&self, member: usize) -> bool {
        member < 32 && self.members & (1 << member) != 0
    }

    pub fn count(&self) -> usize {
        self.members.count_ones() as usize
    }

    /// How many members are more than half of them.
    pub fn majority(&self) -> usize {
        self.count() / 2 + 1
    }
}

/// One term's leader, and the part of its log it led with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TermInfo {
    leader: usize,
    /// The first entry of the leader's log that is of this term: its claim
    /// (or its first entry, in term 1).
    from: u64,
    /// Once a later term was claimed: the last entry of this term's leader
    /// that is in effect.
    fence: Option<u64>,
}

/// A change of the coordinated state, where it took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Change {
    term: u64,
    seq: u64,
    view: View,
}

/// What became of an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    InEffect,
    /// Not in effect, for this reason. The entry stays in its author's log
    /// and is never delivered.
    Refused(String),
    /// It cannot be told yet: the term's claim is not held.
    NeedsClaim(u64),
    /// It cannot be told yet: the term's leader's log is not applied as far
    /// as the entry's author had applied it.
    NeedsLeader { term: u64, upto: u64 },
}

/// What applying a leader's state entry changed.
#[derive(Clone, Debug, PartialEq)]
pub enum Applied {
    /// Nothing of the coordinated state (a work entry of the leader's, a
    /// start's key).
    Nothing,
    Frame(u32),
    Removed(usize),
    Rekeyed { generation: Generation, check: Vec<u8> },
    Paused(bool),
    Ended(Outcome),
    /// A state entry that does not hold (a frame the epoch cannot have, a
    /// removal of nobody): it changes nothing, and why.
    Void(String),
}

/// The fold.
#[derive(Clone, Debug, PartialEq)]
pub struct EpochState {
    order: Vec<usize>,
    initial: View,
    /// Every version the frame has had; a version is its index.
    frames: Vec<Frame>,
    /// The highest number a declared kind has had.
    ordinals_used: u32,
    terms: BTreeMap<u64, TermInfo>,
    changes: Vec<Change>,
    /// How far the current term's leader's log is applied.
    applied: u64,
    /// The bus's key generation in effect; the default while the leader
    /// has announced none.
    generation: Generation,
    /// What tells a holder it has that generation's key.
    check: Vec<u8>,
    /// The bus needs a key generation its leader has not announced: the
    /// first one, or one that a member removed since the last does not
    /// hold.
    rekey_owed: bool,
    /// The leader declared the epoch's end: part of the fold.
    ended: Option<Outcome>,
    /// The entry that declared it: the term, and the place in that term's
    /// leader's log.
    ended_at: Option<(u64, u64)>,
    /// A member's operator ended the epoch, and the word is held here. It
    /// is no part of the fold: the leaders' logs are applied as before, so
    /// that the members agree on everything else whenever the word
    /// reached each of them.
    voided: bool,
    /// The epoch ended while this machine was away, as a sealed ledger's
    /// statement said: held here as an operator's void is, and no part of
    /// the fold.
    closed_elsewhere: Option<Outcome>,
}

fn refused<T: Into<String>>(why: T) -> Verdict {
    Verdict::Refused(why.into())
}

impl EpochState {
    /// The state an epoch starts in: the machines that accepted are its
    /// members, the charter's frame is version 0, the order's first leads
    /// term 1 from its log's first entry, and the bus has no key yet.
    pub fn new(sealed: &Sealed) -> Self {
        let members = sealed.members().fold(0u32, |mask, member| mask | (1 << member));
        let frame = sealed.view.charter.frame.clone().unwrap_or_default();
        let order: Vec<usize> = sealed.view.charter.order.iter().map(|m| *m as usize).collect();
        let mut terms = BTreeMap::new();
        terms.insert(1, TermInfo { leader: order[0], from: 1, fence: None });
        Self {
            order,
            initial: View { members, frame: 0, paused: false },
            ordinals_used: frame::highest_ordinal(&frame),
            frames: vec![frame],
            terms,
            changes: Vec::new(),
            applied: 0,
            generation: Generation::default(),
            check: Vec::new(),
            rekey_owed: true,
            ended: None,
            ended_at: None,
            voided: false,
            closed_elsewhere: None,
        }
    }

    /// The one machine that can lead `term`.
    pub fn leader_of(&self, term: u64) -> usize {
        self.order[((term.max(1) - 1) % self.order.len() as u64) as usize]
    }

    /// The term in effect: the highest one whose claim is held.
    pub fn term(&self) -> u64 {
        self.terms.keys().next_back().copied().unwrap_or(1)
    }

    pub fn leader(&self) -> usize {
        self.leader_of(self.term())
    }

    /// How far the current term's leader's log is applied: what an entry
    /// written now names as its `leader_seq`.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// The first entry of the current term's leader's log that is of this
    /// term.
    pub fn term_from(&self) -> u64 {
        self.terms.get(&self.term()).map_or(1, |info| info.from)
    }

    pub fn current(&self) -> View {
        self.changes.last().map_or(self.initial, |change| change.view)
    }

    pub fn frame(&self) -> &Frame {
        &self.frames[self.current().frame as usize]
    }

    /// The frame's version `version`, when the epoch has had it.
    pub fn frame_of(&self, version: u32) -> Option<&Frame> {
        self.frames.get(version as usize)
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// What the leader announced of the generation's key: a holder
    /// compares it with the key it was handed.
    pub fn check(&self) -> &[u8] {
        &self.check
    }

    /// Whether the leader owes the bus a key generation.
    pub fn rekey_owed(&self) -> bool {
        self.rekey_owed && self.ended().is_none()
    }

    /// The highest number a kind of this epoch has had, in any version of
    /// its frame.
    pub fn ordinals_used(&self) -> u32 {
        self.ordinals_used
    }

    /// How the epoch ended, when it did: an operator's void wherever it is
    /// held, else what the leader declared, as the logs say it or, on a
    /// machine that was away, as a sealed ledger's statement did.
    pub fn ended(&self) -> Option<Outcome> {
        if self.voided { Some(Outcome::Voided) } else { self.ended.or(self.closed_elsewhere) }
    }

    /// The leader's `declare` that ended the epoch, when one did: the term
    /// it was written in and its place in that term's leader's log. An
    /// operator's void is no entry of the fold and has no place here.
    pub fn ended_at(&self) -> Option<(u64, u64)> {
        self.ended_at
    }

    /// The entry that paused the epoch, while it is paused: the term it
    /// was written in and its place in that term's leader's log. The same
    /// at every member that applied it.
    pub fn paused_at(&self) -> Option<(u64, u64)> {
        if !self.current().paused {
            return None;
        }
        let (mut at, mut before) = (None, self.initial.paused);
        for change in &self.changes {
            if change.view.paused && !before {
                at = Some((change.term, change.seq));
            }
            before = change.view.paused;
        }
        at
    }

    /// This state without the operator's void and without an end taken
    /// from a sealed ledger: what the leaders' logs alone make of the
    /// epoch.
    pub fn fold(&self) -> Self {
        Self { voided: false, closed_elsewhere: None, ..self.clone() }
    }

    pub fn is_voided(&self) -> bool {
        self.voided
    }

    /// The fence of a term that is over, for its leader's log.
    pub fn fence(&self, term: u64) -> Option<u64> {
        self.terms.get(&term).and_then(|info| info.fence)
    }

    /// The machines that have led, each with the last term it led: what a
    /// claim has to fence.
    pub fn former_leaders(&self) -> Vec<(u64, usize)> {
        self.terms.iter().map(|(term, info)| (*term, info.leader)).collect()
    }

    /// The state as an author had it who had applied `seq` of term
    /// `term`'s leader's log.
    fn view_at(&self, term: u64, seq: u64) -> View {
        self.changes
            .iter()
            .rev()
            .find(|change| change.term < term || (change.term == term && change.seq <= seq))
            .map_or(self.initial, |change| change.view)
    }

    /// Any member's `void` ends the epoch where it is held: an operator's
    /// stop waits for no leader, and stands over what the leader declared.
    pub fn void(&mut self) {
        self.voided = true;
    }

    /// The epoch ended while this machine was away, and no member is left
    /// to tell it: the leader's `declare` was read from a sealed ledger
    /// (`ledger::read_statement`). It is held here as a void is. The logs
    /// are applied as before, and say the same once they are here.
    pub fn end_elsewhere(&mut self, outcome: Outcome) {
        if self.ended.is_none() {
            self.closed_elsewhere = Some(outcome);
        }
    }

    /// The end this machine took from a sealed ledger, while its logs have
    /// not said the end themselves.
    pub fn ended_elsewhere(&self) -> Option<Outcome> {
        self.closed_elsewhere
    }

    /// Takes a claim that holds (`failover::judge_claim`): the term begins
    /// at the claim's place in its author's log, and the log of the leader
    /// before ends, for the epoch, where it is applied now. The caller
    /// applied it as far as the claimant held it: that is the fence.
    pub fn adopt(&mut self, term: u64, claim_seq: u64) -> bool {
        if term <= self.term() {
            return false;
        }
        let applied = self.applied;
        if let Some(info) = self.terms.values_mut().next_back() {
            info.fence = Some(applied);
        }
        self.terms.insert(term, TermInfo { leader: self.leader_of(term), from: claim_seq, fence: None });
        // The claim itself is the term's first entry and changes nothing
        // else: the term's log is applied from the entry after it.
        self.applied = claim_seq;
        true
    }

    /// Applies the entry of the current term's leader that follows what
    /// was applied. The caller hands them in order, each once, and only
    /// what a majority holds (or what a later claim fenced in).
    pub fn apply(&mut self, entry: &Entry) -> Applied {
        let term = self.term();
        self.applied = entry.body.seq;
        if self.ended.is_some() {
            return Applied::Nothing;
        }
        let mut view = self.current();
        let applied = match entry.body.kind.as_str() {
            frame::RATIFY => match Ratify::decode(entry.body.payload.as_slice()).ok().and_then(|ratify| ratify.frame) {
                Some(next) => match frame::check_next(self.frame(), &next, self.ordinals_used) {
                    Ok(()) => {
                        self.ordinals_used = self.ordinals_used.max(frame::highest_ordinal(&next));
                        view.frame = next.version;
                        self.frames.push(next);
                        Applied::Frame(view.frame)
                    }
                    Err(fault) => Applied::Void(fault.0),
                },
                None => Applied::Void("a ratification without a frame".to_string()),
            },
            frame::REMOVE => match Remove::decode(entry.body.payload.as_slice()) {
                Ok(remove) if view.is_member(remove.member as usize) && remove.member as usize != entry.body.author as usize => {
                    view.members &= !(1 << remove.member);
                    self.rekey_owed = true;
                    Applied::Removed(remove.member as usize)
                }
                Ok(remove) => Applied::Void(format!("machine {} is no member the leader can remove", remove.member)),
                Err(e) => Applied::Void(format!("a removal that does not read: {e}")),
            },
            frame::REKEY => match Rekey::decode(entry.body.payload.as_slice()) {
                Ok(rekey) => {
                    let generation = Generation { term: rekey.key_term, n: rekey.key_generation };
                    // The next generation and no other: this term's first,
                    // or the one after the generation in effect, which is
                    // what a leader writes. Any later one was taken: after
                    // a generation at the top of the range no leader's next
                    // one was later, and no key could follow a removal for
                    // the rest of the epoch.
                    let term = self.term();
                    let next = if self.generation.term == term { Generation { term, n: self.generation.n + 1 } } else { Generation { term, n: 1 } };
                    if generation == next {
                        self.generation = generation;
                        self.check.clone_from(&rekey.check);
                        self.rekey_owed = false;
                        Applied::Rekeyed { generation, check: rekey.check }
                    } else {
                        Applied::Void("a key generation that is not the next one after the one in effect".to_string())
                    }
                }
                Err(e) => Applied::Void(format!("a rekey that does not read: {e}")),
            },
            frame::PAUSE | frame::RESUME => {
                view.paused = entry.body.kind == frame::PAUSE;
                Applied::Paused(view.paused)
            }
            frame::DECLARE => match Declare::decode(entry.body.payload.as_slice()).map(|declare| Outcome::try_from(declare.outcome)) {
                Ok(Ok(outcome @ (Outcome::Satisfied | Outcome::Broken))) => {
                    self.ended = Some(outcome);
                    self.ended_at = Some((term, entry.body.seq));
                    // The logs say the end now: what a sealed ledger said
                    // of it before is theirs to say.
                    self.closed_elsewhere = None;
                    Applied::Ended(outcome)
                }
                _ => Applied::Void("the leader declares an epoch satisfied or broken".to_string()),
            },
            _ => Applied::Nothing,
        };
        if view != self.current() {
            self.changes.push(Change { term, seq: entry.body.seq, view });
        }
        applied
    }

    /// The claim an entry of kind `claim` carries, when it reads.
    pub fn claim_of(entry: &Entry) -> Option<Claim> {
        (entry.body.kind == frame::CLAIM).then(|| Claim::decode(entry.body.payload.as_slice()).ok()).flatten()
    }

    /// The verdict on an entry. An entry that is refused stays in its
    /// author's log, since the chain needs it, and is never delivered.
    pub fn verdict(&self, entry: &Entry) -> Verdict {
        let body = &entry.body;
        let author = body.author as usize;
        let (term, upto) = (body.term, body.leader_seq);
        let Some(info) = self.terms.get(&term) else {
            return if term > self.term() { Verdict::NeedsClaim(term) } else { refused(format!("no term {term} was claimed")) };
        };
        // The state its author wrote under has to be known here.
        match info.fence {
            Some(fence) if upto > fence => {
                return refused("its author had applied entries of a former leader that are not in effect");
            }
            None if upto > self.applied => return Verdict::NeedsLeader { term, upto },
            _ => {}
        }
        let view = self.view_at(term, upto);
        if !view.is_member(author) {
            return refused("its author is no member there");
        }
        if body.frame_version != view.frame {
            return refused(format!("it was written under frame version {}; version {} was in effect there", body.frame_version, view.frame));
        }
        let Some(rule) = frame::rule(&self.frames[view.frame as usize], &body.kind) else {
            return refused(format!("the frame's version {} declares no kind \"{}\"", view.frame, body.kind));
        };
        if rule.may_send == Who::Leader {
            if author != info.leader {
                return refused(format!("the kind \"{}\" is the leader's, and its author did not lead term {term}", body.kind));
            }
            if info.fence.is_some_and(|fence| body.seq > fence) {
                return refused(format!("its author led term {term}, and wrote it after that term's log ended for the epoch"));
            }
            if body.seq < info.from {
                return refused(format!("its author wrote it before it led term {term}"));
            }
        }
        if body.payload.len() > rule.max_bytes {
            return refused(format!("its kind \"{}\" takes {} bytes; it has {}", body.kind, rule.max_bytes, body.payload.len()));
        }
        if rule.class == Class::Work {
            if view.paused {
                return refused("the epoch's work was paused there");
            }
            if let Some(stranger) = body.to.iter().find(|to| !view.is_member(**to as usize)) {
                return refused(format!("it is addressed to machine {stranger}, which is no member there"));
            }
        }
        Verdict::InEffect
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::chain::fake::FakeTrust;
    use crate::charter::test_support::{NAMES, answer_of, charter_of};
    use crate::charter::CharterView;
    use crate::log::AuthorLog;
    use crate::proto::{EntryRef, Envelope, EnvelopeBody, SealedCharter, Verdict as Clearance};

    /// A sealed charter of the three test machines, all of which accepted.
    pub(crate) fn sealed_of_three() -> Sealed {
        let view = CharterView::read(&charter_of(&NAMES).encode_to_vec(), &FakeTrust).unwrap();
        let acceptances = (0..3).map(|member| answer_of(&view, member, true, Clearance::Allow)).collect();
        Sealed::read(&SealedCharter { charter: view.bytes.clone(), acceptances, set: None }, &FakeTrust).unwrap()
    }

    /// The next entry of `log`, naming the one before it, written in `term`
    /// with `leader_seq` of that term's leader's log applied; it is taken
    /// into the log.
    pub(crate) fn chained(log: &mut AuthorLog, author: u32, term: u64, leader_seq: u64, kind: &str, payload: Vec<u8>) -> EntryRef {
        let body = EnvelopeBody {
            epoch_id: vec![3; 16],
            author,
            seq: log.head() + 1,
            prev: log.head_hash().map(|hash| hash.to_vec()).unwrap_or_default(),
            start_id: u64::from(author) + 1,
            term,
            leader_seq,
            frame_version: 0,
            kind: kind.to_string(),
            to: Vec::new(),
            re: None,
            wall_ms: 0,
            payload,
        };
        let entry = Entry::read(Envelope { body: body.encode_to_vec(), signature: vec![0; 64] }).unwrap();
        let at = EntryRef { author, seq: entry.body.seq };
        assert!(log.append(entry), "the next entry of its log");
        at
    }

    /// An entry of `author` at `seq`, written in `term` with `leader_seq`
    /// of that term's leader's log applied, under frame `version`.
    pub(crate) fn entry_at(author: u32, seq: u64, term: u64, leader_seq: u64, version: u32, kind: &str, payload: Vec<u8>) -> Entry {
        let body = EnvelopeBody {
            epoch_id: vec![3; 16],
            author,
            seq,
            prev: Vec::new(),
            start_id: u64::from(author) + 1,
            term,
            leader_seq,
            frame_version: version,
            kind: kind.to_string(),
            to: Vec::new(),
            re: None,
            wall_ms: 0,
            payload,
        };
        Entry::read(Envelope { body: body.encode_to_vec(), signature: vec![0; 64] }).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{entry_at, sealed_of_three};
    use super::*;
    use crate::proto::{KindDecl, Sender};

    fn frame_with(version: u32, kinds: &[(&str, u32)]) -> Frame {
        Frame {
            version,
            terms: Vec::new(),
            kinds: kinds
                .iter()
                .map(|(name, ordinal)| KindDecl {
                    name: (*name).to_string(),
                    may_send: Sender::Any as i32,
                    expects_answer: false,
                    max_bytes: 64,
                    meaning: "a challenge to a finding".to_string(),
                    ordinal: *ordinal,
                    by: 0,
                })
                .collect(),
        }
    }

    fn ratify(frame: Frame) -> Vec<u8> {
        Ratify { proposal: None, frame: Some(frame) }.encode_to_vec()
    }

    /// The epoch starts with the machines that accepted as its members,
    /// the charter's frame, the order's first as leader, and nothing
    /// applied.
    #[test]
    fn an_epoch_starts_from_its_sealed_charter() {
        let state = EpochState::new(&sealed_of_three());
        assert_eq!((state.term(), state.leader(), state.applied()), (1, 0, 0));
        assert_eq!(state.current(), View { members: 0b111, frame: 0, paused: false });
        assert_eq!((state.current().count(), state.current().majority()), (3, 2));
        assert_eq!((1..=5).map(|term| state.leader_of(term)).collect::<Vec<_>>(), [0, 1, 2, 0, 1]);
        assert_eq!(state.generation(), Generation::default(), "the bus has no key before the leader announces one");
        assert!(state.rekey_owed());
        assert_eq!(state.ended(), None);
    }

    /// Only the term's leader sends a task: one from another member is
    /// refused, by every member alike, and stays out of the work.
    #[test]
    fn a_task_from_a_member_that_is_not_the_leader_is_refused() {
        let state = EpochState::new(&sealed_of_three());
        let from_the_leader = entry_at(0, 2, 1, 0, 0, frame::TASK, b"compare the archives".to_vec());
        assert_eq!(state.verdict(&from_the_leader), Verdict::InEffect);
        let from_a_member = entry_at(1, 2, 1, 0, 0, frame::TASK, b"compare the archives".to_vec());
        assert_eq!(
            state.verdict(&from_a_member),
            Verdict::Refused("the kind \"task\" is the leader's, and its author did not lead term 1".into())
        );
        // What any member may send.
        for kind in [frame::ASK, frame::REPORT, frame::DECLINE, frame::FINDING, frame::POLL, frame::PROPOSE, frame::ANSWER] {
            assert_eq!(state.verdict(&entry_at(2, 2, 1, 0, 0, kind, b"text".to_vec())), Verdict::InEffect, "{kind}");
        }
        let declare = entry_at(2, 3, 1, 0, 0, frame::DECLARE, Vec::new());
        assert!(matches!(state.verdict(&declare), Verdict::Refused(why) if why.contains("is the leader's")), "nor does a member end the epoch");
    }

    /// A kind the frame does not declare is refused. Once the leader
    /// ratified a frame that declares it, it is taken from that version on:
    /// an entry written under the version before stays refused, and one
    /// written under the new version before its author could have applied
    /// it waits.
    #[test]
    fn a_kind_the_leader_ratified_is_taken_from_that_version_on() {
        let mut state = EpochState::new(&sealed_of_three());
        let early = entry_at(1, 2, 1, 0, 0, "challenge", b"that finding is wrong".to_vec());
        assert_eq!(state.verdict(&early), Verdict::Refused("the frame's version 0 declares no kind \"challenge\"".into()));

        let ahead = entry_at(1, 3, 1, 2, 1, "challenge", b"that finding is wrong".to_vec());
        assert_eq!(state.verdict(&ahead), Verdict::NeedsLeader { term: 1, upto: 2 }, "the leader's second entry is not applied here yet");

        assert_eq!(state.apply(&entry_at(0, 1, 1, 0, 0, frame::KEY, Vec::new())), Applied::Nothing);
        assert_eq!(state.apply(&entry_at(0, 2, 1, 1, 0, frame::RATIFY, ratify(frame_with(1, &[("challenge", 1)])))), Applied::Frame(1));
        assert_eq!((state.applied(), state.current().frame), (2, 1));

        assert_eq!(state.verdict(&ahead), Verdict::InEffect);
        assert_eq!(state.verdict(&early), Verdict::Refused("the frame's version 0 declares no kind \"challenge\"".into()), "written before it was declared");
        let stale = entry_at(2, 2, 1, 2, 0, frame::FINDING, b"text".to_vec());
        assert_eq!(
            state.verdict(&stale),
            Verdict::Refused("it was written under frame version 0; version 1 was in effect there".into()),
            "its author had applied the new frame and wrote under the old one"
        );
        let large = entry_at(1, 4, 1, 2, 1, "challenge", vec![b'x'; 65]);
        assert_eq!(state.verdict(&large), Verdict::Refused("its kind \"challenge\" takes 64 bytes; it has 65".into()));
    }

    /// A frame the epoch cannot have changes nothing, and neither does a
    /// second version that reuses a number: the frame in effect stays.
    #[test]
    fn a_ratification_that_does_not_hold_changes_nothing() {
        let mut state = EpochState::new(&sealed_of_three());
        state.apply(&entry_at(0, 1, 1, 0, 0, frame::RATIFY, ratify(frame_with(1, &[("challenge", 1), ("yield", 2)]))));
        let skipped = state.apply(&entry_at(0, 2, 1, 1, 1, frame::RATIFY, ratify(frame_with(3, &[]))));
        assert_eq!(skipped, Applied::Void("the frame's next version is 2; this one says 3".into()));
        let reused = state.apply(&entry_at(0, 3, 1, 2, 1, frame::RATIFY, ratify(frame_with(2, &[("merge", 2)]))));
        assert_eq!(reused, Applied::Void("kind \"merge\" is new and takes a number above 2".into()));
        assert_eq!(state.apply(&entry_at(0, 4, 1, 3, 1, frame::RATIFY, Vec::new())), Applied::Void("a ratification without a frame".into()));
        assert_eq!((state.current().frame, state.frame().kinds.len(), state.applied()), (1, 2, 4));
    }

    /// The leader removes a member; from there on its entries are no
    /// member's, and work addressed to it is refused. The majority is of
    /// the members that remain.
    #[test]
    fn a_member_the_leader_removed_is_no_member_from_there_on() {
        let mut state = EpochState::new(&sealed_of_three());
        let before = entry_at(2, 2, 1, 0, 0, frame::FINDING, b"text".to_vec());
        let removal = entry_at(0, 1, 1, 0, 0, frame::REMOVE, Remove { member: 2, reason: "it left".into() }.encode_to_vec());
        assert_eq!(state.apply(&removal), Applied::Removed(2));
        assert_eq!(state.current().members, 0b011);
        assert_eq!(state.current().majority(), 2, "both of the two that remain");

        assert_eq!(state.verdict(&before), Verdict::InEffect, "what it wrote before it was removed stands");
        let after = entry_at(2, 3, 1, 1, 0, frame::FINDING, b"text".to_vec());
        assert_eq!(state.verdict(&after), Verdict::Refused("its author is no member there".into()));
        let mut to_it = entry_at(0, 2, 1, 1, 0, frame::TASK, b"work".to_vec());
        to_it.body.to = vec![2];
        assert_eq!(state.verdict(&to_it), Verdict::Refused("it is addressed to machine 2, which is no member there".into()));

        let itself = entry_at(0, 3, 1, 2, 0, frame::REMOVE, Remove { member: 0, reason: String::new() }.encode_to_vec());
        assert!(matches!(state.apply(&itself), Applied::Void(_)), "the leader does not remove itself");
        let again = entry_at(0, 4, 1, 3, 0, frame::REMOVE, Remove { member: 2, reason: String::new() }.encode_to_vec());
        assert!(matches!(state.apply(&again), Applied::Void(_)));
    }

    /// The leader owes the bus a key generation at the start, and again
    /// after a removal: the member that is out held the one before.
    #[test]
    fn a_removal_leaves_the_leader_owing_the_bus_a_key() {
        let mut state = EpochState::new(&sealed_of_three());
        let rekey = |n: u64| Rekey { key_term: 1, key_generation: n, check: vec![n as u8; 8] }.encode_to_vec();
        assert!(state.rekey_owed(), "the first generation");
        state.apply(&entry_at(0, 1, 1, 0, 0, frame::REKEY, rekey(1)));
        assert!(!state.rekey_owed());
        assert_eq!((state.generation(), state.check()), (Generation { term: 1, n: 1 }, &[1u8; 8][..]));
        state.apply(&entry_at(0, 2, 1, 1, 0, frame::REMOVE, Remove { member: 2, reason: "it left".into() }.encode_to_vec()));
        assert!(state.rekey_owed(), "the member that is out held the generation before");
        state.apply(&entry_at(0, 3, 1, 2, 0, frame::REKEY, rekey(2)));
        assert!(!state.rekey_owed());
        assert_eq!(state.check(), &[2u8; 8][..]);
    }

    /// While the leader paused the epoch no work is in effect; the state
    /// kinds are. A resume lifts it.
    #[test]
    fn work_written_while_the_epoch_is_paused_is_refused() {
        let mut state = EpochState::new(&sealed_of_three());
        assert_eq!(state.apply(&entry_at(0, 1, 1, 0, 0, frame::PAUSE, Vec::new())), Applied::Paused(true));
        let during = entry_at(1, 2, 1, 1, 0, frame::REPORT, b"text".to_vec());
        assert_eq!(state.verdict(&during), Verdict::Refused("the epoch's work was paused there".into()));
        assert_eq!(state.verdict(&entry_at(1, 3, 1, 1, 0, frame::REMOVE, Vec::new())), Verdict::InEffect, "a member may still leave");
        assert_eq!(state.apply(&entry_at(0, 2, 1, 1, 0, frame::RESUME, Vec::new())), Applied::Paused(false));
        assert_eq!(state.verdict(&entry_at(1, 4, 1, 2, 0, frame::REPORT, b"text".to_vec())), Verdict::InEffect);
        assert_eq!(state.verdict(&during), Verdict::Refused("the epoch's work was paused there".into()), "the verdict is of where it was written");
    }

    /// The pause in effect is named by the entry that paused the epoch: a
    /// second pause while it is paused names no other, a resume ends it,
    /// and it stays the same through a later term. The end is named by
    /// the leader's `declare`; an operator's void names none.
    #[test]
    fn a_pause_and_the_end_are_named_by_the_entries_that_made_them() {
        let mut state = EpochState::new(&sealed_of_three());
        assert_eq!((state.paused_at(), state.ended_at()), (None, None));
        state.apply(&entry_at(0, 1, 1, 0, 0, frame::KEY, Vec::new()));
        assert_eq!(state.apply(&entry_at(0, 2, 1, 1, 0, frame::PAUSE, Vec::new())), Applied::Paused(true));
        assert_eq!(state.paused_at(), Some((1, 2)));
        state.apply(&entry_at(0, 3, 1, 2, 0, frame::PAUSE, Vec::new()));
        assert_eq!(state.paused_at(), Some((1, 2)), "paused already: the first pause names it");
        state.apply(&entry_at(0, 4, 1, 3, 0, frame::RESUME, Vec::new()));
        assert_eq!(state.paused_at(), None);
        state.apply(&entry_at(0, 5, 1, 4, 0, frame::PAUSE, Vec::new()));
        assert_eq!(state.paused_at(), Some((1, 5)));
        // A member is removed while the epoch is paused: the members
        // change, and the pause is the one it was.
        let remove = Remove { member: 1, reason: String::new() }.encode_to_vec();
        assert_eq!(state.apply(&entry_at(0, 6, 1, 5, 0, frame::REMOVE, remove)), Applied::Removed(1));
        assert!(!state.current().is_member(1) && state.current().paused);
        assert_eq!(state.paused_at(), Some((1, 5)));
        assert!(state.adopt(3, 7));
        assert_eq!(state.paused_at(), Some((1, 5)), "a later term changes nothing of it");
        let declare = Declare { outcome: Outcome::Satisfied as i32, note: "done".into(), ..Default::default() }.encode_to_vec();
        assert_eq!(state.apply(&entry_at(2, 8, 3, 7, 0, frame::DECLARE, declare)), Applied::Ended(Outcome::Satisfied));
        assert_eq!((state.ended_at(), state.paused_at()), (Some((3, 8)), Some((1, 5))));

        let mut voided = EpochState::new(&sealed_of_three());
        voided.void();
        assert_eq!((voided.ended(), voided.ended_at()), (Some(Outcome::Voided), None));

        // An end taken from a sealed ledger is held like a void: over here,
        // no part of the fold, under a void that is held too, and under
        // nothing the logs say later.
        let mut away = EpochState::new(&sealed_of_three());
        away.end_elsewhere(Outcome::Broken);
        assert_eq!((away.ended(), away.ended_at(), away.fold().ended()), (Some(Outcome::Broken), None, None));
        assert_ne!(away, away.fold());
        away.void();
        assert_eq!(away.ended(), Some(Outcome::Voided));
        let mut later = EpochState::new(&sealed_of_three());
        later.end_elsewhere(Outcome::Broken);
        later.apply(&entry_at(0, 1, 1, 0, 0, frame::KEY, Vec::new()));
        let declare = Declare { outcome: Outcome::Satisfied as i32, note: "done".into(), ..Default::default() }.encode_to_vec();
        assert_eq!(later.apply(&entry_at(0, 2, 1, 1, 0, frame::DECLARE, declare)), Applied::Ended(Outcome::Satisfied), "the logs are applied as before");
        assert_eq!((later.ended(), later.ended_at()), (Some(Outcome::Satisfied), Some((1, 2))), "and what they say stands");
        assert_eq!((later.ended_elsewhere(), later == later.fold()), (None, true), "the logs said it: the state is the fold's again");
        later.end_elsewhere(Outcome::Broken);
        assert_eq!(later.ended_elsewhere(), None, "an end the logs said is taken from nowhere else");
    }

    /// The next key generation takes effect, and no other does: not the
    /// one in effect again, not one further on in the term, and not one of
    /// another term. Any later one was taken, and a leader's entry that
    /// named a generation at the top of the range left no next one for any
    /// leader after it (the second look at the swarm, 2026-12-17). The
    /// leader's declaration ends the epoch, and nothing is applied after
    /// it.
    #[test]
    fn a_rekey_and_the_end_are_the_leaders() {
        let mut state = EpochState::new(&sealed_of_three());
        let rekey = |n: u64| Rekey { key_term: 1, key_generation: n, check: vec![1; 8] }.encode_to_vec();
        let void = |applied: Applied| matches!(applied, Applied::Void(why) if why == "a key generation that is not the next one after the one in effect");
        assert!(void(state.apply(&entry_at(0, 1, 1, 0, 0, frame::REKEY, rekey(2)))), "the term's first generation is its first");
        assert_eq!(
            state.apply(&entry_at(0, 1, 1, 0, 0, frame::REKEY, rekey(1))),
            Applied::Rekeyed { generation: Generation { term: 1, n: 1 }, check: vec![1; 8] }
        );
        assert!(void(state.apply(&entry_at(0, 2, 1, 1, 0, frame::REKEY, rekey(1)))), "the one in effect again");
        assert!(void(state.apply(&entry_at(0, 2, 1, 1, 0, frame::REKEY, rekey(3)))), "one further on");
        let far = Rekey { key_term: u64::MAX, key_generation: 1, check: vec![1; 8] }.encode_to_vec();
        assert!(void(state.apply(&entry_at(0, 2, 1, 1, 0, frame::REKEY, far))), "one of a term at the top of the range");
        assert_eq!(
            state.apply(&entry_at(0, 2, 1, 1, 0, frame::REKEY, rekey(2))),
            Applied::Rekeyed { generation: Generation { term: 1, n: 2 }, check: vec![1; 8] }
        );
        assert_eq!(state.generation(), Generation { term: 1, n: 2 });

        let declare = |outcome: Outcome| Declare { outcome: outcome as i32, note: "done".into(), ..Default::default() }.encode_to_vec();
        assert!(matches!(state.apply(&entry_at(0, 3, 1, 2, 0, frame::DECLARE, declare(Outcome::Voided))), Applied::Void(_)));
        assert_eq!(state.apply(&entry_at(0, 4, 1, 3, 0, frame::DECLARE, declare(Outcome::Satisfied))), Applied::Ended(Outcome::Satisfied));
        assert_eq!(state.ended(), Some(Outcome::Satisfied));
        assert_eq!(state.apply(&entry_at(0, 5, 1, 4, 0, frame::PAUSE, Vec::new())), Applied::Nothing, "nothing is applied after the end");
        state.void();
        assert_eq!(state.ended(), Some(Outcome::Voided), "an operator's void stands over what the leader declared");
        assert_eq!(state.fold().ended(), Some(Outcome::Satisfied));

        // Any member's void ends the epoch where it is held, and the
        // leader's log is applied as before: the members agree on the rest
        // whenever the word reached each of them.
        let mut other = EpochState::new(&sealed_of_three());
        other.void();
        assert_eq!(other.ended(), Some(Outcome::Voided));
        assert_eq!(other.apply(&entry_at(0, 1, 1, 0, 0, frame::PAUSE, Vec::new())), Applied::Paused(true));
        assert!(other.current().paused && other.is_voided());
    }

    /// A later term begins with its claim. The former leader's log ends for
    /// the epoch at the claim's fence: what it wrote as leader after that
    /// is not in effect, and what it wrote before stands. An entry of a
    /// term whose claim is not held waits.
    #[test]
    fn an_entry_past_the_fence_of_a_later_term_is_not_in_effect() {
        let mut state = EpochState::new(&sealed_of_three());
        for seq in 1..=3 {
            state.apply(&entry_at(0, seq, 1, seq - 1, 0, frame::KEY, Vec::new()));
        }
        let of_term_two = entry_at(2, 2, 2, 9, 0, frame::REPORT, b"text".to_vec());
        assert_eq!(state.verdict(&of_term_two), Verdict::NeedsClaim(2));

        // Machine 1 claims term 2 at the ninth entry of its log, holding the
        // first leader's log to its fourth entry: that one is applied, and
        // the log ends there.
        state.apply(&entry_at(0, 4, 1, 3, 0, frame::TASK, b"work".to_vec()));
        assert!(state.adopt(2, 9));
        assert_eq!((state.term(), state.leader(), state.applied(), state.term_from()), (2, 1, 9, 9));
        assert_eq!(state.fence(1), Some(4));
        assert_eq!(state.verdict(&of_term_two), Verdict::InEffect);

        let inside = entry_at(0, 4, 1, 3, 0, frame::TASK, b"work".to_vec());
        assert_eq!(state.verdict(&inside), Verdict::InEffect, "the former leader's task inside the fence");
        let past = entry_at(0, 5, 1, 3, 0, frame::TASK, b"work".to_vec());
        assert_eq!(
            state.verdict(&past),
            Verdict::Refused("its author led term 1, and wrote it after that term's log ended for the epoch".into())
        );
        let knew_too_much = entry_at(2, 3, 1, 5, 0, frame::REPORT, b"text".to_vec());
        assert_eq!(
            state.verdict(&knew_too_much),
            Verdict::Refused("its author had applied entries of a former leader that are not in effect".into())
        );
        assert_eq!(state.verdict(&entry_at(0, 6, 1, 3, 0, frame::FINDING, b"text".to_vec())), Verdict::InEffect, "as a member it still writes");

        // The new leader's own entries are its term's from its claim on.
        assert_eq!(state.verdict(&entry_at(1, 10, 2, 9, 0, frame::TASK, b"work".to_vec())), Verdict::InEffect);
        assert_eq!(
            state.verdict(&entry_at(1, 8, 2, 9, 0, frame::TASK, b"work".to_vec())),
            Verdict::Refused("its author wrote it before it led term 2".into())
        );
        assert_eq!(state.verdict(&entry_at(0, 7, 2, 9, 0, frame::TASK, b"work".to_vec())), Verdict::Refused("the kind \"task\" is the leader's, and its author did not lead term 2".into()));

        assert!(!state.adopt(2, 12), "a term is claimed once");
        assert!(!state.adopt(1, 12), "and never an earlier one");
        assert_eq!(state.former_leaders(), [(1, 0), (2, 1)]);
    }

    /// The log of the leader before ends where it was applied when the next
    /// term began; what was applied stays in effect, and a term may skip a
    /// machine in the order.
    #[test]
    fn the_log_of_the_leader_before_ends_where_it_was_applied_when_the_next_term_began() {
        let mut state = EpochState::new(&sealed_of_three());
        state.apply(&entry_at(0, 1, 1, 0, 0, frame::KEY, Vec::new()));
        state.apply(&entry_at(0, 2, 1, 1, 0, frame::PAUSE, Vec::new()));
        assert!(state.adopt(3, 5));
        assert_eq!(state.fence(1), Some(2));
        assert!(state.current().paused, "what was applied stays in effect");
        assert_eq!((state.term(), state.leader(), state.applied()), (3, 2, 5), "term 3 is the third machine's");
        assert_eq!(state.fence(3), None, "the term in effect has no end yet");
    }
}
