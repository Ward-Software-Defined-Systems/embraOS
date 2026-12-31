//! One instance in an epoch: what it does with what arrives.
//!
//! A [`Member`] is handed the time and what arrived (a tick, a datagram of
//! the bus, a link's frame, the store's word that an entry is on disk, the
//! brain's state, a message to send) and hands back what is to be done
//! ([`Out`]): send this datagram, dial that member, store this entry, give
//! the brain that one. It reads no clock and touches nothing: the service
//! is the shell around it, and a simulated network is another.
//!
//! An entry leaves this machine, and is counted in what it says it holds,
//! only once the store said it is on disk. Every exchange completes over
//! links alone; the bus is the fast path.
//!
//! What every member has to agree on (who leads, the frame, the members,
//! what is in effect) is a function of the logs alone, never of when
//! something arrived: `state` is the fold, `failover` judges a claim, and
//! this module reads the logs as they come and follows the claim of the
//! highest term that holds.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use prost::Message as _;

use crate::chain::{self, Trust};
use crate::charter::Sealed;
use crate::crypto::{self, BusKey, Entropy, EpochKey, ReplayWindow, Sealer};
use crate::failover::{Ground, Judged, Standing, Unjudged, gone_upto, judge_claim, named, next_term_of, reaches, settled_mark};
use crate::frame::{self, Class, Who};
use crate::id::{EpochId, Generation, StartId};
use crate::ledger::{self, Gathered, Stand};
use crate::log::{AuthorLog, Entry, Offered};
use crate::proto::{
    BrainState, BusMessage, Claim, Declare, Entries, EntryRef, Envelope, Fence, Fetch, Frame, Gone, Hello, KeyAsk, KeyGrant, KeyRecord,
    LedgerBinding, LedgerStatement, LinkFrame, Outcome, Pulse, Ratify, Rekey, Remove, Signed, bus_message, link_frame,
};
use crate::state::{Applied, EpochState, Verdict, View};
use crate::time::{
    BUS_QUIET_MS, FAILOVER_AFTER_MS, FAILOVER_STEP_MS, FETCH_WAIT_MS, HEARD_WITHIN_MS, KEY_GRACE_MS, LEASE_MS, LEDGER_AGAIN_MS, OWN_LOG_GREETED_MS, OWN_LOG_WAIT_MS, PULSE_EVERY_MS, REJOIN_WAIT_MS,
    Time,
};
use crate::wire::{self, BUS_PAYLOAD_MAX, CTX_ENTRY, CTX_PULSE, Datagram, Header, SEALED_PLAIN_MAX};

/// A link, as the shell names it.
pub type LinkId = u64;

/// How far ahead of a log's head an entry is kept while those before it are
/// fetched, and how large an entry that is kept so may be: what the bus
/// carries. A larger one is fetched in its turn.
const AHEAD_MAX: u64 = 64;
const AHEAD_BYTES: usize = 2 << 10;
/// How much one answer to a fetch carries.
const FETCH_BYTES: usize = 256 << 10;
/// A member without a link is dialled this often.
const DIAL_EVERY_MS: u64 = 2_000;

/// What this start of the service is in the epoch: handed in by the shell,
/// which had the certificate's key sign the key record's voucher.
pub struct Identity {
    pub member: usize,
    pub start: StartId,
    pub bus: BusKey,
    pub key: KeyRecord,
}

/// What the brain says of itself while it is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrainReport {
    pub state: BrainState,
    pub paused: bool,
    pub turns_this_hour: u32,
    /// Since when it forms an epoch and drafts its frame (its wall clock,
    /// ms): this service is handed the epoch when that is done. 0: none.
    pub forming_since_ms: u64,
}

/// What is to be done.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    /// A sealed datagram for the bus.
    Datagram(Vec<u8>),
    /// A link to this member is wanted, and there is none: dial it.
    Dial(usize),
    LinkSend { link: LinkId, frame: LinkFrame },
    LinkClose { link: LinkId, reason: String },
    /// Store this entry as its author's next, and say so with `persisted`.
    Persist { author: usize, seq: u64, envelope: Envelope },
    /// For the brain: an entry of the work that is in effect and is
    /// addressed to this member, in the order it took effect here. It is
    /// owed until the brain acknowledges it.
    Deliver(Entry),
    /// An entry the brain was handed is not in effect after all: the term
    /// it was written in ended before it.
    Withdrawn(EntryRef),
    /// What the driver is to make of the epoch's ledger database: open it,
    /// freeze it under a label, or seal it. Said again every
    /// `LEDGER_AGAIN_MS` while the database is seen to be otherwise.
    Ledger(Stand),
    Event(Event),
}

/// What became of the leader's word that the epoch ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Declared {
    /// The `declare` is written: the epoch ends once a majority holds it.
    Written(EntryRef),
    /// The epoch has a ledger, which is closed first: the epoch is paused,
    /// and the `declare` is written once the members' ledgers are
    /// gathered, or not at all ([`Event::CloseRefused`]).
    Closing,
}

/// Why the epoch's end was not written after all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseFault {
    /// The lead passed, or the epoch ended another way.
    NotLeading,
    /// The leader's operator resumed the epoch.
    Resumed,
    /// The leader counted no majority within its lease: for the pause, for
    /// something it wrote before it, or when the end was to be written.
    NoMajority,
    /// The ledgers of these members were not gathered within the lease:
    /// each is heard and its ledger is not frozen under the pause, tells
    /// more than the leader's holds, or does not answer; or, where the
    /// members that are gathered are no majority, is not heard.
    Waits(Vec<usize>),
}

/// The leader was asked to end the epoch and closes its ledger first.
#[derive(Clone, Debug, PartialEq)]
struct Closing {
    outcome: Outcome,
    note: String,
    since: Time,
}

/// The epoch's ledger as the member knows it, when its service keeps one.
#[derive(Clone, Debug, Default, PartialEq)]
struct LedgerSide {
    /// What the driver saw of the ledgers when it last looked.
    seen: ledger::Seen,
    /// What the driver was last told to make of the database, and when.
    told: Option<(Stand, Time)>,
    closing: Option<Closing>,
    /// The end this machine took from a sealed ledger's statement, with
    /// the statement.
    ended_by: Option<(ledger::Closed, LedgerStatement)>,
    /// When a sealed ledger's statement was first shown to this machine
    /// while its own logs said nothing of the end.
    shown_since: Option<Time>,
}

/// What happened, for the page and the brain.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A term began.
    Term { term: u64, leader: usize },
    /// An entry was judged: in effect, or refused and why.
    Entry { author: usize, seq: u64, kind: String, refused: Option<String> },
    Frame(u32),
    Removed(usize),
    Paused(bool),
    Rekeyed(Generation),
    Ended(Outcome),
    /// A member says the leaders of the terms up to this one are gone.
    Gone { member: usize, upto: u64 },
    /// A member's log has two histories: nothing more is taken of it.
    Forked(usize),
    /// This member leads and counts no majority, so it sends nothing a
    /// leader alone may send; or it counts one again.
    LeaderHeld(bool),
    /// Whether a member is heard changed.
    Heard { member: usize, heard: bool },
    /// A state entry of the leader's did not hold and changed nothing.
    Void { seq: u64, why: String },
    /// The leader closes the epoch's ledger before it ends the epoch: the
    /// epoch is paused, and the members' ledgers are gathered.
    Closing,
    /// The epoch's end was not written after all. The epoch stays paused.
    CloseRefused(CloseFault),
    /// The epoch follows other claims than it did here: the state is the
    /// one of those, and every entry is judged again.
    Rebuilt,
    /// A start that took its epoch back after its swarm directory was lost
    /// holds its own log again, and its state reached the one its own last
    /// entry was written under: it writes, pulses and hands its brain the
    /// work from now on.
    Recovered,
}

struct Heard {
    at: Time,
    /// Its start was met over a link: only then does it count as heard.
    counts: bool,
    pulse: Pulse,
    /// How far its wall clock was ahead of this machine's as the pulse
    /// arrived, in milliseconds (behind when below 0). `None`: the pulse
    /// told no clock, or this machine has had no tick yet.
    ahead_ms: Option<i64>,
}

struct LinkState {
    member: usize,
    greeted: bool,
}

/// What a pulse that arrived was.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pulsed {
    /// Not the member's own, or of no member.
    NotTheirs,
    /// The member's own, and no newer than the last one taken: the same
    /// pulse comes on the bus and on the member's link.
    Known,
    New,
}

/// One instance in an epoch.
pub struct Member {
    sealed: Sealed,
    me: usize,
    epoch: EpochId,
    start: StartId,
    bus: BusKey,
    key_record: KeyRecord,
    trust: Box<dyn Trust + Send>,
    entropy: Box<dyn Entropy + Send>,
    state: EpochState,
    /// The claims that hold, by term.
    standing: BTreeMap<u64, Standing>,
    /// Every member's log as far as it is verified here: what is on disk,
    /// and what the store was handed and has not answered for yet.
    logs: Vec<AuthorLog>,
    /// How far each log is on disk.
    durable: Vec<u64>,
    /// How far each log is judged.
    judged: Vec<u64>,
    /// How far each log was read for claims and for who is found gone.
    read: Vec<u64>,
    /// The highest term each machine's claims name, as far as read.
    claimed_before: Vec<u64>,
    /// Each member's last word of who is gone: where it is, and what.
    gone_by: Vec<Option<(u64, Gone)>>,
    /// The claims read and not judged: each names more of a log than is on
    /// this machine's disk. One is judged when that is here. A claim whose
    /// named entries no member holds stays here, and holds up nothing.
    unjudged: Vec<Unjudged>,
    /// Since when a claim of this machine's own is due but for what is
    /// not here: a word that names more of a log than this machine holds,
    /// a claim of a later term that is not judged. Both are asked for, and
    /// waited for no longer than a fetch is.
    claim_due_since: Option<Time>,
    ahead: Vec<BTreeMap<u64, Entry>>,
    /// The highest entry of each log that is known to exist: a member said
    /// it holds it (a pulse, a greeting), or it arrived.
    want: Vec<u64>,
    /// The highest entry of each log that a claim or a member's word of
    /// who is gone names. It is asked for, of the members that may hold
    /// it. It says nothing of how far a log goes: its author may hold none
    /// of it, it may never have been written, and it stays in the logs for
    /// the rest of the epoch.
    sought: Vec<u64>,
    forked: Vec<bool>,
    /// For an author found with two histories: an entry of each, shown to
    /// every member linked when they were found and to every member
    /// greeted since, so that each member and the author find them.
    two_histories: Vec<Option<(Envelope, Envelope)>>,
    /// Each member's bus keys, by start: those its log vouches for, which
    /// its entries are verified with, and those it named on a link.
    vouched: Vec<HashMap<u64, Vec<u8>>>,
    /// Where each vouched start stands among its member's starts: the
    /// place of the start's first entry in that member's log.
    vouched_at: Vec<HashMap<u64, u64>>,
    greeted_keys: Vec<Option<(u64, Vec<u8>)>>,
    /// The newest pulse the bus brought of each member: its start, and its
    /// time in that start.
    bus_pulses: Vec<Option<(u64, u64)>>,
    /// The start of each member that was met over a link last.
    met: Vec<Option<u64>>,
    heard: Vec<Option<Heard>>,
    heard_on_bus: Vec<Option<Time>>,
    was_heard: Vec<bool>,
    unable_since: Vec<Option<Time>>,
    links: BTreeMap<LinkId, LinkState>,
    fetching: Vec<Option<(Time, LinkId)>>,
    dialled: Vec<Option<Time>>,
    keys: BTreeMap<Generation, EpochKey>,
    /// The seals made of those keys, by generation, member and start: one
    /// is derived once and used for every datagram of its start.
    sealers: HashMap<(Generation, usize, u64), Sealer>,
    /// The generation datagrams are sealed with, and the one before it
    /// while it still opens.
    sealing: Option<Generation>,
    retired: Option<(Generation, Time)>,
    key_asked: Option<Time>,
    counter: u64,
    windows: HashMap<(usize, u64), ReplayWindow>,
    brain: Option<BrainReport>,
    first_tick: Option<Time>,
    /// How far this machine's own log went at the ticks before its start's
    /// key, and since when it has gone no further, or since when a member
    /// that holds more greeted this start.
    own_log: Option<(u64, Time)>,
    /// The last tick's two clocks: the time and this machine's wall clock
    /// at it. A pulse carries the wall clock, and another member's is
    /// measured against this machine's by them.
    clocks: Option<(Time, u64)>,
    wrote_key: bool,
    /// Where this start's `key` entry is in this machine's own log. (The
    /// keys of earlier starts, and of other machines, are noted as their
    /// entries are read: `vouched_at`.)
    key_at: Option<u64>,
    last_pulse: Option<Time>,
    /// This member counts for no leader of a term up to this one: what its
    /// `gone` entries and its claims say.
    promised: u64,
    /// The highest term this machine wrote a claim for.
    claiming: u64,
    /// The leader's: how far a majority holds its log.
    settled: u64,
    /// A follower's: how far the leader said a majority holds its log, in
    /// this term.
    settled_seen: u64,
    /// How far a term's leader's log was settled as this machine knew it
    /// before it started again, with that term: what the store kept
    /// ([`Self::keep_settled`]). It counts like a pulse heard before the
    /// restart, in its own term and in no other.
    kept: Option<(u64, u64)>,
    majority_heard: Time,
    leader_held: bool,
    /// Members that said they leave, and members the operator has the
    /// leader remove, with the reason.
    leaving: Vec<bool>,
    removing: Vec<Option<String>>,
    /// What the brain was handed and has not acknowledged, and everything
    /// it was ever handed.
    inbox: VecDeque<EntryRef>,
    handed: HashSet<(u32, u64)>,
    /// This start took its epoch back after its swarm directory was lost:
    /// its own log is on its peers alone. It writes nothing, sends no
    /// pulse, publishes none of the entries it is handed back and hands its
    /// brain nothing until it holds that log again, on disk, as far as any
    /// member says it goes, and its state reached the one its own last
    /// entry was written under.
    recovering: bool,
    /// When a recovering start first heard a member: a pulse over a link,
    /// not a greeting alone.
    first_heard: Option<Time>,
    /// The work this machine answered: what an answer, a report or a
    /// decline in its own log names, as a start reads that log and as a
    /// peer hands its entries back. It is not handed to the brain again,
    /// whatever the brain acknowledged before a crash. (Within a start,
    /// what was handed is never handed again: an answer written then needs
    /// no note.)
    answered: HashSet<(u32, u64)>,
    /// The epoch's ledger, when this machine's service keeps one beside
    /// it: the close waits for it, and the driver is told where it stands.
    /// Without one the leader's `declare` is written at once and names no
    /// end of a ledger.
    ledger: Option<LedgerSide>,
}

fn link(frame: link_frame::Frame) -> LinkFrame {
    LinkFrame { frame: Some(frame) }
}

fn at(author: usize, seq: u64) -> EntryRef {
    EntryRef { author: author as u32, seq }
}

impl Member {
    /// An instance in the epoch of `sealed`, with the logs its store holds
    /// (`held`, by member) and what its brain acknowledged. What is held
    /// is verified again as it is taken.
    pub fn new(
        sealed: Sealed,
        identity: Identity,
        held: Vec<Vec<Envelope>>,
        acked: &[EntryRef],
        recovering: bool,
        trust: Box<dyn Trust + Send>,
        entropy: Box<dyn Entropy + Send>,
    ) -> Self {
        let n = sealed.view.len();
        let state = EpochState::new(&sealed);
        let mut member = Self {
            me: identity.member,
            epoch: sealed.view.epoch,
            start: identity.start,
            key_record: identity.key,
            trust,
            entropy,
            state,
            standing: BTreeMap::new(),
            logs: vec![AuthorLog::default(); n],
            durable: vec![0; n],
            judged: vec![0; n],
            read: vec![0; n],
            claimed_before: vec![0; n],
            gone_by: vec![None; n],
            unjudged: Vec::new(),
            claim_due_since: None,
            ahead: vec![BTreeMap::new(); n],
            want: vec![0; n],
            sought: vec![0; n],
            forked: vec![false; n],
            two_histories: vec![None; n],
            vouched: vec![HashMap::new(); n],
            vouched_at: vec![HashMap::new(); n],
            greeted_keys: vec![None; n],
            bus_pulses: vec![None; n],
            met: vec![None; n],
            heard: (0..n).map(|_| None).collect(),
            heard_on_bus: vec![None; n],
            was_heard: vec![false; n],
            unable_since: vec![None; n],
            links: BTreeMap::new(),
            fetching: vec![None; n],
            dialled: vec![None; n],
            keys: BTreeMap::new(),
            sealers: HashMap::new(),
            sealing: None,
            retired: None,
            key_asked: None,
            counter: 0,
            windows: HashMap::new(),
            brain: None,
            first_tick: None,
            own_log: None,
            clocks: None,
            wrote_key: false,
            key_at: None,
            last_pulse: None,
            promised: 0,
            claiming: 0,
            settled: 0,
            settled_seen: 0,
            kept: None,
            majority_heard: Time(0),
            leader_held: false,
            leaving: vec![false; n],
            removing: vec![None; n],
            inbox: VecDeque::new(),
            handed: acked.iter().map(|at| (at.author, at.seq)).collect(),
            answered: HashSet::new(),
            recovering,
            first_heard: None,
            bus: identity.bus,
            sealed,
            ledger: None,
        };
        for (author, envelopes) in held.into_iter().enumerate().take(n) {
            for envelope in envelopes {
                let Ok(entry) = Entry::read(envelope) else { break };
                if member.logs[author].offered(&entry) != Offered::Next || !member.verifies(&entry) {
                    break;
                }
                member.note_key(&entry);
                member.note_answer(&entry);
                member.note_promise(&entry);
                member.logs[author].append(entry);
            }
            member.durable[author] = member.logs[author].head();
        }
        member
    }

    // ----- the epoch's ledger

    /// This machine's service keeps the epoch's ledger: said once, before
    /// the first tick. From then on the driver is told what to make of its
    /// database ([`Out::Ledger`]), and the leader's `declare` closes the
    /// ledger first.
    pub fn with_ledger(&mut self) {
        self.ledger.get_or_insert_with(LedgerSide::default);
    }

    pub fn keeps_ledger(&self) -> bool {
        self.ledger.is_some()
    }

    /// What the driver saw of the ledgers: this machine's own database,
    /// and what each member's told it.
    pub fn ledger_seen(&mut self, seen: ledger::Seen) {
        if let Some(side) = &mut self.ledger {
            side.seen = seen;
        }
    }

    /// A member's ledger database holds the epoch's seal: what the seal
    /// says of the end is the leader's `declare`, as it was signed
    /// ([`ledger::read_statement`]). A machine whose logs say the end
    /// needs no such word. One that was away while the epoch ended, and
    /// whose members put the epoch away since, is told by nobody: it takes
    /// the end from the statement once the statement was before it for
    /// `FAILOVER_AFTER_MS` and its logs still say nothing (members that
    /// are there tell it sooner). It waits for nothing where this machine
    /// took that end before: its own database holds a seal at the
    /// statement's heads (what its service last saw of it), or its store
    /// kept the statement (`kept`).
    ///
    /// It is refused when this machine's logs say that `declare` is not
    /// in effect (the lead passed at a place before it, or another entry
    /// is held at its place), and when its author was removed. It is not
    /// taken while a majority of the members is heard: their logs say the
    /// end, or there is none.
    ///
    /// `Ok(true)`: the epoch is over on this machine from here on.
    pub fn end_by_statement(&mut self, statement: &LedgerStatement, kept: bool, now: Time, out: &mut Vec<Out>) -> Result<bool, String> {
        if self.ledger.is_none() {
            return Err("this instance's service keeps no ledger".to_string());
        }
        if self.state.ended().is_some() || self.recovering {
            return Ok(false);
        }
        let closed = ledger::read_statement(&self.sealed, self.trust.as_ref(), statement)?;
        if closed.term < self.state.term() && self.state.fence(closed.term).is_some_and(|fence| fence < closed.seq) {
            return Err(format!("this machine's logs say that end was passed by: term {} ended for the epoch before it", closed.term));
        }
        if self.logs[closed.author].get(closed.seq).is_some_and(|held| held.hash != closed.hash) {
            return Err("this machine holds another entry at that place of its author's log".to_string());
        }
        let view = self.view();
        if !view.is_member(closed.author) {
            return Err("its author is no member of this epoch any more".to_string());
        }
        let told = (0..self.n()).filter(|member| view.is_member(*member) && self.hears(*member, now)).count() >= view.majority();
        let Some(side) = &mut self.ledger else { return Ok(false) };
        let own = side.seen.own.as_ref().and_then(|own| own.seal.as_ref()) == Some(&closed.heads);
        if !own && !kept {
            if told {
                side.shown_since = None;
                return Ok(false);
            }
            if now.since(*side.shown_since.get_or_insert(now)) < FAILOVER_AFTER_MS {
                return Ok(false);
            }
        }
        let outcome = closed.outcome;
        side.ended_by = Some((closed, statement.clone()));
        self.state.end_elsewhere(outcome);
        out.push(Out::Event(Event::Ended(outcome)));
        Ok(true)
    }

    /// The end this machine took from a sealed ledger's statement, when it
    /// took one and its logs have not said the end since.
    pub fn ended_by_statement(&self) -> Option<&ledger::Closed> {
        self.ledger.as_ref().and_then(|side| side.ended_by.as_ref()).filter(|_| self.state.ended_at().is_none()).map(|(closed, _)| closed)
    }

    /// Whether the leader closes the ledger now, on its way to the end.
    pub fn is_closing(&self) -> bool {
        self.ledger.as_ref().is_some_and(|side| side.closing.is_some())
    }

    /// Where the epoch's ledger stands by the epoch's state: a function of
    /// the logs, the same at every member that read them as far.
    pub fn ledger_stand(&self) -> Stand {
        // The leader's `declare` that is in effect ends the ledger where
        // it says, an operator's void here or not: every member that
        // applied it holds the same ledger then.
        if let Some((term, seq)) = self.state.ended_at() {
            let leader = self.state.leader_of(term);
            let sealed = self.logs[leader].get(seq).and_then(|entry| {
                let heads = Declare::decode(entry.body.payload.as_slice()).ok().and_then(|declare| ledger::heads_of(&declare))?;
                let key = self.key_entry(leader, entry.body.start_id)?;
                let statement = LedgerStatement { epoch_id: self.epoch.0.to_vec(), declare: Some(entry.envelope.clone()), key: Some(key.envelope.clone()) };
                Some(Stand::Sealed { heads, statement })
            });
            // A leader that keeps no ledger named no end of one: the
            // ledger takes nothing more and is not closed.
            return sealed.unwrap_or_else(|| Stand::Frozen(ledger::ENDED.to_string()));
        }
        // The end this machine took from a sealed ledger: sealed where
        // that ledger is, an operator's void here or not.
        if let Some((closed, statement)) = self.ledger.as_ref().and_then(|side| side.ended_by.as_ref()) {
            return Stand::Sealed { heads: closed.heads.clone(), statement: statement.clone() };
        }
        if self.state.is_voided() {
            return Stand::Frozen(ledger::VOIDED.to_string());
        }
        if !self.is_member() {
            return Stand::Frozen(ledger::REMOVED.to_string());
        }
        match self.state.paused_at() {
            Some((term, seq)) => Stand::Frozen(ledger::pause_label(term, seq)),
            None => Stand::Open,
        }
    }

    /// Whether this machine's state reached the entry at `seq` of the log
    /// of `term`'s leader: it applied that log as far, or is in a later
    /// term, whose claim settled what of that log is in effect.
    fn state_reached(&self, term: u64, seq: u64) -> bool {
        self.state.term() > term || (self.state.term() == term && self.state.applied() >= seq)
    }

    /// Whether what this machine's state says of the epoch is final: no
    /// later claim undoes it. A state is its term's start (the claims the
    /// term's own is built on, and the logs of the leaders before as far
    /// as their fences) and what was applied of the term's leader's log
    /// since, each entry settled when it was applied. The start is final
    /// once the term's claim is settled: a majority took it, and no later
    /// claim passes it by (`failover`). Until then a later claim may be
    /// built on the term before and take another fence, and everything
    /// this state took from the claim's fence is judged again
    /// ([`Event::Rebuilt`]). The first term starts with the charter, and is
    /// final once its leader's first entry is settled.
    pub fn state_is_final(&self) -> bool {
        self.settled_known().1 >= self.state.term_from()
    }

    /// Tells the driver what to make of the ledger database, when the
    /// database is seen to be otherwise ([`ledger::instruction`]): once,
    /// and again every `LEDGER_AGAIN_MS` while it stays otherwise.
    fn tell_the_ledger(&mut self, now: Time, out: &mut Vec<Out>) {
        let Some(own) = self.ledger.as_ref().and_then(|side| side.seen.own.as_ref()) else { return };
        // An end taken from a sealed ledger is final: the ledger it was
        // read from was sealed on one.
        let is_final = self.state_is_final() || self.ended_by_statement().is_some();
        let by = ledger::ByState { stand: self.ledger_stand(), paused: self.state.paused_at(), is_final };
        let Some(todo) = ledger::instruction(&by, own, |term, seq| self.state_reached(term, seq)) else { return };
        let Some(side) = &mut self.ledger else { return };
        if side.told.as_ref().is_some_and(|(told, at)| *told == todo && now.since(*at) < LEDGER_AGAIN_MS) {
            return;
        }
        side.told = Some((todo.clone(), now));
        out.push(Out::Ledger(todo));
    }

    /// A stream of the epoch's ledger is this member's: its word for it,
    /// signed with this start's key, once this start's `key` entry is
    /// written.
    pub fn ledger_binding(&self, origin: &[u8; ledger::NAME_LEN]) -> Option<LedgerBinding> {
        let key = self.key_entry(self.me, self.start.0)?;
        Some(ledger::bind(key, &self.bus, origin))
    }

    /// Whether an entry this machine wrote as leader and that is not
    /// applied yet changes whether the epoch is paused: what a close
    /// rests on.
    fn close_would_move(&self) -> bool {
        self.pending_of_mine(frame::PAUSE) || self.pending_of_mine(frame::RESUME)
    }

    /// The leader closes the ledger on its way to the epoch's end: it
    /// pauses the epoch when it is not paused, waits until the ledgers are
    /// gathered ([`ledger::gathered`]) and writes `declare` with its own
    /// heads. Nothing of its own that is not applied yet lies between the
    /// pause and the `declare`: the members that apply the `declare` are
    /// the ones that were counted, frozen as they were counted. Past the
    /// leader's lease the end is not written, and the members waited for
    /// are named.
    fn close_when_due(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Out>) {
        let Some(closing) = self.ledger.as_ref().and_then(|side| side.closing.clone()) else { return };
        let give_up = |member: &mut Self, why: CloseFault, out: &mut Vec<Out>| {
            if let Some(side) = &mut member.ledger {
                side.closing = None;
            }
            out.push(Out::Event(Event::CloseRefused(why)));
        };
        if !self.leads() {
            return give_up(self, CloseFault::NotLeading, out);
        }
        // What a leader that counts no majority may not write is refused
        // where it is written, and tried again at the next tick.
        let mut why = CloseFault::NoMajority;
        if !self.close_would_move() {
            match self.state.paused_at() {
                None => {
                    let _ = self.act(frame::PAUSE, &[], None, Vec::new(), wall_ms, out);
                }
                Some((term, seq)) => {
                    let view = self.view();
                    let gathered = self.ledger.as_ref().map(|side| ledger::gathered(&view, self.me, &ledger::pause_label(term, seq), &side.seen, |member| self.hears(member, now)));
                    match gathered {
                        Some(Gathered::Ready(heads)) => {
                            let declare = ledger::declare_with(closing.outcome, &closing.note, &heads);
                            if self.act(frame::DECLARE, &[], None, declare.encode_to_vec(), wall_ms, out).is_ok() {
                                if let Some(side) = &mut self.ledger {
                                    side.closing = None;
                                }
                                return;
                            }
                        }
                        Some(Gathered::Waits(members)) => why = CloseFault::Waits(members),
                        None => {}
                    }
                }
            }
        }
        if now.since(closing.since) >= LEASE_MS {
            give_up(self, why, out);
        }
    }

    // ----- what the shell asks

    pub fn me(&self) -> usize {
        self.me
    }

    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    pub fn state(&self) -> &EpochState {
        &self.state
    }

    pub fn sealed(&self) -> &Sealed {
        &self.sealed
    }

    /// How far each member's log is on disk here.
    pub fn heads(&self) -> &[u64] {
        &self.durable
    }

    pub fn entry(&self, author: usize, seq: u64) -> Option<&Entry> {
        self.logs.get(author).filter(|_| seq <= self.durable[author]).and_then(|log| log.get(seq))
    }

    /// Whether `member` is heard now: a pulse within the window, under a
    /// start that was met over a link.
    pub fn hears(&self, member: usize, now: Time) -> bool {
        member == self.me
            || self.heard.get(member).and_then(Option::as_ref).is_some_and(|heard| heard.counts && now.since(heard.at) <= HEARD_WITHIN_MS)
    }

    /// The last pulse taken of `member`.
    pub fn pulse_of(&self, member: usize) -> Option<&Pulse> {
        self.heard.get(member).and_then(Option::as_ref).map(|heard| &heard.pulse)
    }

    /// How long `member` has not been heard here: since its last pulse,
    /// or since this start's first tick when it was not heard in this
    /// start.
    pub fn unheard_for(&self, member: usize, now: Time) -> u64 {
        now.since(self.heard_at(member).or(self.first_tick).unwrap_or(now))
    }

    /// Whether a member heard here names `member` able in its pulse: heard
    /// by it, with its brain answering.
    pub fn named_able(&self, member: usize, now: Time) -> bool {
        (0..self.n()).any(|other| {
            other != self.me && other != member && self.hears(other, now) && self.pulse_of(other).is_some_and(|pulse| member < 32 && pulse.able & (1 << member) != 0)
        })
    }

    /// When `member` was last heard.
    pub fn heard_at(&self, member: usize) -> Option<Time> {
        self.heard.get(member).and_then(Option::as_ref).filter(|heard| heard.counts).map(|heard| heard.at)
    }

    /// Whether a link to `member` is up.
    pub fn is_linked(&self, member: usize) -> bool {
        self.links.values().any(|state| state.member == member)
    }

    /// What this instance's brain said of itself, while it is attached.
    pub fn brain(&self) -> Option<BrainReport> {
        self.brain
    }

    pub fn is_forked(&self, member: usize) -> bool {
        self.forked.get(member).copied().unwrap_or(false)
    }

    pub fn leads(&self) -> bool {
        self.state.leader() == self.me && self.state.ended().is_none()
    }

    /// Whether this member leads and sends nothing a leader alone may
    /// send, because it counts no majority.
    pub fn is_held(&self) -> bool {
        self.leader_held
    }

    /// Whether a pause this leader wrote waits for a majority to hold it:
    /// the epoch is not paused before one does.
    pub fn pause_waits(&self) -> bool {
        self.pending_of_mine(frame::PAUSE)
    }

    /// The key generation datagrams are sealed with here, when one is held.
    pub fn sealing(&self) -> Option<Generation> {
        self.sealing
    }

    /// The highest term whose leader this member counts for no longer.
    pub fn promised(&self) -> u64 {
        self.promised
    }

    /// The leader's: how far a majority holds its log.
    pub fn settled(&self) -> u64 {
        self.settled
    }

    /// This start reads its own log back from the epoch's members before
    /// it writes (a start that took its epoch back).
    pub fn is_recovering(&self) -> bool {
        self.recovering
    }

    /// How far `member`'s wall clock is ahead of this machine's, in
    /// milliseconds (behind when below 0), by its last pulse heard here.
    /// `None`: none of its pulses told a clock.
    pub fn clock_ahead_ms(&self, member: usize) -> Option<i64> {
        self.heard.get(member)?.as_ref()?.ahead_ms
    }

    /// This machine's wall clock at `now`, from the last tick's two clocks.
    fn wall_at(&self, now: Time) -> Option<u64> {
        let (at, wall) = self.clocks?;
        Some(wall.saturating_add(now.since(at)))
    }

    /// How far the term's leader's log is settled as this machine knows
    /// it, with the term: its own word where it leads, else what it was
    /// told. The store keeps the pair for the next start.
    pub fn settled_known(&self) -> (u64, u64) {
        (self.state.term(), if self.state.leader() == self.me { self.settled } else { self.settled_seen })
    }

    /// Whether entry `seq` of machine `author`'s log is in effect for good.
    ///
    /// An entry of a leader's is judged in effect as soon as it is on this
    /// disk, and one that no majority held is not when the lead passes. It is
    /// settled once a majority holds it in its own term, or once the claim
    /// that ended that term, which a majority holds too, names it. A claim is
    /// an entry of the term it claims, whose log it begins, and of the term
    /// its author left in name alone: its place is one in another log than
    /// that term's leader's. And a member's own word (it leaves) is settled
    /// once what it was written under is.
    pub fn is_settled(&self, author: usize, seq: u64) -> bool {
        let Some(entry) = self.logs.get(author).and_then(|log| log.get(seq)) else { return false };
        let (term, place) = match EpochState::claim_of(entry) {
            Some(claim) => (claim.term, seq),
            None if self.state.leader_of(entry.body.term) == author => (entry.body.term, seq),
            None => (entry.body.term, entry.body.leader_seq),
        };
        let (now, mark) = self.settled_known();
        if term == now {
            return place <= mark;
        }
        mark >= self.state.term_from() && self.state.fence(term).is_some_and(|fence| place <= fence)
    }

    /// A start takes up what the store kept of [`Self::settled_known`],
    /// and what it says takes effect at once. What is settled stays
    /// settled, and a machine learns it from pulses alone: without this a
    /// machine that starts again is back at its charter until it hears
    /// its leader, and one that was told its epoch is over, or that it is
    /// no member any more, takes the epoch for running, for good when
    /// nobody is left to tell it. The members a leader removed would be
    /// let in again by every machine that started again, until the
    /// removal is settled a second time.
    pub fn keep_settled(&mut self, term: u64, mark: u64, now: Time, out: &mut Vec<Out>) {
        self.kept = Some((term, mark));
        self.progress(now, out);
    }

    /// What the brain was handed and did not acknowledge, oldest first.
    pub fn owed(&self) -> impl Iterator<Item = &Entry> + '_ {
        self.inbox.iter().filter_map(|at| self.logs[at.author as usize].get(at.seq))
    }

    fn view(&self) -> View {
        self.state.current()
    }

    fn n(&self) -> usize {
        self.logs.len()
    }

    fn is_member(&self) -> bool {
        self.view().is_member(self.me)
    }

    // ----- the brain

    /// The brain's state while it is attached; `None` when it is away.
    pub fn set_brain(&mut self, report: Option<BrainReport>) {
        self.brain = report;
    }

    /// The brain took this entry.
    pub fn ack(&mut self, entry: EntryRef) {
        self.inbox.retain(|owed| *owed != entry);
    }

    // ----- time

    pub fn tick(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Out>) {
        self.clocks = Some((now, wall_ms));
        if self.first_tick.is_none() {
            self.first_tick = Some(now);
            self.majority_heard = now;
        }
        self.recover_when_due(now, out);
        let live = self.state.ended().is_none() && self.is_member();
        if live {
            self.write_key_when_due(now, wall_ms, out);
        }
        self.note_who_is_heard(now, out);
        if live {
            self.lease(now, out);
            self.gone_when_due(now, wall_ms, out);
            self.claim_when_due(now, wall_ms, out);
            self.remove_when_due(wall_ms, out);
            self.close_when_due(now, wall_ms, out);
            self.keep_a_key(now, wall_ms, out);
        }
        if self.is_member() {
            if !self.recovering && self.last_pulse.is_none_or(|last| now.since(last) >= PULSE_EVERY_MS) {
                self.last_pulse = Some(now);
                self.pulse(now, out);
            }
            self.dial_whom_it_lacks(now, out);
        }
        self.fetch_what_it_lacks(now, out);
        self.progress(now, out);
        self.tell_the_ledger(now, out);
    }

    /// The first entry of a start is its key. Before it is written this
    /// machine compares its own log with what its peers hold of it: after a
    /// restore, or on a machine whose disk went back in time, they hold
    /// more, and the entries are fetched before anything is written beside
    /// them. It waits for every member's greeting, or for a while when not
    /// all of them are in reach; and where a member says that its log goes
    /// further, for as long as entries come, and [`OWN_LOG_WAIT_MS`] after
    /// the last, or after the greeting of a member that holds more
    /// ([`OWN_LOG_GREETED_MS`]). A word that nobody makes good (its member is wrong about
    /// it, or went before it handed the entries over) held a start back for
    /// good otherwise, and with it the operator's void.
    fn write_key_when_due(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Out>) {
        if self.wrote_key || self.forked[self.me] || self.recovering {
            return;
        }
        let head = self.logs[self.me].head();
        let stands_since = match self.own_log {
            Some((held, since)) if held == head => since,
            _ => now,
        };
        self.own_log = Some((head, stands_since));
        let view = self.view();
        let all_greeted =
            (0..self.n()).filter(|member| *member != self.me && view.is_member(*member)).all(|member| self.link_to(member).is_some());
        let waited = self.first_tick.is_some_and(|first| now.since(first) >= REJOIN_WAIT_MS);
        if !all_greeted && !waited {
            return;
        }
        if self.want[self.me] > head && now.since(stands_since) < OWN_LOG_WAIT_MS {
            return;
        }
        self.wrote_key = true;
        let payload = self.key_record.encode_to_vec();
        self.key_at = self.write(frame::KEY, &[], None, payload, wall_ms, out).map(|at| at.seq);
    }

    /// The `key` entry of a start of `author`, as this machine holds it:
    /// the entry that binds the start's key to its machine's certificate.
    fn key_entry(&self, author: usize, start: u64) -> Option<&Entry> {
        let own = (author == self.me && start == self.start.0).then_some(self.key_at).flatten();
        let at = self.vouched_at[author].get(&start).copied().or(own)?;
        self.logs[author].get(at)
    }

    fn brain_state(&self) -> BrainState {
        self.brain.map_or(BrainState::Away, |report| report.state)
    }

    /// Its own brain answers: it is attached, and does not say it is away,
    /// as an attached brain says once its model calls failed, two in a row,
    /// until one completes. Such a brain is handed its work all the same.
    fn brain_answers(&self) -> bool {
        self.brain.is_some_and(|report| report.state != BrainState::Away)
    }

    /// Bit `i`: member `i` is heard and its brain answers. This machine's
    /// own bit says whether its own brain answers ([`Self::brain_answers`]).
    fn able(&self, now: Time) -> u32 {
        let mut bits = 0u32;
        for member in 0..self.n() {
            let able = if member == self.me {
                self.brain_answers()
            } else {
                self.hears(member, now) && self.pulse_of(member).is_some_and(|pulse| pulse.brain != BrainState::Away as i32)
            };
            if able {
                bits |= 1 << member;
            }
        }
        bits
    }

    fn note_who_is_heard(&mut self, now: Time, out: &mut Vec<Out>) {
        let able = self.able(now);
        for member in 0..self.n() {
            let heard = self.hears(member, now);
            if member != self.me && heard != self.was_heard[member] {
                self.was_heard[member] = heard;
                out.push(Out::Event(Event::Heard { member, heard }));
            }
            if able & (1 << member) != 0 {
                self.unable_since[member] = None;
            } else if self.unable_since[member].is_none() {
                self.unable_since[member] = Some(now);
            }
        }
    }

    /// Whether what `member` holds counts for the leader of `term`: it is
    /// heard, it is in that term, and it did not say that leader is gone.
    /// A member is in a term once it judged the term's claim, with every
    /// log as far as the claim names it on its disk; what it says of who is
    /// gone afterwards names as much. So the claim of a term in which
    /// something was settled is passed by by no later claim (`failover`).
    fn counts(&self, member: usize, term: u64, now: Time) -> bool {
        if member == self.me {
            self.promised < term
        } else {
            self.hears(member, now) && self.pulse_of(member).is_some_and(|pulse| pulse.term == term && pulse.gone < term)
        }
    }

    /// A leader that has counted no majority for the length of its lease
    /// sends nothing a leader alone may send, until it counts one again.
    /// The lease is shorter than the wait before anyone takes over.
    fn lease(&mut self, now: Time, out: &mut Vec<Out>) {
        let view = self.view();
        let term = self.state.term();
        let counted = (0..self.n()).filter(|member| view.is_member(*member) && self.counts(*member, term, now)).count();
        if counted >= view.majority() {
            self.majority_heard = now;
        }
        let held = self.leads() && now.since(self.majority_heard) > LEASE_MS;
        if held != self.leader_held {
            self.leader_held = held;
            out.push(Out::Event(Event::LeaderHeld(held)));
        }
    }

    /// How far a majority of the members that count holds this leader's
    /// log.
    fn majority_mark(&self, now: Time) -> u64 {
        let view = self.view();
        let term = self.state.term();
        let mut holding = Vec::new();
        for member in (0..self.n()).filter(|member| view.is_member(*member) && self.counts(*member, term, now)) {
            holding.push(if member == self.me {
                self.durable[self.me]
            } else {
                self.pulse_of(member).and_then(|pulse| pulse.heads.get(self.me).copied()).unwrap_or(0)
            });
        }
        settled_mark(&holding, view.majority())
    }

    // ----- pulses

    fn signed_pulse(&self, now: Time) -> Signed {
        self.signed_pulse_settled(now, 0)
    }

    /// This member's pulse, saying that the leader's log is settled as far
    /// as `at_least` where it knows so and its count does not say it yet:
    /// while it applies the entry that is settled.
    fn signed_pulse_settled(&self, now: Time, at_least: u64) -> Signed {
        let generation = self.sealing.unwrap_or_default();
        let pulse = Pulse {
            epoch_id: self.epoch.0.to_vec(),
            member: self.me as u32,
            start_id: self.start.0,
            session_ms: now.0,
            term: self.state.term(),
            brain: self.brain_state() as i32,
            able: self.able(now),
            heads: self.durable.clone(),
            settled: (if self.state.leader() == self.me { self.settled } else { self.settled_seen }).max(at_least),
            key_term: generation.term,
            key_generation: generation.n,
            paused: self.brain.is_some_and(|report| report.paused),
            turns_this_hour: self.brain.map_or(0, |report| report.turns_this_hour),
            gone: self.promised,
            wall_ms: self.wall_at(now).unwrap_or(0),
        };
        let body = pulse.encode_to_vec();
        Signed { signature: self.bus.sign(CTX_PULSE, &body), body }
    }

    fn pulse(&mut self, now: Time, out: &mut Vec<Out>) {
        let signed = self.signed_pulse(now);
        self.seal_onto_the_bus(BusMessage { message: Some(bus_message::Message::Pulse(signed.clone())) }, out);
        for id in self.links.keys().copied().collect::<Vec<_>>() {
            out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Pulse(signed.clone())) });
        }
    }

    /// The key of `member`'s start `start` under `generation`, made from
    /// that generation's key when it is held. Nothing is kept.
    fn sealer_made(&self, generation: Generation, member: usize, start: u64) -> Option<Sealer> {
        let key = self.keys.get(&generation)?;
        Some(crypto::sealer(&self.epoch, key, generation, &self.sealed.view.fps[member], StartId(start)))
    }

    /// The key this machine's own start seals with, kept from its first
    /// use.
    fn sealer_of(&mut self, generation: Generation, member: usize, start: u64) -> Option<&Sealer> {
        if !self.sealers.contains_key(&(generation, member, start)) {
            let made = self.sealer_made(generation, member, start)?;
            self.sealers.insert((generation, member, start), made);
        }
        self.sealers.get(&(generation, member, start))
    }

    /// Takes a generation's key.
    fn hold_key(&mut self, generation: Generation, key: EpochKey) {
        self.sealers.retain(|(of, _, _), _| *of != generation);
        self.keys.insert(generation, key);
    }

    fn seal_onto_the_bus(&mut self, message: BusMessage, out: &mut Vec<Out>) -> bool {
        let Some(generation) = self.sealing else { return false };
        let plain = message.encode_to_vec();
        if plain.len() > SEALED_PLAIN_MAX {
            return false;
        }
        let counter = self.counter;
        let header = Header {
            member: self.me as u8,
            epoch_tag: self.epoch.tag(),
            key_term: generation.term as u32,
            key_generation: generation.n as u32,
            start_id: self.start.0,
            counter,
        }
        .encode();
        let Some(sealer) = self.sealer_of(generation, self.me, self.start.0) else { return false };
        let mut datagram = header.to_vec();
        datagram.extend(sealer.seal(counter, &header, &plain));
        self.counter += 1;
        out.push(Out::Datagram(datagram));
        true
    }

    // ----- the bus

    /// A datagram that arrived on the bus. Returns whether it was taken:
    /// sealed by a member under a key held here, not seen before, and with
    /// a message that is that member's own.
    pub fn datagram(&mut self, now: Time, bytes: &[u8], out: &mut Vec<Out>) -> bool {
        let Ok(Datagram::Sealed { header, associated, sealed }) = wire::read(bytes) else { return false };
        let author = usize::from(header.member);
        if header.epoch_tag != self.epoch.tag() || author >= self.n() || author == self.me || !self.view().is_member(author) {
            return false;
        }
        let generation = Generation { term: u64::from(header.key_term), n: u64::from(header.key_generation) };
        let window = self.windows.get(&(author, header.start_id)).copied().unwrap_or_default();
        if !window.is_new(header.counter) {
            return false;
        }
        // The key of a member's start is kept once a datagram of that start
        // was taken, and until then made for the datagram at hand: the
        // header is in the clear, and anyone on the segment writes one that
        // names this epoch, a member and a start of its own choosing. Kept
        // at the first look, each such header left a key behind for as long
        // as its generation lasted.
        let place = (generation, author, header.start_id);
        let made = if self.sealers.contains_key(&place) { None } else { self.sealer_made(generation, author, header.start_id) };
        let Some(plain) = made.as_ref().or_else(|| self.sealers.get(&place)).and_then(|sealer| sealer.open(header.counter, associated, sealed)) else {
            return false;
        };
        let Ok(message) = BusMessage::decode(plain.as_slice()) else { return false };
        // The window moves, and the member is heard on the bus, once the
        // seal held and the message is the author's own and new on the bus:
        // a pulse newer than every one the bus brought of it, an entry not
        // held yet. A member that holds the epoch's key derives every
        // member's key of it, and seals a message another member signed
        // again under any counter: taken for being that member's own, one
        // old message under a counter at the top of the range shut that
        // member's later datagrams out of its window, and old pulses kept
        // a member that had stopped heard on the bus.
        let taken = match message.message {
            Some(bus_message::Message::Pulse(signed)) => {
                self.take_pulse(now, &signed, author, false) != Pulsed::NotTheirs
                    && Pulse::decode(signed.body.as_slice()).is_ok_and(|pulse| self.newer_on_the_bus(author, pulse.start_id, pulse.session_ms))
            }
            Some(bus_message::Message::Entry(envelope)) => match Entry::read(envelope) {
                Ok(entry) if entry.body.author as usize == author && self.verifies(&entry) => {
                    let held = self.logs[author].offered(&entry) == Offered::Held;
                    self.take_entry(entry, out);
                    !held
                }
                _ => false,
            },
            None => false,
        };
        if taken {
            if let Some(made) = made {
                self.sealers.insert(place, made);
            }
            self.windows.entry((author, header.start_id)).or_default().accept(header.counter);
            self.heard_on_bus[author] = Some(now);
            self.progress(now, out);
        }
        taken
    }

    /// Takes a member's pulse, from the bus or from the member's own link
    /// (`over_its_link`). A pulse counts for who is heard when it is newer
    /// than the last one of its start.
    fn take_pulse(&mut self, now: Time, signed: &Signed, author: usize, over_its_link: bool) -> Pulsed {
        let Ok(mut pulse) = Pulse::decode(signed.body.as_slice()) else { return Pulsed::NotTheirs };
        // It is kept, and told to whoever watches: a log a machine of the epoch.
        pulse.heads.truncate(self.n());
        let member = pulse.member as usize;
        if pulse.epoch_id != self.epoch.0 || member != author || member == self.me || !self.view().is_member(member) {
            return Pulsed::NotTheirs;
        }
        // No newer than the last one taken: of the same start and no later
        // in it, or of a start before that one. A pulse of an earlier start
        // is no word of where the member is now; taken as its newest, the
        // old pulses of two starts, sent again by turns, each replaced the
        // other and kept a member that had stopped heard.
        let known = self.heard[member].as_ref().is_some_and(|last| {
            if last.pulse.start_id == pulse.start_id { pulse.session_ms <= last.pulse.session_ms } else { self.start_place(member, pulse.start_id) < self.start_place(member, last.pulse.start_id) }
        });
        let Some(key) = self.vouched[member].get(&pulse.start_id).or_else(|| self.greeted_keys[member].as_ref().filter(|(start, _)| *start == pulse.start_id).map(|(_, key)| key)) else {
            return Pulsed::NotTheirs;
        };
        if !crypto::verify(key, CTX_PULSE, &signed.body, &signed.signature) {
            return Pulsed::NotTheirs;
        }
        // How far the term's leader settled its log: its own word, or what
        // a member heard of it. A member that the leader does not reach
        // learns it from one the leader does. It only rises, so a pulse
        // that is not newer than the last one says it too: the word a
        // machine is sent as it is removed comes in the same moment as a
        // pulse before it.
        if pulse.term == self.state.term() {
            self.settled_seen = self.settled_seen.max(pulse.settled);
        }
        if known {
            // The bus or the link brought it first; nothing else rests on this copy.
            return Pulsed::Known;
        }
        if over_its_link {
            self.met[member] = Some(pulse.start_id);
        }
        for (log, head) in pulse.heads.iter().enumerate().take(self.n()) {
            self.want[log] = self.want[log].max(*head);
        }
        let counts = self.met[member] == Some(pulse.start_id);
        // Its clock against this machine's: shown to the operator, never
        // an order of anything.
        let ahead_ms = match (pulse.wall_ms, self.wall_at(now)) {
            (0, _) | (_, None) => None,
            (theirs, Some(ours)) => Some((i128::from(theirs) - i128::from(ours)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64),
        };
        self.heard[member] = Some(Heard { at: now, counts, pulse, ahead_ms });
        Pulsed::New
    }

    // ----- links

    /// A link to `member` is up, in either direction. The shell verified
    /// the peer's certificate to that member's pinned key.
    pub fn link_up(&mut self, now: Time, id: LinkId, member: usize, out: &mut Vec<Out>) {
        if member >= self.n() || member == self.me || !self.view().is_member(member) {
            out.push(Out::LinkClose { link: id, reason: "no member of this epoch".to_string() });
            return;
        }
        self.links.insert(id, LinkState { member, greeted: false });
        let generation = self.sealing.unwrap_or_default();
        let hello = Hello {
            epoch_id: self.epoch.0.to_vec(),
            charter_sha256: self.sealed.view.sha256.to_vec(),
            start_id: self.start.0,
            bus_public_key: self.bus.public().to_vec(),
            voucher: self.key_record.voucher.clone(),
            session_ms: now.0,
            term: self.state.term(),
            heads: self.durable.clone(),
            key_term: generation.term,
            key_generation: generation.n,
        };
        out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Hello(hello)) });
    }

    pub fn link_down(&mut self, id: LinkId) {
        self.links.remove(&id);
        for fetch in &mut self.fetching {
            if fetch.is_some_and(|(_, over)| over == id) {
                *fetch = None;
            }
        }
    }

    fn link_to(&self, member: usize) -> Option<LinkId> {
        self.links.iter().find(|(_, state)| state.member == member && state.greeted).map(|(id, _)| *id)
    }

    fn greeted_links(&self) -> Vec<LinkId> {
        self.links.iter().filter(|(_, state)| state.greeted).map(|(id, _)| *id).collect()
    }

    /// A frame that arrived on a link.
    pub fn link_frame(&mut self, now: Time, id: LinkId, frame: LinkFrame, out: &mut Vec<Out>) {
        let Some(member) = self.links.get(&id).map(|state| state.member) else { return };
        match frame.frame {
            Some(link_frame::Frame::Hello(hello)) => self.greeted(now, id, member, hello, out),
            Some(link_frame::Frame::Pulse(signed)) => {
                self.take_pulse(now, &signed, member, true);
            }
            Some(link_frame::Frame::Fetch(fetch)) => self.answer_fetch(id, &fetch, out),
            Some(link_frame::Frame::Entries(entries)) => {
                let author = entries.author as usize;
                let before = self.logs.get(author).map(AuthorLog::head);
                for envelope in entries.entries {
                    if let Ok(entry) = Entry::read(envelope) {
                        self.take_entry(entry, out);
                    }
                }
                // An answer that brought the log no further is like none:
                // the next is asked of another member, after the wait. What
                // a claim names may be held by nobody, and is asked for now
                // and then for the rest of the epoch, not at every tick.
                if before.is_some_and(|before| self.logs[author].head() > before) {
                    self.fetching[author] = None;
                    if entries.more {
                        self.fetch(now, author, id, out);
                    }
                }
            }
            Some(link_frame::Frame::Entry(envelope)) => {
                if let Ok(entry) = Entry::read(envelope) {
                    self.take_entry(entry, out);
                }
            }
            Some(link_frame::Frame::KeyAsk(KeyAsk {})) => self.grant(id, out),
            Some(link_frame::Frame::KeyGrant(grant)) => self.granted(now, member, &grant),
            Some(link_frame::Frame::Bye(_)) => {
                self.link_down(id);
                out.push(Out::LinkClose { link: id, reason: "the peer said goodbye".to_string() });
            }
            // What a link between members does not carry.
            _ => {}
        }
        self.progress(now, out);
    }

    fn greeted(&mut self, now: Time, id: LinkId, member: usize, hello: Hello, out: &mut Vec<Out>) {
        if hello.epoch_id != self.epoch.0 || hello.charter_sha256 != self.sealed.view.sha256 {
            self.links.remove(&id);
            out.push(Out::LinkClose { link: id, reason: "another epoch, or another charter".to_string() });
            return;
        }
        if let Some(state) = self.links.get_mut(&id) {
            state.greeted = true;
        }
        // The link is the member's own: what it says of its start here is
        // the member's word, and its pulses are verified with it.
        // One start of a machine greets, its newest: no other's word is kept.
        if hello.bus_public_key.len() == crypto::PUBLIC_KEY_LEN {
            self.greeted_keys[member] = Some((hello.start_id, hello.bus_public_key));
        }
        self.met[member] = Some(hello.start_id);
        for (log, head) in hello.heads.iter().enumerate().take(self.n()) {
            self.want[log] = self.want[log].max(*head);
        }
        // It holds more of this machine's log than this start does: what it
        // hands over is waited for from now on.
        if hello.heads.get(self.me).is_some_and(|head| *head > self.logs[self.me].head())
            && self.first_tick.is_some_and(|first| now.since(first) < OWN_LOG_GREETED_MS)
            && let Some((_, since)) = &mut self.own_log
        {
            *since = now;
        }
        self.show_own_log(id, hello.heads.get(self.me).copied().unwrap_or(0), out);
        for author in 0..self.n() {
            self.show_two_histories(id, author, out);
        }
        self.grant(id, out);
        let wanted = self.state.generation();
        if wanted != Generation::default() && self.sealing != Some(wanted) {
            out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::KeyAsk(KeyAsk {})) });
        }
    }

    /// Shows the member at the other end of a new link this machine's own
    /// entry at the place it says it holds its log to, and the first entry
    /// of that entry's start. Where its copy of this machine's log parts
    /// from this machine's own at or before that place, one of the two
    /// verifies there and differs from the entry it holds: it finds the two
    /// histories, even when both logs are as long (the heads of a pulse
    /// tell nothing then). Where the logs are one, both are entries it
    /// holds. Only what is on disk here is shown.
    fn show_own_log(&self, id: LinkId, held: u64, out: &mut Vec<Out>) {
        let log = &self.logs[self.me];
        let Some(entry) = log.get(held.min(self.durable[self.me])) else { return };
        let start = entry.body.start_id;
        let mut first = entry;
        for seq in (1..entry.body.seq).rev() {
            match log.get(seq) {
                Some(earlier) if earlier.body.start_id == start => first = earlier,
                _ => break,
            }
        }
        if first.body.seq != entry.body.seq {
            out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Entry(first.envelope.clone())) });
        }
        out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Entry(entry.envelope.clone())) });
    }

    /// Shows the member at the other end of a link the two histories of
    /// `author` found here, when they were.
    fn show_two_histories(&self, id: LinkId, author: usize, out: &mut Vec<Out>) {
        if let Some((held, arrived)) = &self.two_histories[author] {
            for envelope in [held, arrived] {
                out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Entry(envelope.clone())) });
            }
        }
    }

    /// Hands the member at the other end of a link the key generation in
    /// effect, when it is held here, and the leader's next one when this
    /// machine made it.
    fn grant(&mut self, id: LinkId, out: &mut Vec<Out>) {
        let Some(member) = self.links.get(&id).map(|state| state.member) else { return };
        if !self.view().is_member(member) {
            return;
        }
        let in_effect = self.state.generation();
        for (generation, key) in &self.keys {
            let next_of_mine = *generation > in_effect && self.leads();
            if (*generation == in_effect && self.sealing == Some(in_effect)) || next_of_mine {
                let grant = KeyGrant { key_term: generation.term, key_generation: generation.n, key: key.bytes().to_vec() };
                out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::KeyGrant(grant)) });
            }
        }
    }

    /// A key a member handed over. The generation in effect is taken when
    /// it is the one the leader announced; a later one is the leader's
    /// alone to hand out, before it announces it.
    fn granted(&mut self, now: Time, from: usize, grant: &KeyGrant) {
        let generation = Generation { term: grant.key_term, n: grant.key_generation };
        let Some(key) = EpochKey::from_slice(&grant.key) else { return };
        let in_effect = self.state.generation();
        let takes = if generation == in_effect {
            key.check().as_slice() == self.state.check()
        } else {
            generation > in_effect && from == self.state.leader()
        };
        if takes {
            self.hold_key(generation, key);
            self.use_the_key_in_effect(now);
        }
    }

    fn dial_whom_it_lacks(&mut self, now: Time, out: &mut Vec<Out>) {
        let view = self.view();
        for member in (0..self.n()).filter(|member| *member != self.me && view.is_member(*member)) {
            let linked = self.links.values().any(|state| state.member == member);
            if !linked && self.dialled[member].is_none_or(|last| now.since(last) >= DIAL_EVERY_MS) {
                self.dialled[member] = Some(now);
                out.push(Out::Dial(member));
            }
        }
    }

    // ----- gaps

    /// Asks the member at the other end of `over` for `author`'s log from
    /// where it ends here. Its author is asked as far as the log is known
    /// to exist, and another member as far as a claim or a word names it
    /// too. The author's own greeting says how far its log goes, and what a
    /// fetch of its log asks for tells a start that reads its own log back
    /// how far that goes (`answer_fetch`): never what a claim says.
    fn fetch(&mut self, now: Time, author: usize, over: LinkId, out: &mut Vec<Out>) {
        let from = self.logs[author].head() + 1;
        let of_its_author = self.links.get(&over).is_some_and(|state| state.member == author);
        let to = if self.forked[author] {
            self.sought[author]
        } else if of_its_author {
            self.want[author]
        } else {
            self.want[author].max(self.sought[author])
        };
        if to < from {
            return;
        }
        self.fetching[author] = Some((now, over));
        let fetch = Fetch { author: author as u32, from_seq: from, to_seq: to };
        out.push(Out::LinkSend { link: over, frame: link(link_frame::Frame::Fetch(fetch)) });
    }

    /// Asks for what is known to exist, or named by a claim or a word, and
    /// is not held: of a member that holds more (the author itself when its
    /// log is known to go further, a member whose pulse says so), else of
    /// any member, one after another. An answer is waited for, and one that
    /// brought nothing is like none (`link_frame`): the next member is
    /// asked after the wait. A member that holds more is asked at once
    /// when the one asked last holds no more. Of a machine with two
    /// histories the log is asked for as far as a claim or a word names
    /// it and no further, and never of the machine itself (`take_entry`).
    fn fetch_what_it_lacks(&mut self, now: Time, out: &mut Vec<Out>) {
        for author in 0..self.n() {
            let head = self.logs[author].head();
            let exists = !self.forked[author] && self.want[author] > head;
            if !(exists || self.sought[author] > head) {
                continue;
            }
            let asked = self.fetching[author];
            let waited = asked.is_none_or(|(at, _)| now.since(at) >= FETCH_WAIT_MS);
            let last = asked.map(|(_, over)| over);
            let holds = |member: usize| self.pulse_of(member).and_then(|pulse| pulse.heads.get(author).copied()).unwrap_or(0) > head;
            let asked_of = |state: &LinkState| state.greeted && (exists || state.member != author);
            let mut sources: Vec<LinkId> = self.link_to(author).filter(|_| author != self.me && exists).into_iter().collect();
            for (id, state) in &self.links {
                if asked_of(state) && holds(state.member) && !sources.contains(id) {
                    sources.push(*id);
                }
            }
            let holders = sources.len();
            for (id, state) in &self.links {
                if asked_of(state) && !sources.contains(id) {
                    sources.push(*id);
                }
            }
            let source = if waited {
                let after = last.and_then(|last| sources.iter().position(|id| *id == last)).map_or(0, |at| at + 1);
                sources.get(after).or(sources.first()).copied()
            } else if last.is_some_and(|last| sources[..holders].contains(&last)) {
                None
            } else {
                sources[..holders].first().copied()
            };
            if let Some(over) = source {
                self.fetch(now, author, over, out);
            }
        }
    }

    fn answer_fetch(&mut self, id: LinkId, fetch: &Fetch, out: &mut Vec<Out>) {
        let author = fetch.author as usize;
        if author >= self.n() {
            return;
        }
        // A member that asks a recovering start for its own entries knows
        // they exist: that is how far its log goes, whoever holds the end.
        if self.recovering && author == self.me {
            self.want[author] = self.want[author].max(fetch.to_seq);
        }
        let to = fetch.to_seq.min(self.durable[author]);
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;
        for entry in self.logs[author].range(fetch.from_seq, to) {
            let size = entry.envelope.body.len() + entry.envelope.signature.len();
            if !entries.is_empty() && bytes + size > FETCH_BYTES {
                more = true;
                break;
            }
            bytes += size;
            entries.push(entry.envelope.clone());
        }
        out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Entries(Entries { author: fetch.author, entries, more })) });
    }

    // ----- entries

    /// Whether an entry is its author's: a start's first entry by the key
    /// its certificate vouches for, any other by the key its start's first
    /// entry vouched for. The certificate is read at the time the entry
    /// names, so an entry verifies the same whenever it is read.
    fn verifies(&self, entry: &Entry) -> bool {
        let author = entry.body.author as usize;
        if entry.body.epoch_id != self.epoch.0 || author >= self.n() {
            return false;
        }
        let start = entry.body.start_id;
        if entry.body.kind == frame::KEY {
            return chain::start_key(&self.sealed, self.trust.as_ref(), entry).is_some();
        }
        self.vouched[author].get(&start).is_some_and(|key| crypto::verify(key, CTX_ENTRY, &entry.envelope.body, &entry.envelope.signature))
    }

    /// A start's first entry that was verified and taken: its key is the
    /// one the start's later entries are verified with.
    fn note_key(&mut self, entry: &Entry) {
        if entry.body.kind == frame::KEY
            && let Ok(record) = KeyRecord::decode(entry.body.payload.as_slice())
        {
            self.vouched[entry.body.author as usize].insert(entry.body.start_id, record.bus_public_key);
            self.vouched_at[entry.body.author as usize].insert(entry.body.start_id, entry.body.seq);
        }
    }

    /// Where a start of `member` stands among that member's starts: the
    /// place of its first entry in the member's log. A start known from a
    /// link's greeting alone has no entry here yet, and is its newest.
    fn start_place(&self, member: usize, start: u64) -> u64 {
        self.vouched_at[member].get(&start).copied().unwrap_or(u64::MAX)
    }

    /// Whether a pulse of `member` that the bus brought is newer than every
    /// one it brought before, and noted as the newest when it is: of a
    /// later start, or later in the same one.
    fn newer_on_the_bus(&mut self, member: usize, start: u64, session_ms: u64) -> bool {
        let newer = match self.bus_pulses[member] {
            None => true,
            Some((last, session)) if last == start => session_ms > session,
            Some((last, _)) => self.start_place(member, start) > self.start_place(member, last),
        };
        if newer {
            self.bus_pulses[member] = Some((start, session_ms));
        }
        newer
    }

    /// An entry that arrived, from the bus or a link: taken as its
    /// author's next when it is, kept while those before it are fetched,
    /// and told as a fork when its author has two histories.
    fn take_entry(&mut self, entry: Entry, out: &mut Vec<Out>) {
        let author = entry.body.author as usize;
        if entry.body.epoch_id != self.epoch.0 || author >= self.n() {
            return;
        }
        // Of a machine with two histories nothing more is taken, but for
        // what a claim or a word names of its log, where that continues
        // the history held here. The members hold such a log to different
        // places (each stopped where it was when the two histories were
        // found), and a claim names it as far as its author holds it: a
        // member that held less could never judge the claim, and stayed in
        // the term before when the lead passed.
        if self.forked[author] && !(entry.body.seq <= self.sought[author] && self.logs[author].offered(&entry) == Offered::Next) {
            return;
        }
        match self.logs[author].offered(&entry) {
            Offered::Held => {}
            Offered::Ahead => {
                // Its author's word that the log goes as far, where its
                // signature is read here already. Otherwise it is no word at
                // all: a member that holds more says so itself.
                if self.verifies(&entry) {
                    self.want[author] = self.want[author].max(entry.body.seq);
                }
                let small = entry.envelope.body.len() <= AHEAD_BYTES;
                if small && entry.body.seq <= self.logs[author].head() + AHEAD_MAX {
                    self.ahead[author].insert(entry.body.seq, entry);
                }
            }
            Offered::Fork => {
                if self.verifies(&entry) {
                    self.forked[author] = true;
                    self.ahead[author].clear();
                    out.push(Out::Event(Event::Forked(author)));
                    // Every member it is linked with, and every member it
                    // greets from now on, is shown both entries: the one
                    // held here and the one that arrived. Whichever differs
                    // from its own copy shows it the fork. Its author finds
                    // it in its own log and writes nothing more; a member
                    // finds it wherever the two histories went.
                    let held = self.logs[author].get(entry.body.seq).or_else(|| self.logs[author].get(self.logs[author].head()));
                    if let Some(held) = held {
                        self.two_histories[author] = Some((held.envelope.clone(), entry.envelope.clone()));
                        for id in self.greeted_links() {
                            self.show_two_histories(id, author, out);
                        }
                    }
                }
            }
            Offered::Next => {
                let mut next = Some(entry);
                while let Some(entry) = next.take() {
                    if self.logs[author].offered(&entry) != Offered::Next || !self.verifies(&entry) {
                        break;
                    }
                    self.note_key(&entry);
                    self.note_answer(&entry);
                    self.note_promise(&entry);
                    self.note_stamp(&entry);
                    out.push(Out::Persist { author, seq: entry.body.seq, envelope: entry.envelope.clone() });
                    self.logs[author].append(entry);
                    next = self.ahead[author].remove(&(self.logs[author].head() + 1));
                }
                let head = self.logs[author].head();
                self.ahead[author].retain(|seq, _| *seq > head);
            }
        }
    }

    /// The store's word: `author`'s log is on disk up to `seq`.
    pub fn persisted(&mut self, now: Time, author: usize, seq: u64, out: &mut Vec<Out>) {
        if author >= self.n() {
            return;
        }
        let before = self.durable[author];
        self.durable[author] = before.max(seq.min(self.logs[author].head()));
        // What a recovering start was handed back of its own log is its
        // members' already: it is not sent again.
        if author == self.me && !self.recovering {
            for seq in before + 1..=self.durable[author] {
                self.publish(now, seq, out);
            }
        }
        self.progress(now, out);
    }

    /// Sends one of this machine's own entries, now that it is on disk: a
    /// small one on the bus, and on the link of every member that was not
    /// heard on the bus of late; a large one on every link. A start's key
    /// goes on every link as well: a member that holds another entry in its
    /// place finds the two histories by it, and the bus may lose it.
    fn publish(&mut self, now: Time, seq: u64, out: &mut Vec<Out>) {
        let Some(entry) = self.logs[self.me].get(seq) else { return };
        let envelope = entry.envelope.clone();
        let small = entry.body.payload.len() <= BUS_PAYLOAD_MAX;
        let key = entry.body.kind == frame::KEY;
        let on_the_bus = small && self.seal_onto_the_bus(BusMessage { message: Some(bus_message::Message::Entry(envelope.clone())) }, out);
        for (id, state) in &self.links {
            let quiet = self.heard_on_bus[state.member].is_none_or(|at| now.since(at) > BUS_QUIET_MS);
            if state.greeted && (!on_the_bus || quiet || key) {
                out.push(Out::LinkSend { link: *id, frame: link(link_frame::Frame::Entry(envelope.clone())) });
            }
        }
    }

    /// This machine's next entry, signed and not yet written.
    fn drafted(&self, kind: &str, to: &[usize], re: Option<EntryRef>, payload: Vec<u8>, wall_ms: u64) -> Option<Entry> {
        let log = &self.logs[self.me];
        let body = crate::proto::EnvelopeBody {
            epoch_id: self.epoch.0.to_vec(),
            author: self.me as u32,
            seq: log.head() + 1,
            prev: log.head_hash().map(|hash| hash.to_vec()).unwrap_or_default(),
            start_id: self.start.0,
            term: self.state.term(),
            leader_seq: self.state.applied(),
            frame_version: self.view().frame,
            kind: kind.to_string(),
            to: to.iter().map(|member| *member as u32).collect(),
            re,
            wall_ms,
            payload,
        }
        .encode_to_vec();
        let signature = self.bus.sign(CTX_ENTRY, &body);
        Entry::read(Envelope { body, signature }).ok()
    }

    /// Takes a drafted entry into this machine's log and hands it to the
    /// store.
    fn keep(&mut self, entry: Entry, out: &mut Vec<Out>) -> EntryRef {
        let at = at(self.me, entry.body.seq);
        out.push(Out::Persist { author: self.me, seq: entry.body.seq, envelope: entry.envelope.clone() });
        self.logs[self.me].append(entry);
        at
    }

    /// A recovering start applied, before it was lost, the state each of
    /// its own entries was written under: that far its leader's log was
    /// settled, and it is taken as kept (the path a start takes with what
    /// its store kept) as each of them comes back.
    fn note_stamp(&mut self, entry: &Entry) {
        if self.recovering && entry.body.author as usize == self.me {
            let under = (entry.body.term, entry.body.leader_seq);
            self.kept = Some(self.kept.map_or(under, |kept| kept.max(under)));
        }
    }

    /// What this machine promised in an entry of its own still stands,
    /// wherever the entry comes from: its disk, or a peer that hands it
    /// back to a start that lost its directory. A `gone` entry promises
    /// that it counts for no leader of a term up to the one it names; a
    /// claim, for none before the term it claims.
    fn note_promise(&mut self, entry: &Entry) {
        if entry.body.author as usize != self.me {
            return;
        }
        match entry.body.kind.as_str() {
            frame::GONE => {
                if let Ok(gone) = Gone::decode(entry.body.payload.as_slice()) {
                    self.promised = self.promised.max(gone.upto);
                }
            }
            frame::CLAIM => {
                if let Ok(claim) = Claim::decode(entry.body.payload.as_slice()) {
                    self.promised = self.promised.max(claim.term.saturating_sub(1));
                    self.claiming = self.claiming.max(claim.term);
                }
            }
            _ => {}
        }
    }

    /// A recovering start is back once it heard a member (a pulse over a
    /// link: a greeting alone is the word of a machine that may have been
    /// removed), every other member of its view greeted it or it waited
    /// [`REJOIN_WAIT_MS`] since, it holds its own log on disk as far as any
    /// member says it goes, and its state reached the one its own last
    /// entry was written under ([`Self::note_stamp`]): it writes under no
    /// earlier one. Never on a wait alone. What it held back is then
    /// judged, and its brain handed what it did not answer.
    fn recover_when_due(&mut self, now: Time, out: &mut Vec<Out>) {
        if !self.recovering || self.forked[self.me] {
            return;
        }
        if self.first_heard.is_none() && (0..self.n()).any(|member| member != self.me && self.hears(member, now)) {
            self.first_heard = Some(now);
        }
        let Some(first) = self.first_heard else { return };
        let view = self.view();
        let all_greeted = (0..self.n()).filter(|member| *member != self.me && view.is_member(*member)).all(|member| self.link_to(member).is_some());
        if !all_greeted && now.since(first) < REJOIN_WAIT_MS {
            return;
        }
        let head = self.logs[self.me].head();
        if self.want[self.me] > head || self.durable[self.me] < head {
            return;
        }
        if let Some(last) = self.logs[self.me].get(head) {
            let (term, applied) = (self.state.term(), self.state.applied());
            if term < last.body.term || (term == last.body.term && applied < last.body.leader_seq) {
                return;
            }
        }
        self.recovering = false;
        out.push(Out::Event(Event::Recovered));
    }

    /// Notes the work an entry of this machine's own answers, as its own
    /// entries come from its disk or from a peer that hands them back.
    fn note_answer(&mut self, entry: &Entry) {
        if entry.body.author as usize == self.me
            && frame::answers(&entry.body.kind)
            && let Some(re) = entry.body.re
        {
            self.answered.insert((re.author, re.seq));
        }
    }

    /// Writes an entry of the service's own: a start's key, who is gone, a
    /// claim, the leader's removal and key generation.
    fn write(&mut self, kind: &str, to: &[usize], re: Option<EntryRef>, payload: Vec<u8>, wall_ms: u64, out: &mut Vec<Out>) -> Option<EntryRef> {
        let entry = self.drafted(kind, to, re, payload, wall_ms)?;
        Some(self.keep(entry, out))
    }

    /// Whether an entry of `kind` that this machine wrote waits to be
    /// applied: one in its log after what is applied of it.
    fn pending_of_mine(&self, kind: &str) -> bool {
        self.leads() && self.logs[self.me].range(self.state.applied() + 1, u64::MAX).iter().any(|entry| entry.body.kind == kind)
    }

    /// Why this instance writes nothing now, when it does not.
    fn cannot_write(&self) -> Option<String> {
        if let Some(outcome) = self.state.ended() {
            return Some(format!("the epoch has ended ({})", outcome.as_str_name().trim_start_matches("OUTCOME_").to_lowercase()));
        }
        if !self.is_member() {
            return Some("this instance is no member of the epoch any more".to_string());
        }
        if self.forked[self.me] {
            return Some("this machine's own log has two histories (a restored backup, a cloned disk): it writes nothing more in this epoch".to_string());
        }
        if self.recovering {
            return Some("this machine reads its own log back from the epoch's members before it writes; try again once it is back".to_string());
        }
        if !self.wrote_key {
            return Some("the service has just started and compares its log with its peers before it writes; try again in a moment".to_string());
        }
        None
    }

    /// One entry of this instance's own, refused here with the reason
    /// every member would refuse it for.
    fn act(&mut self, kind: &str, to: &[usize], re: Option<EntryRef>, payload: Vec<u8>, wall_ms: u64, out: &mut Vec<Out>) -> Result<EntryRef, String> {
        if let Some(why) = self.cannot_write() {
            return Err(why);
        }
        let Some(rule) = frame::rule(self.state.frame(), kind) else {
            return Err(format!("the frame's version {} declares no kind \"{kind}\"", self.view().frame));
        };
        if rule.may_send == Who::Leader {
            if !self.leads() {
                return Err(format!("the kind \"{kind}\" is the leader's, and this instance does not lead"));
            }
            if self.leader_held {
                return Err("this instance leads and counts no majority of the members: it sends nothing a leader alone may send until it does".to_string());
            }
        }
        let Some(entry) = self.drafted(kind, to, re, payload, wall_ms) else {
            return Err("the message is larger than a log takes".to_string());
        };
        match self.state.verdict(&entry) {
            Verdict::InEffect => Ok(self.keep(entry, out)),
            Verdict::Refused(why) => Err(why),
            Verdict::NeedsClaim(_) | Verdict::NeedsLeader { .. } => Err("the epoch's state is not caught up here yet; try again in a moment".to_string()),
        }
    }

    // ----- what the brain and the operator do

    /// One message of the work, from this instance's intelligence.
    pub fn send(&mut self, wall_ms: u64, kind: &str, to: &[usize], re: Option<EntryRef>, payload: Vec<u8>, out: &mut Vec<Out>) -> Result<EntryRef, String> {
        if frame::rule(self.state.frame(), kind).is_some_and(|rule| rule.class == Class::State) {
            return Err(format!("the kind \"{kind}\" is the service's own, and no message of the work"));
        }
        self.act(kind, to, re, payload, wall_ms, out)
    }

    /// The leader's next version of the frame. The numbers of its kinds
    /// are given here: a kind that stays keeps its own, a new one takes the
    /// next that no kind of the epoch had.
    /// The leader's next version of the frame, and the version it is.
    pub fn ratify(&mut self, wall_ms: u64, proposal: Option<EntryRef>, next: Frame, out: &mut Vec<Out>) -> Result<(EntryRef, u32), String> {
        if self.pending_of_mine(frame::RATIFY) {
            return Err("the frame's last change is not settled yet; try again in a moment".to_string());
        }
        let current = self.state.frame().clone();
        let next = frame::numbered_after(&current, next, self.state.ordinals_used());
        frame::check_next(&current, &next, self.state.ordinals_used()).map_err(|fault| fault.0)?;
        let version = next.version;
        self.act(frame::RATIFY, &[], None, Ratify { proposal, frame: Some(next) }.encode_to_vec(), wall_ms, out).map(|at| (at, version))
    }

    /// The leader pauses the epoch's work, or resumes it. A resume while
    /// the ledger is closed ends that: the epoch's end is not written.
    pub fn pause(&mut self, wall_ms: u64, paused: bool, out: &mut Vec<Out>) -> Result<EntryRef, String> {
        let at = self.act(if paused { frame::PAUSE } else { frame::RESUME }, &[], None, Vec::new(), wall_ms, out)?;
        if !paused
            && let Some(side) = &mut self.ledger
            && side.closing.take().is_some()
        {
            out.push(Out::Event(Event::CloseRefused(CloseFault::Resumed)));
        }
        Ok(at)
    }

    /// This member leaves the epoch: its own word, which the leader makes
    /// the epoch's.
    pub fn leave(&mut self, wall_ms: u64, reason: &str, out: &mut Vec<Out>) -> Result<EntryRef, String> {
        if self.leads() {
            return Err("the leader does not leave: promote another member first, or void the epoch".to_string());
        }
        let remove = Remove { member: self.me as u32, reason: reason.to_string() };
        self.act(frame::REMOVE, &[], None, remove.encode_to_vec(), wall_ms, out)
    }

    /// The leader removes a member. The removal is written once the one
    /// before it is settled.
    pub fn expel(&mut self, member: usize, reason: &str) -> Result<(), String> {
        if let Some(why) = self.cannot_write() {
            return Err(why);
        }
        if !self.leads() {
            return Err("only the leader removes a member".to_string());
        }
        if member == self.me || !self.view().is_member(member) {
            return Err("the leader removes a member other than itself".to_string());
        }
        self.removing[member] = Some(reason.to_string());
        Ok(())
    }

    /// The operator ends the epoch from this instance.
    pub fn void(&mut self, wall_ms: u64, note: &str, out: &mut Vec<Out>) -> Result<EntryRef, String> {
        let declare = Declare { outcome: Outcome::Voided as i32, note: note.to_string(), ..Default::default() };
        self.act(frame::VOID, &[], None, declare.encode_to_vec(), wall_ms, out)
    }

    /// The leader ends the epoch: satisfied, or broken. Where the epoch
    /// has a ledger it is closed first ([`Declared::Closing`]): the epoch
    /// is paused, the members' ledgers are gathered, and the `declare`
    /// that is written then names where the ledger ends.
    pub fn declare(&mut self, wall_ms: u64, outcome: Outcome, note: &str, out: &mut Vec<Out>) -> Result<Declared, String> {
        if !matches!(outcome, Outcome::Satisfied | Outcome::Broken) {
            return Err("the leader declares an epoch satisfied or broken".to_string());
        }
        if self.ledger.is_none() {
            let declare = Declare { outcome: outcome as i32, note: note.to_string(), ..Default::default() };
            return self.act(frame::DECLARE, &[], None, declare.encode_to_vec(), wall_ms, out).map(Declared::Written);
        }
        if let Some(why) = self.cannot_write() {
            return Err(why);
        }
        if !self.leads() {
            return Err(format!("the kind \"{}\" is the leader's, and this instance does not lead", frame::DECLARE));
        }
        if self.leader_held {
            return Err("this instance leads and counts no majority of the members: it sends nothing a leader alone may send until it does".to_string());
        }
        if self.is_closing() {
            return Err("the epoch's end is on its way: its ledger is closed first".to_string());
        }
        let Some((now, _)) = self.clocks else {
            return Err("the service has just started; try again in a moment".to_string());
        };
        if let Some(side) = &mut self.ledger {
            side.closing = Some(Closing { outcome, note: note.to_string(), since: now });
        }
        out.push(Out::Event(Event::Closing));
        self.close_when_due(now, wall_ms, out);
        Ok(Declared::Closing)
    }

    /// The operator makes this member the leader: a claim for the next
    /// term it alone can lead, on the operator's word. What the leader
    /// before wrote and this machine does not hold is not in effect
    /// afterwards.
    pub fn promote(&mut self, wall_ms: u64, out: &mut Vec<Out>) -> Result<EntryRef, String> {
        if let Some(why) = self.cannot_write() {
            return Err(why);
        }
        if self.leads() {
            return Err("this instance leads already".to_string());
        }
        let term = self.state.term();
        let Some(next) = next_term_of(self.me, term.max(self.claiming), self.n(), |term| self.state.leader_of(term)) else {
            return Err("the order does not name this instance".to_string());
        };
        let claim = Claim { term: next, left: term, fences: self.fences(), gone: Vec::new(), by_operator: true };
        self.claim(&claim, wall_ms, out).ok_or_else(|| "the claim could not be written".to_string())
    }

    // ----- taking over

    /// What this machine holds of every other member's log, as a claim
    /// names it.
    fn fences(&self) -> Vec<Fence> {
        (0..self.n())
            .filter(|of| *of != self.me)
            .map(|of| {
                let seq = self.durable[of];
                Fence { author: of as u32, seq, hash: self.logs[of].get(seq).map(|entry| entry.hash.to_vec()).unwrap_or_default() }
            })
            .collect()
    }

    /// The state where the leader's log ends as this machine holds it:
    /// what is applied, and what the leader wrote after it that is on disk
    /// here. When the leader is gone, the next term begins there.
    fn at_fence(&self) -> EpochState {
        let leader = self.state.leader();
        let mut at_fence = self.state.clone();
        for entry in self.logs[leader].range(at_fence.applied() + 1, self.durable[leader]) {
            at_fence.apply(entry);
        }
        at_fence
    }

    /// The members where the leader's log ends as this machine holds it.
    fn view_at_fence(&self) -> View {
        if self.durable[self.state.leader()] > self.state.applied() { self.at_fence().current() } else { self.view() }
    }

    /// Writes a claim. From here on this machine counts for no leader of
    /// a term before the one it claims.
    fn claim(&mut self, claim: &Claim, wall_ms: u64, out: &mut Vec<Out>) -> Option<EntryRef> {
        self.promised = self.promised.max(claim.term.saturating_sub(1));
        self.claiming = self.claiming.max(claim.term);
        self.write(frame::CLAIM, &[], None, claim.encode_to_vec(), wall_ms, out)
    }

    /// Says that the leaders of the terms up to one are gone, when they
    /// are: each has been unable by this machine's own view for as long as
    /// its place asks, and a majority of the members this machine hears
    /// says the same. A member that hears no majority says nothing: it is
    /// the one that is cut off.
    fn gone_when_due(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Out>) {
        if !self.wrote_key || self.forked[self.me] {
            return;
        }
        // The members are those where the leader's log ends as this
        // machine holds it: a machine the leader removed there, settled
        // or not, takes no term.
        let view = self.view_at_fence();
        if !view.is_member(self.me) {
            return;
        }
        let term = self.state.term();
        let mut says = vec![self.able(now)];
        for member in (0..self.n()).filter(|member| *member != self.me && view.is_member(*member) && self.hears(*member, now)) {
            let Some(pulse) = self.pulse_of(member) else { continue };
            if pulse.term > term {
                // A later term began and its claim is not held here yet.
                return;
            }
            says.push(pulse.able);
        }
        if says.len() < view.majority() {
            return;
        }
        // A leader that hears a majority and counts none of it for the
        // length of its lease: the members it hears said it is gone, and
        // nothing it writes is settled any more. It gives the term up, and
        // the next in the order takes over.
        let gives_up = self.leads() && self.leader_held;
        let upto = gone_upto(
            term,
            self.n(),
            |term| self.state.leader_of(term),
            |machine, place| {
                if !view.is_member(machine) {
                    // A machine that is out is waited for by nobody.
                    return place > 0;
                }
                // A machine that said its own term's leader is gone gave
                // that term up: nobody waits for it. This machine gives up
                // a term of its own that it cannot claim any more.
                let gave_up = if machine == self.me {
                    self.promised >= term + place || (place == 0 && gives_up) || (place > 0 && self.cannot_claim(term + place))
                } else {
                    self.hears(machine, now) && self.pulse_of(machine).is_some_and(|pulse| pulse.gone >= term + place)
                };
                if gave_up {
                    return true;
                }
                let wait = FAILOVER_AFTER_MS + place * FAILOVER_STEP_MS;
                self.unable_since[machine].is_some_and(|since| now.since(since) >= wait)
                    && says.iter().filter(|able| **able & (1 << machine) == 0).count() >= view.majority()
            },
        );
        let Some(upto) = upto.filter(|upto| *upto > self.promised) else { return };
        // From here on what this machine holds counts for none of them.
        self.promised = upto;
        let payload = Gone { upto, heads: self.durable.clone() }.encode_to_vec();
        self.write(frame::GONE, &[], None, payload, wall_ms, out);
    }

    /// Whether this machine can claim `term` no more, a later term than the
    /// one it is in: it claimed that term or a later one, and its log is
    /// read as far as it goes. A machine claims a term once and each of its
    /// claims a later one, so it writes no other claim that names the term;
    /// and the one it wrote did not take: it is refused, of a later term,
    /// or names more of a log than this machine holds itself, which a
    /// claim of this service never does. While this machine is heard and
    /// its brain answers, the others would wait for it to take the term,
    /// for good. It says that term's leader is gone, its own word, and the
    /// next machine in the order takes over.
    fn cannot_claim(&self, term: u64) -> bool {
        self.claiming >= term && self.read[self.me] >= self.logs[self.me].head()
    }

    /// Claims the next term this machine leads, once a majority of the
    /// members says the leaders before it are gone, this machine holds
    /// every log as far as they held it, and its own brain answers.
    fn claim_when_due(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Out>) {
        if !self.wrote_key || self.forked[self.me] || !self.brain_answers() || self.leads() {
            return;
        }
        // Every claim in the logs held here that can be judged is judged
        // first: this one is built on the one of the highest term that
        // holds.
        if (0..self.n()).any(|of| self.read[of] < self.durable[of]) || self.logs[self.me].head() > self.durable[self.me] {
            return;
        }
        let term = self.state.term();
        let Some(next) = next_term_of(self.me, term.max(self.claiming), self.n(), |term| self.state.leader_of(term)) else { return };
        let says = |of: usize| self.gone_by[of].as_ref().filter(|(_, gone)| gone.upto.saturating_add(1) >= next);
        if !(0..self.n()).any(|of| says(of).is_some()) {
            return;
        }
        // The members are those where the leader's log ends as this
        // machine holds it.
        let view = self.view_at_fence();
        if !view.is_member(self.me) {
            return;
        }
        // A member's word counts here once this machine holds every log as
        // far as the word names it; what it lacks is asked for.
        let mut gone = Vec::new();
        let mut lacking = Vec::new();
        for of in (0..self.n()).filter(|of| view.is_member(*of)) {
            let Some((seq, said)) = says(of) else { continue };
            let more: Vec<(usize, u64)> =
                said.heads.iter().enumerate().take(self.n()).filter(|(log, head)| **head > self.durable[*log]).map(|(log, head)| (log, *head)).collect();
            if more.is_empty() {
                gone.push(at(of, *seq));
            }
            lacking.extend(more);
        }
        let left_out = !lacking.is_empty();
        for (log, head) in lacking {
            self.ask_for(log, head);
        }
        if gone.len() < view.majority() {
            self.claim_due_since = None;
            return;
        }
        // The claim is due. A word that names more of a log than is here,
        // and a claim of a later term that is not judged, are waited for as
        // long as a fetch is: the entries may be on their way. No longer:
        // they may be held by no member (their holders lost, or never
        // written), and then the word is left out and the claim passed by.
        if left_out || self.unjudged.iter().any(|claim| claim.term > term) {
            let since = *self.claim_due_since.get_or_insert(now);
            if now.since(since) < FETCH_WAIT_MS {
                return;
            }
        }
        self.claim_due_since = None;
        let claim = Claim { term: next, left: term, fences: self.fences(), gone, by_operator: false };
        self.claim(&claim, wall_ms, out);
    }

    /// Notes that a claim or a member's word of who is gone names `log` as
    /// far as `head`: it is asked for. That is no word of how far the log
    /// goes ([`Self::sought`]). A start writes once it holds its own log as
    /// far as the members it hears hold it (`take_pulse`, `greeted`), who
    /// can hand it over: one that waited for what a claim names of its log
    /// wrote no key again, and so nothing at all.
    fn ask_for(&mut self, log: usize, head: u64) {
        self.sought[log] = self.sought[log].max(head);
    }

    /// The judgment of a claim on the logs as they are here now.
    fn judged(&self, author: usize, seq: u64, claim: &Claim, claimed_before: u64) -> Judged {
        let ground =
            Ground { sealed: &self.sealed, logs: &self.logs, durable: &self.durable, read: &self.read, standing: &self.standing, unjudged: &self.unjudged };
        judge_claim(&ground, author, seq, claim, claimed_before)
    }

    /// Takes a claim's judgment: one that holds is kept, and either way
    /// the entry has its verdict.
    fn told_of_a_claim(&mut self, author: usize, seq: u64, judged: Judged, out: &mut Vec<Out>) {
        let refused = match judged {
            Judged::Waits(_) => return,
            Judged::Refused(why) => Some(why),
            Judged::Holds(standing) => {
                self.standing.insert(standing.term, *standing);
                None
            }
        };
        out.push(Out::Event(Event::Entry { author, seq, kind: frame::CLAIM.to_string(), refused }));
    }

    /// Judges the claims that waited for a log, where it is here now.
    fn judge_what_is_here_now(&mut self, out: &mut Vec<Out>) -> bool {
        let mut moved = false;
        let mut at = 0;
        while at < self.unjudged.len() {
            let waits = &self.unjudged[at];
            let (author, seq, before) = (waits.author, waits.seq, waits.claimed_before);
            let claim = if reaches(&self.durable, &waits.held) { self.logs[author].get(seq).and_then(EpochState::claim_of) } else { None };
            match claim.map(|claim| self.judged(author, seq, &claim, before)) {
                None | Some(Judged::Waits(_)) => at += 1,
                Some(judged) => {
                    self.unjudged.remove(at);
                    self.told_of_a_claim(author, seq, judged, out);
                    moved = true;
                }
            }
        }
        moved
    }

    /// Reads what is on disk for claims and for who is found gone. A claim
    /// that holds is kept. One that names more of a log than is here is
    /// kept as not judged, what it names is asked for, and its author's
    /// log is read on: the claim is judged when that is here, and holds up
    /// nothing while it is not.
    fn read_logs(&mut self, out: &mut Vec<Out>) -> bool {
        let mut moved = false;
        loop {
            let mut again = self.judge_what_is_here_now(out);
            for author in 0..self.n() {
                while self.read[author] < self.durable[author] {
                    let seq = self.read[author] + 1;
                    let Some(entry) = self.logs[author].get(seq) else { break };
                    match entry.body.kind.as_str() {
                        frame::GONE => {
                            if let Ok(gone) = Gone::decode(entry.body.payload.as_slice())
                                && self.gone_by[author].as_ref().is_none_or(|(_, last)| gone.upto > last.upto)
                            {
                                out.push(Out::Event(Event::Gone { member: author, upto: gone.upto }));
                                self.gone_by[author] = Some((seq, gone));
                            }
                        }
                        frame::CLAIM => {
                            if let Ok(claim) = Claim::decode(entry.body.payload.as_slice()) {
                                let before = self.claimed_before[author];
                                match self.judged(author, seq, &claim, before) {
                                    // A claim it may be built on is read and not judged yet: it is read again.
                                    Judged::Waits(wanted) if wanted.is_empty() => break,
                                    Judged::Waits(wanted) => {
                                        for (log, head) in wanted {
                                            self.ask_for(log, head);
                                        }
                                        if let Some(held) = named(&claim, author, seq, self.n()) {
                                            self.unjudged.push(Unjudged { author, seq, term: claim.term, claimed_before: before, held });
                                        }
                                    }
                                    judged => self.told_of_a_claim(author, seq, judged, out),
                                }
                                self.claimed_before[author] = before.max(claim.term);
                            }
                        }
                        _ => {}
                    }
                    self.read[author] = seq;
                    again = true;
                }
            }
            if !again {
                break;
            }
            moved = true;
        }
        moved
    }

    /// Follows the claim of the highest term that holds. Most often it
    /// continues the term this machine was in: the log of the leader
    /// before is applied to its fence and the term begins. When it is
    /// built on other claims than this machine followed (the operator
    /// promoted a member that had not held everything), the state is the
    /// one of those claims and every entry is judged again.
    fn follow(&mut self, now: Time, out: &mut Vec<Out>) -> bool {
        let current = self.state.term();
        let Some(top) = self.standing.values().next_back().filter(|standing| standing.term > current) else { return false };
        // The claim of the highest term, and the claims it was built on,
        // down to the one built on the term this machine is in: that one
        // is taken next. A machine that was away for several terms takes
        // them one by one.
        let mut standing = top;
        while standing.left > current {
            match self.standing.get(&standing.left) {
                Some(below) => standing = below,
                None => break,
            }
        }
        let continues = standing.left == current && standing.fence >= self.state.applied();
        if !continues {
            standing = top;
        }
        let (term, author, seq, fence) = (standing.term, standing.author, standing.seq, standing.fence);
        let start = standing.start.clone();
        let former = self.state.leader();
        // An operator's void that is held here stays: it is no part of
        // what the claims make of the epoch. So does an end this machine
        // took from a sealed ledger.
        let voided = self.state.is_voided();
        let elsewhere = self.state.ended_elsewhere();
        if continues {
            self.apply_leader_upto(now, fence, out);
            let taken = self.state.adopt(term, seq);
            debug_assert!(taken && self.state.fold() == start, "a claim's fold is the same wherever it is made");
            self.judged[former] = self.judged[former].min(fence);
        } else {
            self.judged.fill(0);
            self.leaving.fill(false);
            out.push(Out::Event(Event::Rebuilt));
            if let Some(outcome) = start.ended().filter(|_| !voided) {
                out.push(Out::Event(Event::Ended(outcome)));
            }
        }
        self.state = start;
        if voided {
            self.state.void();
        }
        if let Some(outcome) = elsewhere {
            self.state.end_elsewhere(outcome);
        }
        let view = self.view();
        for id in self.links.iter().filter(|(_, state)| !view.is_member(state.member)).map(|(id, _)| *id).collect::<Vec<_>>() {
            self.links.remove(&id);
            out.push(Out::LinkClose { link: id, reason: "it is no member any more".to_string() });
        }
        self.settled = 0;
        self.settled_seen = 0;
        self.majority_heard = now;
        self.removing.fill(None);
        if self.leader_held {
            self.leader_held = false;
            out.push(Out::Event(Event::LeaderHeld(false)));
        }
        // The term's leader counts this member once its pulse says the
        // term it is in: the next tick says so, not the next second's.
        self.last_pulse = None;
        out.push(Out::Event(Event::Term { term, leader: author }));
        true
    }

    // ----- the leader's own

    /// The leader removes a member that said it leaves, or one the
    /// operator named: one removal at a time, each written when the one
    /// before is settled and something of this term is. So the members
    /// before and after a removal that was not settled share a majority.
    fn remove_when_due(&mut self, wall_ms: u64, out: &mut Vec<Out>) {
        if !self.leads() || self.leader_held || !self.wrote_key || self.forked[self.me] {
            return;
        }
        if self.settled < self.state.term_from() || self.pending_of_mine(frame::REMOVE) {
            return;
        }
        let view = self.view();
        let Some(member) = (0..self.n()).find(|member| *member != self.me && view.is_member(*member) && (self.leaving[*member] || self.removing[*member].is_some()))
        else {
            return;
        };
        let reason = self.removing[member].clone().unwrap_or_else(|| "it left".to_string());
        self.write(frame::REMOVE, &[], None, Remove { member: member as u32, reason }.encode_to_vec(), wall_ms, out);
    }

    // ----- keys

    /// The generation in effect is the one datagrams are sealed with, once
    /// its key is held; the one before still opens for a while.
    fn use_the_key_in_effect(&mut self, now: Time) {
        let wanted = self.state.generation();
        if wanted != Generation::default() && self.sealing != Some(wanted) && self.keys.contains_key(&wanted) {
            if let Some(before) = self.sealing {
                self.retired = Some((before, now));
            }
            self.sealing = Some(wanted);
            self.key_asked = None;
        }
        if self.retired.is_some_and(|(_, at)| now.since(at) > KEY_GRACE_MS) {
            self.retired = None;
        }
        let (sealing, retired) = (self.sealing, self.retired.map(|(generation, _)| generation));
        self.keys.retain(|generation, _| *generation >= wanted || Some(*generation) == sealing || Some(*generation) == retired);
        let keys = &self.keys;
        self.sealers.retain(|(generation, _, _), _| keys.contains_key(generation));
    }

    /// The leader gives the bus a key generation when it owes one: the
    /// first, and one after a removal. A member that does not hold the
    /// generation in effect asks for it on its links; when nobody answers
    /// the leader (every member was restarted, and a key is never on
    /// disk), it makes the next one.
    fn keep_a_key(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Out>) {
        self.use_the_key_in_effect(now);
        if !self.wrote_key {
            return;
        }
        // Nobody takes an entry of a log with two histories.
        let leads = self.leads() && !self.leader_held && !self.forked[self.me];
        if leads && self.state.rekey_owed() {
            // A removal that is written and not settled is waited for: the
            // key goes to the members that remain after it.
            if !self.pending_of_mine(frame::REKEY) && !self.pending_of_mine(frame::REMOVE) {
                self.rekey(wall_ms, out);
            }
            return;
        }
        let wanted = self.state.generation();
        if wanted == Generation::default() || self.sealing == Some(wanted) {
            return;
        }
        let greeted = self.greeted_links();
        if greeted.is_empty() || self.key_asked.is_some_and(|at| now.since(at) < FETCH_WAIT_MS) {
            return;
        }
        // Nobody answered: the leader makes the next key. A removal that
        // is written and not settled is waited for here too: a key made
        // before it goes to the machine that is being removed, and is the
        // key in effect after it.
        if leads && self.key_asked.is_some() && !self.pending_of_mine(frame::REKEY) && !self.pending_of_mine(frame::REMOVE) {
            self.rekey(wall_ms, out);
        } else {
            for id in greeted {
                out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::KeyAsk(KeyAsk {})) });
            }
        }
        self.key_asked = Some(now);
    }

    /// The leader makes the next key generation and says so in its log;
    /// the key itself goes to the members over their links.
    fn rekey(&mut self, wall_ms: u64, out: &mut Vec<Out>) {
        let term = self.state.term();
        let current = self.state.generation();
        let next = if current.term == term { Generation { term, n: current.n + 1 } } else { Generation { term, n: 1 } };
        let key = EpochKey::generate(self.entropy.as_mut());
        let rekey = Rekey { key_term: next.term, key_generation: next.n, check: key.check().to_vec() };
        self.hold_key(next, key);
        self.write(frame::REKEY, &[], None, rekey.encode_to_vec(), wall_ms, out);
        for id in self.greeted_links() {
            self.grant(id, out);
        }
    }

    // ----- what took effect

    /// Everything that can be told now: the claims that hold and the term
    /// they make, the leader's state entries that a majority holds, and
    /// each log's entries in their order.
    fn progress(&mut self, now: Time, out: &mut Vec<Out>) {
        loop {
            let mut moved = self.read_logs(out);
            moved |= self.follow(now, out);
            // What was settled before this start, in the term it was kept in.
            let kept = self.kept.filter(|(term, _)| *term == self.state.term()).map_or(0, |(_, mark)| mark);
            // A leader that took the epoch's end from a sealed ledger
            // writes nothing more, and still reads its own log to the end:
            // it counts who holds it and applies what a majority does, so
            // that every member's logs say the end the ledger said.
            let reads_its_log_on = self.state.leader() == self.me && self.state.ended_elsewhere().is_some() && !self.state.is_voided();
            moved |= if self.leads() || reads_its_log_on {
                self.settle(now, kept, out)
            } else {
                self.count_an_ended_terms_claim(now, kept);
                self.settled_seen = self.settled_seen.max(kept);
                self.apply_leader_upto(now, self.settled_seen, out)
            };
            // A recovering start judges nothing: what it answered is not all
            // in its own log yet, and its brain is handed nothing before.
            if !self.recovering {
                moved |= self.judge(out);
            }
            if !moved {
                break;
            }
        }
        self.use_the_key_in_effect(now);
    }

    /// The leader of a term that began with the epoch over (the leader's
    /// `declare` before it lay inside its claim's fence) writes nothing
    /// more, and still counts who took its claim. Until a majority did, a
    /// later claim may pass this one by, and the end with it; once one
    /// did, the members are told so in its pulses, and the end is final
    /// for each of them ([`Self::state_is_final`]). Nothing is applied by
    /// it: the term's start is the whole of its state.
    fn count_an_ended_terms_claim(&mut self, now: Time, kept: u64) {
        if self.state.leader() == self.me && self.state.ended_at().is_some() {
            let mark = self.majority_mark(now).max(kept).min(self.durable[self.me]).min(self.state.applied());
            self.settled = self.settled.max(mark);
        }
    }

    /// The leader applies its own entries as far as a majority holds them,
    /// one at a time: a removal changes who the majority is of. `kept` is
    /// how far a majority held them before this start.
    fn settle(&mut self, now: Time, kept: u64, out: &mut Vec<Out>) -> bool {
        let mut moved = false;
        loop {
            let mark = self.majority_mark(now).max(kept).min(self.durable[self.me]);
            self.settled = self.settled.max(mark.min(self.state.applied()));
            if self.state.applied() >= mark {
                break;
            }
            if !self.apply_leader_upto(now, self.state.applied() + 1, out) {
                break;
            }
            self.settled = self.settled.max(self.state.applied());
            moved = true;
        }
        moved
    }

    /// Applies the current leader's log up to `limit`, as far as it is on
    /// disk here.
    fn apply_leader_upto(&mut self, now: Time, limit: u64, out: &mut Vec<Out>) -> bool {
        let leader = self.state.leader();
        let limit = limit.min(self.durable[leader]);
        let mut moved = false;
        while self.state.applied() < limit {
            let seq = self.state.applied() + 1;
            let Some(entry) = self.logs[leader].get(seq) else { break };
            moved = true;
            match self.state.apply(entry) {
                Applied::Nothing => {}
                Applied::Frame(version) => out.push(Out::Event(Event::Frame(version))),
                Applied::Paused(paused) => out.push(Out::Event(Event::Paused(paused))),
                Applied::Ended(outcome) => out.push(Out::Event(Event::Ended(outcome))),
                Applied::Rekeyed { generation, check } => {
                    if self.keys.get(&generation).is_some_and(|key| key.check().as_slice() != check.as_slice()) {
                        self.keys.remove(&generation);
                        self.sealers.retain(|(of, _, _), _| *of != generation);
                    }
                    out.push(Out::Event(Event::Rekeyed(generation)));
                }
                Applied::Removed(member) => {
                    self.leaving[member] = false;
                    self.removing[member] = None;
                    // The machine that is removed is told that its removal
                    // is settled, before the link to it closes. A member
                    // learns how far its leader's log is settled from the
                    // pulses it is sent, and after this it is sent none: the
                    // links close, and the bus has another key. Told
                    // nothing, it held the entry that removed it without
                    // knowing that it was in effect, and stayed a member of
                    // an epoch whose leader it heard no more (found on
                    // three machines).
                    let farewell = (member != self.me && !self.recovering).then(|| self.signed_pulse_settled(now, seq));
                    for id in self.links.iter().filter(|(_, state)| state.member == member).map(|(id, _)| *id).collect::<Vec<_>>() {
                        if let Some(signed) = &farewell {
                            out.push(Out::LinkSend { link: id, frame: link(link_frame::Frame::Pulse(signed.clone())) });
                        }
                        self.links.remove(&id);
                        out.push(Out::LinkClose { link: id, reason: "it is no member any more".to_string() });
                    }
                    out.push(Out::Event(Event::Removed(member)));
                }
                Applied::Void(why) => out.push(Out::Event(Event::Void { seq, why })),
            }
        }
        moved
    }

    /// Judges each log's entries in their order, as far as they are on
    /// disk and can be told.
    fn judge(&mut self, out: &mut Vec<Out>) -> bool {
        let mut moved = false;
        for author in 0..self.n() {
            while self.judged[author] < self.durable[author] {
                let seq = self.judged[author] + 1;
                let Some(entry) = self.logs[author].get(seq) else { break };
                let kind = entry.body.kind.as_str();
                if matches!(kind, frame::KEY | frame::CLAIM | frame::GONE) {
                    // Read where the logs are read; no verdict is theirs.
                    self.judged[author] = seq;
                    moved = true;
                    continue;
                }
                let refused = match self.state.verdict(entry) {
                    Verdict::InEffect => None,
                    Verdict::Refused(why) => Some(why),
                    Verdict::NeedsClaim(_) | Verdict::NeedsLeader { .. } => {
                        // This machine's own operator ended the epoch: that
                        // word does not wait behind an entry of this
                        // machine's that was written under more of the
                        // leader's log than it holds as settled now. A
                        // start that kept nothing of what was settled is
                        // there, and with nobody left to tell it no later
                        // entry of its own would ever be read: no word of
                        // its operator would end the epoch on it. To the
                        // other members the entry is what their own state
                        // makes of it.
                        if author == self.me
                            && !self.state.is_voided()
                            && self.logs[author].range(seq + 1, self.durable[author]).iter().any(|later| later.body.kind == frame::VOID && self.state.verdict(later) == Verdict::InEffect)
                        {
                            self.state.void();
                            out.push(Out::Event(Event::Ended(Outcome::Voided)));
                            moved = true;
                        }
                        break;
                    }
                };
                let kind = kind.to_string();
                // Its kind is what the frame it was written under says.
                let under = self.state.frame_of(entry.body.frame_version).unwrap_or_else(|| self.state.frame());
                let work = frame::rule(under, &kind).is_some_and(|rule| rule.class == Class::Work);
                let mine = entry.body.to.is_empty() || entry.body.to.contains(&(self.me as u32));
                let leaves = kind == frame::REMOVE
                    && author != self.state.leader()
                    && Remove::decode(entry.body.payload.as_slice()).is_ok_and(|remove| remove.member as usize == author);
                self.judged[author] = seq;
                moved = true;
                let entry_ref = at(author, seq);
                if refused.is_some() {
                    // An entry the brain was handed, written in a term that
                    // ended before it: it is not in effect after all.
                    if self.handed.contains(&(entry_ref.author, seq)) && self.inbox.contains(&entry_ref) {
                        self.inbox.retain(|owed| *owed != entry_ref);
                        out.push(Out::Withdrawn(entry_ref));
                    }
                } else if kind == frame::VOID {
                    if !self.state.is_voided() {
                        self.state.void();
                        out.push(Out::Event(Event::Ended(Outcome::Voided)));
                    }
                } else if leaves {
                    // A member's own word that it leaves: the leader makes
                    // it the epoch's.
                    self.leaving[author] = true;
                } else if work && mine && author != self.me && !self.answered.contains(&(entry_ref.author, seq)) && self.handed.insert((entry_ref.author, seq)) {
                    self.inbox.push_back(entry_ref);
                    if let Some(entry) = self.logs[author].get(seq) {
                        out.push(Out::Deliver(entry.clone()));
                    }
                }
                out.push(Out::Event(Event::Entry { author, seq, kind, refused }));
            }
        }
        moved
    }
}

#[cfg(test)]
impl Member {
    /// Writes an entry that no check of this machine's passed: what the
    /// service of a member that misbehaves would write. What the entry
    /// promises stands from here on, as it does after this machine's next
    /// start: the service overstates, and breaks no promise of its log.
    pub(crate) fn write_unchecked(&mut self, kind: &str, to: &[usize], payload: Vec<u8>, wall_ms: u64, out: &mut Vec<Out>) -> Option<EntryRef> {
        let entry = self.drafted(kind, to, None, payload, wall_ms)?;
        self.note_promise(&entry);
        Some(self.keep(entry, out))
    }

    /// Whether this machine writes now.
    pub(crate) fn may_write(&self) -> bool {
        self.cannot_write().is_none()
    }

    /// The claims read here and not judged, and how many of them could be
    /// judged now: every log as far as they name it is on this disk.
    pub(crate) fn claims_not_judged(&self) -> (usize, usize) {
        (self.unjudged.len(), self.unjudged.iter().filter(|claim| reaches(&self.durable, &claim.held)).count())
    }

    /// How many starts' keys this member keeps for opening datagrams.
    pub(crate) fn sealers_kept(&self) -> usize {
        self.sealers.len()
    }

    /// This member's pulse at `now`, saying that the leader's log is
    /// settled as far as `settled` at the least.
    pub(crate) fn pulse_saying(&self, now: Time, settled: u64) -> Signed {
        self.signed_pulse_settled(now, settled)
    }

    /// This member's pulse at `now` as a release before the clock in a
    /// pulse sends it: it tells no clock.
    pub(crate) fn pulse_of_an_earlier_release(&self, now: Time) -> Signed {
        let mut pulse = Pulse::decode(self.signed_pulse(now).body.as_slice()).expect("its own pulse reads");
        pulse.wall_ms = 0;
        let body = pulse.encode_to_vec();
        Signed { signature: self.bus.sign(CTX_PULSE, &body), body }
    }

    /// This member's greeting, as a service sends it that is wrong about
    /// how far the log of `of` goes: by a thousand entries.
    pub(crate) fn greeting_that_overstates(&self, now: Time, of: usize) -> Hello {
        let mut heads = self.durable.clone();
        heads[of] += 1_000;
        Hello {
            epoch_id: self.epoch.0.to_vec(),
            charter_sha256: self.sealed.view.sha256.to_vec(),
            start_id: self.start.0,
            bus_public_key: self.bus.public().to_vec(),
            voucher: self.key_record.voucher.clone(),
            session_ms: now.0,
            term: self.state.term(),
            heads,
            key_term: 0,
            key_generation: 0,
        }
    }

    /// This member's pulse at `now` as a service sends it that is wrong
    /// about how far the log of `of` goes: by a thousand entries.
    pub(crate) fn pulse_that_overstates(&self, now: Time, of: usize) -> Signed {
        let mut pulse = Pulse::decode(self.signed_pulse(now).body.as_slice()).expect("its own pulse reads");
        pulse.heads[of] += 1_000;
        let body = pulse.encode_to_vec();
        Signed { signature: self.bus.sign(CTX_PULSE, &body), body }
    }

    /// This member's pulse at `now` as a service sends it that names more
    /// logs than the epoch has.
    pub(crate) fn pulse_that_names_more_logs(&self, now: Time, logs: usize) -> Signed {
        let mut pulse = Pulse::decode(self.signed_pulse(now).body.as_slice()).expect("its own pulse reads");
        pulse.heads.resize(logs, 1);
        let body = pulse.encode_to_vec();
        Signed { signature: self.bus.sign(CTX_PULSE, &body), body }
    }

    /// This member's greeting, as another start of it would say it.
    pub(crate) fn greeting_of_another_start(&self, now: Time, start_id: u64) -> Hello {
        Hello {
            epoch_id: self.epoch.0.to_vec(),
            charter_sha256: self.sealed.view.sha256.to_vec(),
            start_id,
            bus_public_key: self.bus.public().to_vec(),
            voucher: self.key_record.voucher.clone(),
            session_ms: now.0,
            term: self.state.term(),
            heads: self.durable.clone(),
            key_term: 0,
            key_generation: 0,
        }
    }

    /// The start whose greeting's key is kept of `member`.
    pub(crate) fn greeted_starts(&self, member: usize) -> Option<u64> {
        self.greeted_keys[member].as_ref().map(|(start, _)| *start)
    }

    /// A pulse of `author` that arrived over its link; how far this member
    /// then holds the leader's log to be settled.
    pub(crate) fn hears_over_its_link(&mut self, now: Time, signed: &Signed, author: usize) -> u64 {
        self.take_pulse(now, signed, author, true);
        self.settled_seen
    }

    pub(crate) fn holds_key(&self, generation: Generation) -> bool {
        self.keys.contains_key(&generation)
    }

    /// When this machine last asked its links for the key in effect.
    pub(crate) fn asked_for_the_key(&self) -> Option<Time> {
        self.key_asked
    }

    /// What a holder of the epoch's key can make of a datagram another
    /// member sealed: the same message under a counter of its choosing,
    /// sealed as that member seals, since every holder of a generation's
    /// key derives every member's key of it. With what the message is: a
    /// pulse, or an entry.
    pub(crate) fn sealed_again(&self, datagram: &[u8], counter: u64) -> Option<(Vec<u8>, bool)> {
        let Ok(Datagram::Sealed { header, associated, sealed }) = wire::read(datagram) else { return None };
        let generation = Generation { term: u64::from(header.key_term), n: u64::from(header.key_generation) };
        let sealer = self.sealer_made(generation, usize::from(header.member), header.start_id)?;
        let plain = sealer.open(header.counter, associated, sealed)?;
        let is_pulse = matches!(BusMessage::decode(plain.as_slice()).ok()?.message, Some(bus_message::Message::Pulse(_)));
        let again = Header { counter, ..header }.encode();
        let mut out = again.to_vec();
        out.extend(sealer.seal(counter, &again, &plain));
        Some((out, is_pulse))
    }

    /// How far this member holds `author`'s log, on disk or not yet.
    pub(crate) fn written(&self, author: usize) -> u64 {
        self.logs[author].head()
    }

    pub(crate) fn heard_on_the_bus(&self, member: usize) -> Option<Time> {
        self.heard_on_bus[member]
    }

    pub(crate) fn linked_to(&self, member: usize) -> bool {
        self.link_to(member).is_some()
    }

    /// How many entries on disk here have no verdict yet.
    pub(crate) fn unjudged(&self) -> u64 {
        (0..self.n()).map(|author| self.durable[author] - self.judged[author]).sum()
    }
}
