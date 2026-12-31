//! One machine's swarm service, whole: the lobby before an epoch and the
//! member in one, the machines heard on the bus, where each machine is
//! reached, and what the watchers (the brain, the swarm page) are told.
//!
//! The service is the shell around this: it hands in what arrived on its
//! sockets and what its callers ask, and carries out what comes back
//! ([`Do`]). Nothing here opens a socket or a file or reads a clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use prost::Message as _;

use crate::builds;
use crate::chain::{LeafKey, Trust, voucher_message};
use crate::charter::Sealed;
use crate::crypto::{BusKey, Entropy};
use crate::frame::{self, Class};
use crate::id::{KeyFp, StartId};
use crate::ledger::{self, Stand};
use crate::lobby::{Beacons, Form, Invite, Known, LinkId, Lobby, LobbyEvent, LobbyOut, LobbyPhase, Machine, Owed, Row, Shown, Standing, same_place};
use crate::member::{BrainReport, CloseFault, Declared, Event, Identity, Member, Out};
use crate::proto::{
    BrainState, Bye, CanList, CharterBefore, ControlRequest, Declare, Delivery, Endpoint, EntryRef, Envelope, EpochChange, EpochInfo, FoundPeer, InvitationRow,
    InviteStanding, KeyRecord, LedgerBinding, LedgerInfo, LedgerStand, LedgerStatement, LinkFrame, MemberLink, MemberRow, Outcome, PairHello, PairedMachine, PeerEndpoints, Peers,
    Pending, Phase, ReadEntry, ReadReply, Role, SealedCharter, SendRequest, Snapshot, TakenBack, ThisMachine, WatchEvent, WireEntry, control_request::Control,
    invite_whom, link_frame, watch_event::Change,
};
use crate::state::Verdict;
use crate::time::{BEACON_EVERY_MS, HANDED_BACK_AFTER_MS, Time};
use crate::wire::{self, Datagram};

/// How many entries the watchers' backlog holds, and how much of a
/// message's text an entry shows.
pub const WIRE_BACKLOG: usize = 200;
/// What a machine that calls is told by an instance that is in an epoch,
/// and by one whose epoch is over and still there.
pub const IN_AN_EPOCH: &str = "this instance is in an epoch";
pub const OVER_AND_NOT_PUT_AWAY: &str = "this instance holds an epoch that is over: its operator puts it away first (/swarm dismiss)";
pub const PREVIEW_BYTES: usize = 2 << 10;

/// The most of the words an epoch ended with (a declare's note, a void's)
/// that the watchers are handed, in bytes: the charter's bound for a goal.
/// The brain sends none longer; a longer note is cut at a character, and
/// the cut is said.
pub const END_WORDS_MAX: usize = crate::charter::GOAL_MAX_BYTES;
/// How much one answer to `Read` carries, whatever is asked.
pub const READ_BYTES: usize = 1 << 20;
/// How many places a machine is remembered at.
const REACH_MAX: usize = 4;
/// A machine that accepted and is not a member yet is called this often.
const HAND_EVERY_MS: u64 = 3_000;

/// What the parts of a node are made with.
pub struct Parts {
    pub trust: Arc<dyn Trust + Send + Sync>,
    /// The key of this start's certificate.
    pub leaf: Arc<dyn LeafKey + Send + Sync>,
    /// A source of random bytes, for each part that needs one.
    pub entropy: Box<dyn FnMut() -> Box<dyn Entropy + Send> + Send>,
    /// This machine's service keeps a ledger database beside it: an
    /// epoch's member is told so ([`Member::with_ledger`]).
    pub ledger: bool,
}

/// What the store held when the service started.
#[derive(Default)]
pub struct Stored {
    /// The epoch this machine is in, with its logs by member, what the
    /// brain acknowledged, and where each member was reached.
    pub sealed: Option<SealedCharter>,
    pub logs: Vec<Vec<Envelope>>,
    pub acked: Vec<EntryRef>,
    pub reach: Vec<PeerEndpoints>,
    /// How far that epoch's leader's log was settled as this machine knew
    /// it, with the term ([`Do::Settled`]).
    pub settled: Option<(u64, u64)>,
    /// The end of that epoch as this machine took it from a sealed
    /// ledger's statement ([`Do::KeepEnd`]).
    pub end: Option<LedgerStatement>,
    /// An epoch that was being formed, and the last invitations that were
    /// declined here: they are told again whatever came between.
    pub pending: Option<Pending>,
    /// The stored epoch is one this machine took back after its swarm
    /// directory was lost, from this member, and reads its own log back
    /// into ([`Do::SealAgain`]): it is not whole yet.
    pub taking_back: Option<u32>,
    /// The ids of the epochs whose directories are here and that were put
    /// away: none of them is taken back.
    pub put_away: Vec<Vec<u8>>,
}

/// A node as [`Node::new_or_in_none`] made it, with what it asks for first
/// and why the stored epoch was not taken up, when it was not.
pub struct Made {
    pub node: Node,
    pub outs: Vec<Do>,
    pub not_taken_up: Option<String>,
}

/// Whom a call goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialTo {
    /// A member of this machine's epoch, on the members' protocol.
    Member(usize),
    /// A machine that is no member yet, on the candidates' protocol.
    Candidate(u64),
}

/// What is to be done.
#[derive(Clone, Debug, PartialEq)]
pub enum Do {
    /// A datagram for the bus: a beacon, or a sealed one.
    Datagram(Vec<u8>),
    /// Call a machine at one of these places. For a member: say
    /// `member_link_up`. For a candidate: `candidate_link_up` with the
    /// token, or `dial_failed`.
    Dial { to: DialTo, reach: Vec<Endpoint> },
    LinkSend { link: LinkId, frame: LinkFrame },
    /// Close the link once what was sent on it is out.
    LinkClose { link: LinkId, reason: String },
    /// Store an entry as its author's next, and say so with `persisted`.
    Persist { author: usize, seq: u64, envelope: Envelope },
    /// The epoch begins: store its sealed charter as this machine's epoch.
    Seal(SealedCharter),
    /// An epoch is taken back from member `from` after this machine's
    /// swarm directory was lost: store its sealed charter as the epoch this
    /// machine reads its own log back into. It is this machine's epoch,
    /// for a later start and for an older release, once [`Do::Whole`].
    SealAgain { sealed: SealedCharter, from: u32 },
    /// The epoch taken back is whole: this machine's own log is read back,
    /// and the epoch is this machine's from here on.
    Whole,
    /// Keep this of an epoch that is being formed, or forget it.
    Keep(Option<Pending>),
    /// The brain took an entry: the store keeps that.
    Acked(EntryRef),
    /// Where the epoch's members are reached, for the next start.
    Reach(Vec<PeerEndpoints>),
    /// How far the term's leader's log is settled as this machine knows
    /// it: kept for the next start, which is handed the last one in
    /// [`Stored::settled`]. A machine learns it from pulses alone, and
    /// what it was told once it is not asked to learn again.
    Settled { term: u64, mark: u64 },
    /// The epoch was put away: this machine is in none.
    Closed,
    /// For the brain.
    Deliver(Delivery),
    Withdrawn(EntryRef),
    /// What to make of the epoch's ledger database: open it, freeze it
    /// under a label, or seal it at these heads with this statement.
    Ledger(Stand),
    /// The epoch's end as this machine took it from a sealed ledger's
    /// statement: kept for the next start, which is handed it in
    /// [`Stored::end`]. No log of this machine says that end, and no
    /// member may be left to say it.
    KeepEnd(LedgerStatement),
    /// For every watcher. Boxed: the epoch's line is the largest thing a
    /// step says, and every other action is far smaller.
    Watch(Box<WatchEvent>),
    /// The members changed: the keys a member's link is verified to are
    /// those of [`Node::pins`] from now on.
    Trust,
}

enum Linked {
    Member,
    /// A candidate link while the lobby runs.
    Candidate,
    /// A candidate link in an epoch: a machine that accepted asks for the
    /// sealed charter, or is called to be handed it.
    Handing(KeyFp),
}

struct Hand {
    owed: Owed,
    called_at: Option<Time>,
    dial: Option<u64>,
}

/// A member whose call on the members' protocol was answered and refused in
/// the handshake, at `place`: a machine in no epoch answers so, one whose
/// swarm directory was lost among them. It is handed the charter back once
/// it has been absent long enough ([`Node::hand_back`]).
struct Return {
    place: Endpoint,
    dial: Option<u64>,
    last: Option<Time>,
    /// How long after the last hand the next one is made: it doubles, up to
    /// the absence time.
    every: u64,
}

struct Run {
    member: Member,
    sealed: SealedCharter,
    fps: Vec<KeyFp>,
    hands: Vec<Hand>,
    wire: VecDeque<WireEntry>,
    wire_dropped: u64,
    ended_ms: u64,
    reason: String,
    /// What the store was last handed of what is settled (term, mark).
    kept: (u64, u64),
    /// The member that handed this machine the epoch back, when it took
    /// it back after its swarm directory was lost.
    taken_back: Option<u32>,
    /// The members whose calls were answered and refused, by member.
    returns: BTreeMap<usize, Return>,
    /// The members this machine's last call to failed on their
    /// certificate's dates by this machine's clock.
    dates: BTreeSet<usize>,
    /// Why the epoch's end this machine last asked for was not written.
    close_refused: String,
    /// How much this machine's ledger database holds of the epoch's
    /// ledger, as the service last counted it: its records, how many of
    /// them are settled, and the seal's digest once the seal is taken.
    ledger_counted: (u64, u64, String),
}

/// A machine of an epoch's charter, as the ledger's keeper needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct LedgerMachine {
    pub name: String,
    /// Its CA certificate, DER.
    pub ca_certificate: Vec<u8>,
    /// Where it was reached.
    pub reach: Vec<Endpoint>,
}

/// The epoch a machine holds, as its ledger's keeper needs it
/// ([`Node::ledger_epoch`]).
#[derive(Clone, Debug)]
pub struct LedgerEpoch {
    pub id: Vec<u8>,
    pub me: usize,
    /// Bit `i`: machine `i` is a member in effect.
    pub members: u32,
    pub machines: Vec<LedgerMachine>,
    pub sealed: Sealed,
    /// This machine led the first term: it formed the epoch.
    pub formed_here: bool,
}

/// What the leader's intelligence is told when it ends an epoch that has a
/// ledger.
pub const CLOSING: &str = "The epoch's work pauses and its ledger is closed first: the epoch ends once the members' ledgers are gathered and a majority holds the end.";

/// What the epoch's work does while the leader's pause waits for a
/// majority, said after why its close was refused.
const PAUSE_WAITS: &str = "The pause it wrote is not held by a majority yet: the epoch's work goes on, and once a majority holds the pause the epoch stays paused: end it again then, or resume it.";

/// Where the epoch's pause stands when its close is given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseStands {
    /// The epoch is paused.
    Holds,
    /// The leader's pause is written, and no majority holds it yet.
    Waits,
    /// The epoch is not paused, and no pause of the leader's waits.
    No,
}

/// Why the epoch's end was not written, in a sentence for the operator and
/// the leader's intelligence, with where the epoch's work stands: paused,
/// going on until a majority holds the leader's pause, or going on. A
/// leader that stopped hearing a majority as the end was declared wrote a
/// pause that no majority holds: the epoch is not paused then.
fn close_refused(why: &CloseFault, pause: PauseStands, name: impl Fn(usize) -> String) -> String {
    let stays = match pause {
        PauseStands::Holds => "The epoch stays paused: end it again, or resume it.",
        PauseStands::Waits => PAUSE_WAITS,
        PauseStands::No => "The epoch is not paused: its work goes on.",
    };
    match why {
        CloseFault::NotLeading => "The epoch's end was not written: this instance leads no longer.".to_string(),
        CloseFault::Resumed => "The epoch's end was not written: the epoch was resumed.".to_string(),
        CloseFault::NoMajority => format!("The epoch's end was not written: this instance counted no majority of the members in time. {stays}"),
        CloseFault::Waits(members) => {
            let names: Vec<String> = members.iter().map(|member| name(*member)).collect();
            format!("The epoch's end was not written: the ledger of {} was not gathered in time. {stays}", names.join(", "))
        }
    }
}

/// The words an epoch ended with, as the watchers are handed them: on one
/// line, a space for each line's end, whole up to `END_WORDS_MAX` bytes, a
/// longer note cut at a character with the cut said.
fn end_words(note: &str) -> String {
    let spaced = note.chars().map(|c| if c.is_whitespace() { ' ' } else { c });
    let words: String = spaced.filter(|c| !c.is_control()).collect();
    if words.len() <= END_WORDS_MAX {
        return words;
    }
    let mut end = END_WORDS_MAX;
    while !words.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [cut: the note is {} bytes]", &words[..end], words.len())
}

/// What the watchers were last told.
#[derive(Default, PartialEq)]
struct Told {
    epoch: Option<EpochChange>,
    /// The epoch's frame, since the epoch's line last named another epoch.
    frame: Option<crate::proto::Frame>,
    can: Vec<String>,
    rows: Vec<MemberRow>,
}

/// A message of the work that the brain did not acknowledge.
pub struct ToHand<F> {
    /// Its author and its place in that member's log.
    pub at: (u32, u64),
    /// A swarm turn of this instance's is started for it: at the leader for
    /// every message, at a member for one that asks for an answer.
    pub starts: bool,
    /// Its size in bytes.
    pub size: usize,
    /// The delivery, made when it is handed over.
    pub delivery: F,
}

pub struct Node {
    machine: Machine,
    me: KeyFp,
    start: StartId,
    seed: [u8; 32],
    bus: BusKey,
    parts: Parts,
    lobby: Lobby,
    beacons: Beacons,
    /// Where each machine was reached, the last place first.
    reach: BTreeMap<KeyFp, Vec<Endpoint>>,
    /// The addresses at which a machine this one has to do with showed its
    /// key on a link since this start, the last first
    /// ([`Self::addresses_of_ours`]).
    shown_at: BTreeMap<KeyFp, Vec<Vec<u8>>>,
    reach_kept: Vec<PeerEndpoints>,
    run: Option<Box<Run>>,
    links: BTreeMap<LinkId, Linked>,
    brain: Option<BrainReport>,
    last_beacon: Option<Time>,
    seq: u64,
    told: Told,
    /// Why what was last formed here ended.
    note: String,
    next_token: u64,
    /// The first six bytes of the id of the epoch the brain's open session
    /// goes on in, as its greeting said; empty for none, and while it is
    /// away.
    named: Vec<u8>,
    /// The epochs whose directories are here and that were put away.
    put_away: BTreeSet<Vec<u8>>,
    /// An epoch the brain named that this machine held nothing of, and that
    /// its operator let go (`/swarm dismiss`): it is not taken back.
    let_go: Vec<u8>,
    /// How long a member is absent before it is handed its charter back
    /// ([`HANDED_BACK_AFTER_MS`]; shorter in the service's own tests).
    handed_back_after_ms: u64,
    /// The name and the soul's seal the brain says this instance has now,
    /// where they are not the ones the node runs under yet
    /// ([`Self::brain_is`]).
    said: Option<(String, Vec<u8>)>,
    /// Why the epoch the store holds was not taken up at this start
    /// ([`Self::new_or_in_none`]): another build's, or one whose CA key is
    /// not this machine's. The node is in no epoch and says so until that
    /// epoch is put away or another is begun here.
    not_taken_up: Option<String>,
    /// Why the service cannot store what it is handed now
    /// ([`Self::store_says`]).
    store_fault: Option<String>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.seed.fill(0);
    }
}

fn frame_of(frame: link_frame::Frame) -> LinkFrame {
    LinkFrame { frame: Some(frame) }
}

fn standing_of(standing: Standing) -> InviteStanding {
    match standing {
        Standing::Calling => InviteStanding::Calling,
        Standing::Pairing => InviteStanding::Pairing,
        Standing::Paired => InviteStanding::Paired,
        Standing::Proposed => InviteStanding::Proposed,
        Standing::Accepted => InviteStanding::Accepted,
        Standing::Declined => InviteStanding::Declined,
        Standing::Failed => InviteStanding::Failed,
    }
}

fn row_of(row: &Row) -> InvitationRow {
    InvitationRow {
        peer: row.peer.map(|fp| fp.0.to_vec()).unwrap_or_default(),
        name: row.name.clone(),
        reach: row.reach.clone(),
        code: row.code.clone(),
        asks_code: row.asks_code,
        standing: standing_of(row.standing) as i32,
        clearance: row.clearance.clone(),
        why: row.why.clone(),
    }
}

fn reach_ok(reach: &Endpoint) -> bool {
    matches!(reach.ip.len(), 4 | 16) && (1..=65_535).contains(&reach.port)
}

/// A minute of a clock, in milliseconds.
const MINUTE_MS: i64 = 60_000;
/// How far past the edges of the minute that was told a clock's measured
/// difference must go before another minute is told: a clock that sits on
/// a minute's edge would otherwise tell every watcher a change each second.
const CLOCK_MARGIN_MS: i64 = 5_000;

/// How far another member's clock is ahead of this machine's, in whole
/// minutes toward zero (behind below 0), as the watchers are told it: the
/// minute `told` stands while `ahead_ms` is within [`CLOCK_MARGIN_MS`] of
/// the measurements that give it.
fn clock_minutes(ahead_ms: i64, told: i32) -> i32 {
    let told_ms = i64::from(told) * MINUTE_MS;
    let (low, high) = match told.signum() {
        1 => (told_ms, told_ms + MINUTE_MS - 1),
        -1 => (told_ms - MINUTE_MS + 1, told_ms),
        _ => (-MINUTE_MS + 1, MINUTE_MS - 1),
    };
    if (low - CLOCK_MARGIN_MS..=high + CLOCK_MARGIN_MS).contains(&ahead_ms) {
        told
    } else {
        (ahead_ms / MINUTE_MS).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

/// Whether the store is handed `known` in place of `kept`, each a term
/// and how far its leader's log is settled: what is settled only rises
/// within a term, and a later term's word stands over an earlier one's. A
/// machine that is behind for a moment after it started again (the claim
/// of its term was not on its disk yet, and it hears a mark of the term
/// before) does not put the earlier word in the later one's place.
fn rose(kept: (u64, u64), known: (u64, u64)) -> bool {
    known.1 > 0 && known > kept
}

impl Node {
    /// A node for this start of the service, with what the store held.
    /// `bus_seed` is the seed of the start's bus key: random bytes that
    /// are never written anywhere.
    pub fn new(machine: Machine, start: StartId, bus_seed: [u8; 32], mut parts: Parts, stored: Stored, now: Time, wall_ms: u64) -> Result<(Self, Vec<Do>), String> {
        let bus = BusKey::from_seed(&bus_seed);
        let mut lobby = Lobby::new(machine.clone(), start, bus.public().to_vec(), Box::new(parts.trust.clone()), Box::new(parts.leaf.clone()), (parts.entropy)())
            .ok_or("this machine's CA certificate does not read")?;
        // No charter that names an epoch this machine put away is taken:
        // its directory is here, and no epoch begins in its place.
        for epoch in &stored.put_away {
            lobby.held_before(epoch.clone());
        }
        if let Some(pending) = &stored.pending {
            lobby.declined_before(&pending.declined);
        }
        let me = lobby.me();
        let mut node = Self {
            machine,
            me,
            start,
            seed: bus_seed,
            bus,
            parts,
            lobby,
            beacons: Beacons::default(),
            reach: BTreeMap::new(),
            shown_at: BTreeMap::new(),
            reach_kept: Vec::new(),
            run: None,
            links: BTreeMap::new(),
            brain: None,
            last_beacon: None,
            seq: 0,
            told: Told::default(),
            note: String::new(),
            next_token: 1 << 62,
            named: Vec::new(),
            put_away: stored.put_away.iter().cloned().collect(),
            let_go: Vec::new(),
            handed_back_after_ms: HANDED_BACK_AFTER_MS,
            said: None,
            not_taken_up: None,
            store_fault: None,
        };
        let mut out = Vec::new();
        if let Some(sealed) = stored.sealed {
            let read = Sealed::read_kept(&sealed, node.parts.trust.as_ref()).map_err(|fault| fault.0)?;
            // An epoch's machines all run one build: a start on another one
            // takes no part in it (`builds`), and a start on its own build
            // takes it up again, since nothing of it was written meanwhile.
            if !builds::same_build(&read.view.charter.build, &node.machine.build) {
                return Err(builds::held_apart(&read.view.charter.build, &node.machine.build));
            }
            node.begin(sealed, read, Vec::new(), stored.logs, &stored.acked, stored.taking_back.is_some())?;
            if let Some(run) = &mut node.run {
                run.taken_back = stored.taking_back;
            }
            // What was settled before this start is in effect before the
            // node says anything of its epoch: an epoch that was over is
            // over, and a machine that was removed is no member.
            if let Some((term, mark)) = stored.settled {
                let mut outs = Vec::new();
                if let Some(run) = &mut node.run {
                    run.kept = (term, mark);
                    run.member.keep_settled(term, mark, now, &mut outs);
                }
                node.member_did(outs, now, wall_ms, &mut out);
            }
            // The end this machine took from a sealed ledger before this
            // start is in effect before the node says anything, too.
            if let Some(statement) = &stored.end {
                let mut taken = Vec::new();
                if let Err(why) = node.end_by(statement, true, now, wall_ms, &mut taken) {
                    // Kept and not read: the epoch is as its logs say.
                    let _ = why;
                }
                out.extend(taken.into_iter().filter(|done| !matches!(done, Do::KeepEnd(_))));
            }
            let fps = node.run.as_ref().map(|run| run.fps.clone()).unwrap_or_default();
            for kept in &stored.reach {
                if let Some(fp) = fps.get(kept.member as usize) {
                    for reach in kept.endpoints.iter().rev() {
                        node.reached(fp, reach.clone());
                    }
                }
            }
            node.reach_kept = stored.reach;
            out.push(Do::Trust);
        } else if let Some(pending) = &stored.pending {
            // What cannot be taken up is forgotten: the operator forms again.
            if node.lobby.resume(pending, now).is_err() {
                out.push(Do::Keep(node.lobby.pending()));
            }
            let mut outs = Vec::new();
            node.lobby.end_what_another_build_formed(&mut outs);
            node.lobby_did(outs, now, wall_ms, &mut out);
        }
        Ok((node, out))
    }

    pub fn me(&self) -> KeyFp {
        self.me
    }

    /// The member of the epoch this machine is in.
    pub fn member(&self) -> Option<&Member> {
        self.run.as_ref().map(|run| &run.member)
    }

    /// The CA certificates a member's link is verified to, by member.
    pub fn pins(&self) -> Vec<(usize, Vec<u8>)> {
        let Some(run) = &self.run else { return Vec::new() };
        let sealed = run.member.sealed();
        let view = run.member.state().current();
        (0..sealed.view.len())
            .filter(|member| *member != run.member.me() && sealed.is_member(*member) && view.is_member(*member))
            .map(|member| (member, sealed.view.charter.members[member].ca_certificate.clone()))
            .collect()
    }

    fn watch(&mut self, at_ms: u64, change: Change, out: &mut Vec<Do>) {
        self.seq += 1;
        out.push(Do::Watch(Box::new(WatchEvent { seq: self.seq, at_ms, change: Some(change) })));
    }

    /// A machine was reached at `reach`: remembered first. A place is its
    /// address and port: reached through another card of this machine, it
    /// is the same place, and its scope says the card it was reached
    /// through last.
    fn reached(&mut self, fp: &KeyFp, reach: Endpoint) {
        if !reach_ok(&reach) || *fp == self.me {
            return;
        }
        let places = self.reach.entry(*fp).or_default();
        places.retain(|held| !same_place(held, &reach));
        places.insert(0, reach);
        places.truncate(REACH_MAX);
    }

    /// A machine is reached at `reach` too, as it was heard or as a member
    /// said: remembered after the places this machine reached it at, while
    /// there is room, and never over one of them.
    fn reached_too(&mut self, fp: &KeyFp, reach: Endpoint) {
        if !reach_ok(&reach) || *fp == self.me {
            return;
        }
        let places = self.reach.entry(*fp).or_default();
        if !places.iter().any(|held| same_place(held, &reach)) && places.len() < REACH_MAX {
            places.push(reach);
        }
    }

    /// The epoch begins, or is taken up after a restart of the service, or
    /// is taken back after this machine's swarm directory was lost
    /// (`recovering`: the member reads its own log back before it writes).
    /// `read` is `sealed` as its caller read it: a charter that is handed
    /// over by its leader's set, the one this machine's store kept as it
    /// was kept ([`Sealed::read_kept`]).
    fn begin(&mut self, sealed: SealedCharter, read: Sealed, owed: Vec<Owed>, logs: Vec<Vec<Envelope>>, acked: &[EntryRef], recovering: bool) -> Result<(), String> {
        let Some(index) = read.view.index_of(&self.me).filter(|index| read.is_member(*index)) else {
            return Err("this machine is no member of the epoch that is stored here".to_string());
        };
        // An epoch begun here takes the store's place of the one held
        // apart, which is put away by it.
        self.not_taken_up = None;
        let bus = BusKey::from_seed(&self.seed);
        let voucher = self.parts.leaf.sign(&voucher_message(&read.view.epoch, self.start, &bus.public()));
        let key = KeyRecord {
            start_id: self.start.0,
            bus_public_key: bus.public().to_vec(),
            leaf_certificate: self.parts.leaf.certificate().to_vec(),
            voucher: voucher.ok_or("this machine's certificate key did not sign")?,
            charter_sha256: read.view.sha256.to_vec(),
        };
        let fps = read.view.fps.clone();
        let identity = Identity { member: index, start: self.start, bus, key };
        let mut member = Member::new(read, identity, logs, acked, recovering, Box::new(self.parts.trust.clone()), (self.parts.entropy)());
        member.set_brain(self.brain);
        if self.parts.ledger {
            member.with_ledger();
        }
        let hands: Vec<Hand> = owed.into_iter().map(|owed| Hand { owed, called_at: None, dial: None }).collect();
        for hand in &hands {
            if let (Some(fp), Some(reach)) = (fps.get(hand.owed.member), &hand.owed.reach) {
                let (fp, reach) = (*fp, reach.clone());
                self.reached(&fp, reach);
            }
        }
        self.run = Some(Box::new(Run {
            member,
            sealed,
            fps,
            hands,
            wire: VecDeque::new(),
            wire_dropped: 0,
            ended_ms: 0,
            reason: String::new(),
            kept: (0, 0),
            taken_back: None,
            returns: BTreeMap::new(),
            close_refused: String::new(),
            ledger_counted: (0, 0, String::new()),
            dates: BTreeSet::new(),
        }));
        Ok(())
    }

    /// A machine handed this one the sealed charter of an epoch while it
    /// forms nothing and holds no invitation. It is taken back when this
    /// machine's swarm directory was lost: the brain says the epoch goes
    /// on, nothing of it is here, the charter holds, this machine accepted
    /// it, and the machine that handed it is another member that accepted
    /// it. Anything else is dropped without an answer.
    fn take_back(&mut self, link: LinkId, fp: KeyFp, sealed: SealedCharter, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        // The link is the lobby's until it is down.
        out.push(Do::LinkClose { link, reason: "a sealed charter was handed over".to_string() });
        let Some((from, read)) = self.taken_back_from(&fp, &sealed) else { return };
        out.push(Do::SealAgain { sealed: sealed.clone(), from: from as u32 });
        match self.begin(sealed, read, Vec::new(), Vec::new(), &[], true) {
            Ok(()) => {
                if let Some(run) = &mut self.run {
                    run.taken_back = Some(from as u32);
                }
                self.note.clear();
                out.push(Do::Trust);
            }
            Err(why) => {
                self.note = why;
                out.push(Do::Closed);
            }
        }
        self.tell(now, wall_ms, out);
    }

    /// The member that handed this machine `sealed`, when the charter is
    /// one this machine takes back (`take_back`), and the charter as it
    /// reads: with its leader's set where it says so, so a member that
    /// hands it with an answer left out hands nothing.
    /// None in an epoch: one that is here is taken back from nobody. Begun
    /// again it would lose its log, and count its datagrams from the first
    /// under the keys it had used.
    /// The lobby closes a link that shows this machine's own key.
    fn taken_back_from(&self, fp: &KeyFp, sealed: &SealedCharter) -> Option<(usize, Sealed)> {
        if self.run.is_some() || self.named.len() != 6 || self.named == self.let_go {
            return None;
        }
        let read = Sealed::read(sealed, self.parts.trust.as_ref()).ok()?;
        let id = read.view.epoch.0;
        if !id.starts_with(&self.named) || self.put_away.contains(id.as_slice()) || !builds::same_build(&read.view.charter.build, &self.machine.build) {
            return None;
        }
        read.view.index_of(&self.me).filter(|me| read.is_member(*me))?;
        let from = read.view.index_of(fp).filter(|from| read.is_member(*from))?;
        Some((from, read))
    }

    /// How long a member is absent before it is handed its charter back.
    pub fn hand_back_after(&mut self, ms: u64) {
        self.handed_back_after_ms = ms;
    }

    /// The brain's greeting named the epoch its open session goes on in:
    /// the first six bytes of its id, or nothing.
    pub fn brain_names(&mut self, epoch_open: &[u8], now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        self.named = if epoch_open.len() == 6 { epoch_open.to_vec() } else { Vec::new() };
        self.tell(now, wall_ms, out);
    }

    /// The brain says who this instance is: its name and its soul's seal.
    /// In an epoch the instance is what its charter says, and what is being
    /// formed was begun under the earlier ones: the node takes the new ones
    /// once it is in no epoch, forms none and has no invitation before it
    /// (here, or at a later tick). A node kept the name and the seal of its
    /// start for its whole run: one that started in an epoch attested that
    /// epoch's seal in the next one it formed or accepted, though its soul
    /// had been sealed again since (the second look at the swarm,
    /// 2026-12-17).
    pub fn brain_is(&mut self, instance: String, soul_sha256: Vec<u8>) {
        self.said = Some((instance, soul_sha256));
        self.take_what_the_brain_said();
    }

    fn take_what_the_brain_said(&mut self) {
        let Some((instance, soul)) = &self.said else { return };
        if self.machine.instance == *instance && self.machine.soul_sha256 == *soul {
            self.said = None;
            return;
        }
        if self.run.is_some() || !self.lobby.identify(instance, soul) {
            return;
        }
        if let Some((instance, soul)) = self.said.take() {
            self.machine.instance = instance;
            self.machine.soul_sha256 = soul;
        }
    }

    /// [`Self::new`]; and where the stored epoch cannot be taken up (it is
    /// not this machine's any more: its CA key is another one), a node in
    /// no epoch, with why. That epoch is left where it is on the disk, so
    /// the node holds it among the epochs put away, with the ones the store
    /// read: none of them is taken back, and no charter begins an epoch in
    /// the place of one. The node that was made in its place started from
    /// nothing and knew none of them (the second look at the swarm,
    /// 2026-12-17).
    pub fn new_or_in_none(machine: Machine, start: StartId, bus_seed: [u8; 32], parts: impl Fn() -> Parts, stored: Stored, now: Time, wall_ms: u64) -> Result<Made, String> {
        let mut held = stored.put_away.clone();
        let declined = stored.pending.as_ref().map(|pending| Pending { declined: pending.declined.clone(), ..Pending::default() });
        let stored_epoch = stored.sealed.as_ref().and_then(|sealed| <crate::proto::Charter as prost::Message>::decode(sealed.charter.as_slice()).ok()).map(|charter| charter.epoch_id);
        let had_an_epoch = stored.sealed.is_some();
        if let Some(id) = stored_epoch.filter(|id| id.len() == 16 && !held.contains(id)) {
            held.push(id);
        }
        match Self::new(machine.clone(), start, bus_seed, parts(), stored, now, wall_ms) {
            Ok((node, outs)) => Ok(Made { node, outs, not_taken_up: None }),
            Err(why) => Self::new(machine, start, bus_seed, parts(), Stored { put_away: held, pending: declined, ..Stored::default() }, now, wall_ms).map(|(mut node, outs)| {
                // Said to the operator, not only logged: the epoch is still
                // on the disk, and what takes it up or puts it away is the
                // operator's to know.
                node.not_taken_up = had_an_epoch.then(|| why.clone());
                Made { node, outs, not_taken_up: Some(why) }
            }),
        }
    }

    /// The epoch the brain says goes on, when this machine is in no epoch
    /// and holds nothing of it: its swarm directory was lost.
    fn lost_epoch(&self) -> Option<&[u8]> {
        let held = self.put_away.iter().any(|id| id.starts_with(&self.named));
        (self.run.is_none() && self.named.len() == 6 && !held && self.named != self.let_go).then_some(self.named.as_slice())
    }

    // ----- time

    pub fn tick(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        self.take_what_the_brain_said();
        if self.last_beacon.is_none_or(|last| now.since(last) >= BEACON_EVERY_MS) {
            self.last_beacon = Some(now);
            let tag = self.run.as_ref().map(|run| run.member.epoch().tag().to_vec()).unwrap_or_default();
            out.push(Do::Datagram(Beacons::datagram(&self.machine, &self.me, self.start, &self.bus, now, &tag, self.lobby.is_open(now))));
            for fp in self.beacons.expire(now) {
                self.listed_no_longer(&fp, wall_ms, out);
            }
        }
        if self.run.is_some() {
            let mut outs = Vec::new();
            if let Some(run) = &mut self.run {
                run.member.tick(now, wall_ms, &mut outs);
            }
            self.member_did(outs, now, wall_ms, out);
            self.hand_the_charter(now, out);
            self.hand_back(now, out);
        } else {
            let mut outs = Vec::new();
            self.lobby.tick(now, wall_ms, &mut outs);
            self.lobby_did(outs, now, wall_ms, out);
        }
        self.tell(now, wall_ms, out);
    }

    /// Whether this machine calls that one: a member of its epoch, or a
    /// machine it is paired with.
    fn is_ours(&self, fp: &KeyFp) -> bool {
        self.lobby.knows(fp) || self.run.as_ref().is_some_and(|run| run.fps.contains(fp))
    }

    /// A machine heard on the bus is listed no longer. Where it was heard
    /// goes with it, unless this machine still calls it. A place was kept
    /// for every key a beacon ever named, for as long as the service ran.
    fn listed_no_longer(&mut self, fp: &KeyFp, wall_ms: u64, out: &mut Vec<Do>) {
        if !self.is_ours(fp) {
            self.reach.remove(fp);
        }
        self.watch(wall_ms, Change::PeerGone(fp.0.to_vec()), out);
    }

    /// The epoch was put away. A member of it that is not paired and that
    /// no beacon names any more has nothing to be called for: where it was
    /// reached goes, as it does with the beacon of any other machine.
    fn forget_who_is_no_longer_ours(&mut self) {
        let (lobby, beacons) = (&self.lobby, &self.beacons);
        self.reach.retain(|fp, _| lobby.knows(fp) || beacons.get(fp).is_some());
        self.shown_at.retain(|fp, _| lobby.knows(fp));
    }

    /// A link under a machine's own key came up with `ip`.
    fn showed_its_key(&mut self, fp: &KeyFp, ip: &[u8]) {
        if !self.is_ours(fp) {
            return;
        }
        let places = self.shown_at.entry(*fp).or_default();
        places.retain(|held| held != ip);
        places.insert(0, ip.to_vec());
        places.truncate(REACH_MAX);
    }

    /// The addresses of the machines this one has to do with: where a link
    /// under the key of a member in effect, or of a machine it is paired
    /// with, came up since this start, and the ones of what is being formed.
    /// The service keeps places at the links' port for their calls. A beacon
    /// is not asked: it names a key and shows none.
    pub fn addresses_of_ours(&self) -> BTreeSet<Vec<u8>> {
        let view = self.run.as_ref().map(|run| (run, run.member.state().current()));
        let in_effect = |fp: &KeyFp| view.as_ref().is_some_and(|(run, view)| run.fps.iter().position(|other| other == fp).is_some_and(|member| view.is_member(member)));
        let shown = self.shown_at.iter().filter(|(fp, _)| self.lobby.knows(fp) || in_effect(fp)).flat_map(|(_, places)| places.iter().cloned());
        shown.chain(self.lobby.addresses().map(<[u8]>::to_vec)).collect()
    }

    /// A machine that accepted is handed the sealed charter until it is
    /// seen as a member: it may not have been reached when the epoch
    /// began. One that is no member any more (removed since, as the logs
    /// say now, whatever the charter's list says) is called no longer:
    /// handed the charter, a machine that was removed began an epoch every
    /// member refused it in.
    fn hand_the_charter(&mut self, now: Time, out: &mut Vec<Do>) {
        let mut next_token = self.next_token;
        let Some(run) = &mut self.run else { return };
        let member = &run.member;
        let view = member.state().current();
        run.hands.retain(|hand| view.is_member(hand.owed.member) && !member.is_linked(hand.owed.member));
        for hand in &mut run.hands {
            let Some(reach) = &hand.owed.reach else { continue };
            if hand.dial.is_some() || hand.called_at.is_some_and(|at| now.since(at) < HAND_EVERY_MS) {
                continue;
            }
            next_token += 1;
            hand.dial = Some(next_token);
            hand.called_at = Some(now);
            out.push(Do::Dial { to: DialTo::Candidate(next_token), reach: vec![reach.clone()] });
        }
        self.next_token = next_token;
    }

    /// A member whose call was answered and refused is handed the sealed
    /// charter back on the candidates' protocol (its swarm directory was
    /// lost), while the epoch runs and both are members, once it has been
    /// unheard here that long and no member heard here names it able. Any
    /// member hands, the inviter or not.
    /// A machine that holds the epoch refuses no call of a member; one that
    /// is no member is never called.
    fn hand_back(&mut self, now: Time, out: &mut Vec<Do>) {
        let after = self.handed_back_after_ms;
        let mut next_token = self.next_token;
        let Some(run) = &mut self.run else { return };
        let member = &run.member;
        let view = member.state().current();
        let handing = member.state().ended().is_none() && view.is_member(member.me()) && !member.is_recovering();
        for (absent, back) in &mut run.returns {
            // Unheard that long here is not linked and not heard here.
            let away = view.is_member(*absent) && !member.named_able(*absent, now) && member.unheard_for(*absent, now) >= after;
            if !handing || !away || back.last.is_some_and(|last| now.since(last) < back.every) {
                continue;
            }
            if back.last.is_some() {
                back.every = back.every.saturating_mul(2).min(after);
            }
            next_token += 1;
            back.dial = Some(next_token);
            back.last = Some(now);
            out.push(Do::Dial { to: DialTo::Candidate(next_token), reach: vec![back.place.clone()] });
        }
        self.next_token = next_token;
    }

    // ----- the bus

    /// A datagram that arrived on the bus from `from`.
    pub fn datagram(&mut self, now: Time, wall_ms: u64, from: &Endpoint, bytes: &[u8], out: &mut Vec<Do>) {
        match wire::read(bytes) {
            Ok(Datagram::Beacon(signed)) => {
                let ours = |fp: &KeyFp| self.lobby.knows(fp) || self.run.as_ref().is_some_and(|run| run.fps.contains(fp));
                let heard = self.beacons.take(now, &self.me, from, signed, &ours);
                if let Some(gone) = heard.gone {
                    self.listed_no_longer(&gone, wall_ms, out);
                }
                if let Some((fp, place)) = heard.also {
                    self.reached_too(&fp, place);
                }
                if let Some(found) = heard.news {
                    self.reached(&found.fp, found.reach.clone());
                    let peer = FoundPeer {
                        id: found.fp.0.to_vec(),
                        name: found.name.clone(),
                        reach: Some(found.reach),
                        release: found.release,
                        open: found.open,
                        busy: found.busy,
                        known: self.lobby.knows_as(&found.fp, &found.name),
                        known_as: self.lobby.known_as_another(&found.fp, &found.name).unwrap_or_default().to_string(),
                        seen_ms: wall_ms,
                        other_build: self.other_build(&found.build),
                        build: found.build,
                    };
                    self.watch(wall_ms, Change::Peer(peer), out);
                }
            }
            Ok(Datagram::Sealed { .. }) => {
                let mut outs = Vec::new();
                if let Some(run) = &mut self.run {
                    run.member.datagram(now, bytes, &mut outs);
                }
                self.member_did(outs, now, wall_ms, out);
            }
            Err(_) => {}
        }
    }

    // ----- links

    /// A link to a member of this machine's epoch is up, in either
    /// direction: its certificate verified to that member's key.
    pub fn member_link_up(&mut self, now: Time, wall_ms: u64, link: LinkId, member: usize, from: &Endpoint, out: &mut Vec<Do>) {
        let Some(run) = &mut self.run else {
            out.push(Do::LinkClose { link, reason: "this instance is in no epoch".to_string() });
            return;
        };
        self.links.insert(link, Linked::Member);
        run.dates.remove(&member);
        let mut outs = Vec::new();
        run.member.link_up(now, link, member, &mut outs);
        let fps = run.fps.clone();
        // Where it was reached: the connection's address, with the port it
        // listens on when one is known.
        if let Some(fp) = fps.get(member).copied() {
            self.showed_its_key(&fp, &from.ip);
            let port = self.reach.get(&fp).and_then(|places| places.first()).map(|place| place.port);
            if let Some(port) = port {
                self.reached(&fp, Endpoint { ip: from.ip.clone(), scope: from.scope, port });
            }
        }
        // What this machine knows of where the members are. A scope is a
        // card of this machine and means nothing on another: it is not told.
        let peers: Vec<PeerEndpoints> = fps
            .iter()
            .enumerate()
            .filter_map(|(index, fp)| {
                let places = self.reach.get(fp).filter(|places| !places.is_empty())?;
                Some(PeerEndpoints { member: index as u32, endpoints: places.iter().map(|place| Endpoint { scope: 0, ..place.clone() }).collect() })
            })
            .collect();
        if !peers.is_empty() {
            out.push(Do::LinkSend { link, frame: frame_of(link_frame::Frame::Peers(Peers { peers })) });
        }
        self.member_did(outs, now, wall_ms, out);
        self.tell(now, wall_ms, out);
    }

    /// A candidate link is up: TLS showed the other end's certificate and
    /// its CA's.
    pub fn candidate_link_up(&mut self, now: Time, wall_ms: u64, link: LinkId, shown: Shown, dialled: Option<u64>, out: &mut Vec<Do>) {
        let fp = self.parts.trust.key_fp(&shown.ca_certificate).filter(|_| self.parts.trust.chains(&shown.leaf, &shown.ca_certificate, wall_ms / 1000));
        if let Some(fp) = fp {
            self.showed_its_key(&fp, &shown.from.ip);
        }
        if self.run.is_none() {
            self.links.insert(link, Linked::Candidate);
            let mut outs = Vec::new();
            self.lobby.link_up(now, wall_ms, link, shown, dialled, &mut outs);
            self.lobby_did(outs, now, wall_ms, out);
            self.tell(now, wall_ms, out);
            return;
        }
        // In an epoch a candidate link is for one thing: a machine that
        // accepted is handed the sealed charter.
        let (Some(fp), Some(run)) = (fp, &mut self.run) else {
            out.push(Do::LinkClose { link, reason: "its certificate does not hold together".to_string() });
            return;
        };
        let Some(token) = dialled else {
            self.links.insert(link, Linked::Handing(fp));
            return;
        };
        if let Some((absent, back)) = run.returns.iter_mut().find(|(_, back)| back.dial == Some(token)) {
            back.dial = None;
            let absent = *absent;
            let reason = if run.fps.get(absent) != Some(&fp) {
                "another machine answers where it was reached"
            } else if run.member.is_linked(absent) || run.member.hears(absent, now) {
                "the member is heard again"
            } else {
                // The bare charter: a greeting would open an invitation on a
                // machine that knows this one.
                out.push(Do::LinkSend { link, frame: frame_of(link_frame::Frame::SealedCharter(run.sealed.clone())) });
                "the sealed charter was handed back"
            };
            out.push(Do::LinkClose { link, reason: reason.to_string() });
            return;
        }
        let Some(hand) = run.hands.iter_mut().find(|hand| hand.dial == Some(token)) else {
            out.push(Do::LinkClose { link, reason: "nothing waits for this call any more".to_string() });
            return;
        };
        hand.dial = None;
        if run.fps.get(hand.owed.member) != Some(&fp) {
            out.push(Do::LinkClose { link, reason: "another machine answers where it was reached".to_string() });
            return;
        }
        let hello = PairHello {
            invite_id: hand.owed.invite_id.clone(),
            instance: self.machine.instance.clone(),
            soul_sha256: self.machine.soul_sha256.clone(),
            epoch_name: run.member.sealed().view.charter.name.clone(),
            leads: true,
            link_port: u32::from(self.machine.link_port),
        };
        out.push(Do::LinkSend { link, frame: frame_of(link_frame::Frame::PairHello(hello)) });
        out.push(Do::LinkSend { link, frame: frame_of(link_frame::Frame::SealedCharter(run.sealed.clone())) });
        out.push(Do::LinkClose { link, reason: "the sealed charter was handed over".to_string() });
    }

    /// A call did not come about. `answered` is the first place where the
    /// connection was made and the handshake failed: a time that ran out is
    /// no refusal. `dates`: a handshake failed on the other end's
    /// certificate's dates, by this machine's clock; that member's row says
    /// so until a link to it is made.
    pub fn dial_failed(&mut self, to: DialTo, answered: Option<Endpoint>, dates: bool) {
        match to {
            DialTo::Candidate(token) => {
                self.lobby.dial_failed(token);
                if let Some(run) = &mut self.run {
                    for hand in &mut run.hands {
                        if hand.dial == Some(token) {
                            hand.dial = None;
                        }
                    }
                    for back in run.returns.values_mut() {
                        if back.dial == Some(token) {
                            back.dial = None;
                        }
                    }
                }
            }
            DialTo::Member(member) => {
                if let Some(run) = &mut self.run {
                    if dates {
                        run.dates.insert(member);
                    } else {
                        run.dates.remove(&member);
                    }
                }
                if let (Some(place), Some(run)) = (answered, &mut self.run) {
                    match run.returns.get_mut(&member) {
                        Some(back) => back.place = place,
                        None => {
                            run.returns.insert(member, Return { place, dial: None, last: None, every: HAND_EVERY_MS });
                        }
                    }
                }
            }
        }
    }

    pub fn link_down(&mut self, now: Time, wall_ms: u64, link: LinkId, out: &mut Vec<Do>) {
        match self.links.remove(&link) {
            Some(Linked::Member) => {
                if let Some(run) = &mut self.run {
                    run.member.link_down(link);
                }
            }
            Some(Linked::Candidate) => self.lobby.link_down(link),
            Some(Linked::Handing(_)) | None => {}
        }
        self.tell(now, wall_ms, out);
    }

    /// A frame that arrived on a link.
    pub fn link_frame(&mut self, now: Time, wall_ms: u64, link: LinkId, frame: LinkFrame, out: &mut Vec<Do>) {
        match self.links.get(&link) {
            Some(Linked::Member) => {
                if let Some(link_frame::Frame::Peers(peers)) = &frame.frame {
                    self.told_where(peers);
                    return;
                }
                let mut outs = Vec::new();
                if let Some(run) = &mut self.run {
                    run.member.link_frame(now, link, frame, &mut outs);
                }
                self.member_did(outs, now, wall_ms, out);
            }
            Some(Linked::Candidate) => {
                let mut outs = Vec::new();
                self.lobby.link_frame(now, wall_ms, link, frame, &mut outs);
                self.lobby_did(outs, now, wall_ms, out);
            }
            Some(Linked::Handing(fp)) => {
                let fp = *fp;
                // Such a caller greets, and has nothing else to say here.
                let Some(link_frame::Frame::PairHello(hello)) = &frame.frame else {
                    out.push(Do::LinkClose { link, reason: "a caller greets first".to_string() });
                    self.links.remove(&link);
                    return;
                };
                let Some(run) = &self.run else { return };
                let sealed = run.member.sealed();
                // The sealed charter is for a member of this epoch that
                // accepted it and was not reached when it began. A machine
                // that says it leads calls for an epoch of its own, a
                // member of this one too: it is told where this instance
                // stands, as any machine that is no member is. Handed this
                // epoch's charter it would call again and again, and its
                // operator would be told nothing.
                // A machine that is linked or heard holds the epoch already:
                // one that asks in its name is a copy of it.
                let absent = |member: usize| !run.member.is_linked(member) && !run.member.hears(member, now);
                // And a member still, as the logs say now: the charter's
                // list holds a machine that was removed since.
                let still = |member: usize| run.member.state().current().is_member(member);
                let accepted = !hello.leads && sealed.view.index_of(&fp).is_some_and(|member| sealed.is_member(member) && still(member) && absent(member));
                if accepted && run.member.is_recovering() {
                    // A start that reads its own log back knows no more than
                    // the charter: whether this member was removed since it
                    // cannot say. No goodbye, which would end the wait of
                    // one that was not: it calls again.
                    out.push(Do::LinkClose { link, reason: "this machine reads its own log back, and hands the charter over once that is whole".to_string() });
                } else if accepted {
                    out.push(Do::LinkSend { link, frame: frame_of(link_frame::Frame::SealedCharter(run.sealed.clone())) });
                    out.push(Do::LinkClose { link, reason: "the sealed charter was handed over".to_string() });
                } else {
                    let over = run.member.state().ended().is_some() || !run.member.state().current().is_member(run.member.me());
                    let reason = if over { OVER_AND_NOT_PUT_AWAY } else { IN_AN_EPOCH }.to_string();
                    out.push(Do::LinkSend { link, frame: frame_of(link_frame::Frame::Bye(Bye { reason: reason.clone() })) });
                    out.push(Do::LinkClose { link, reason });
                }
                self.links.remove(&link);
            }
            None => {}
        }
        self.tell(now, wall_ms, out);
    }

    /// A member said where the members are reached. What this machine
    /// found itself stays first, and a scope the member told, a card of
    /// its own, is none of this machine's.
    fn told_where(&mut self, peers: &Peers) {
        let Some(run) = &self.run else { return };
        let fps = run.fps.clone();
        for told in peers.peers.iter().take(fps.len()) {
            let Some(fp) = fps.get(told.member as usize).copied() else { continue };
            for reach in told.endpoints.iter().take(REACH_MAX) {
                self.reached_too(&fp, Endpoint { scope: 0, ..reach.clone() });
            }
        }
    }

    /// The store's word: `author`'s log is on disk up to `seq`.
    pub fn persisted(&mut self, now: Time, wall_ms: u64, author: usize, seq: u64, out: &mut Vec<Do>) {
        let mut outs = Vec::new();
        if let Some(run) = &mut self.run {
            run.member.persisted(now, author, seq, &mut outs);
        }
        self.member_did(outs, now, wall_ms, out);
        self.tell(now, wall_ms, out);
    }

    // ----- what the parts ask for

    fn lobby_did(&mut self, outs: Vec<LobbyOut>, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        for done in outs {
            match done {
                LobbyOut::Dial { token, reach } => out.push(Do::Dial { to: DialTo::Candidate(token), reach: vec![reach] }),
                LobbyOut::LinkSend { link, frame } => out.push(Do::LinkSend { link, frame }),
                LobbyOut::LinkClose { link, reason } => {
                    self.links.remove(&link);
                    out.push(Do::LinkClose { link, reason });
                }
                LobbyOut::Keep(pending) => out.push(Do::Keep(pending)),
                LobbyOut::Event(LobbyEvent::Invitation(row)) => {
                    if let (Some(fp), Some(reach)) = (row.peer, &row.reach) {
                        self.reached(&fp, reach.clone());
                    }
                    self.watch(wall_ms, Change::Invitation(row_of(&row)), out);
                }
                LobbyOut::Event(LobbyEvent::Paired { fp, name, ca_certificate }) => {
                    if let Some(reach) = self.lobby.reach_of(&fp).cloned() {
                        self.showed_its_key(&fp, &reach.ip);
                    }
                    self.watch(wall_ms, Change::Paired(PairedMachine { id: fp.0.to_vec(), name, ca_certificate }), out);
                }
                LobbyOut::Event(LobbyEvent::Charter { charter, member, leads }) => {
                    self.note.clear();
                    // First the line that holds it: the brain asks its soul
                    // about a charter only while that line does.
                    self.tell(now, wall_ms, out);
                    self.watch(wall_ms, Change::Charter(CharterBefore { charter, member: member as u32, leads }), out);
                }
                LobbyOut::Event(LobbyEvent::Dropped(why)) => self.note = why,
                LobbyOut::Handed { link, fp, sealed } => self.take_back(link, fp, sealed, now, wall_ms, out),
                LobbyOut::Sealed { sealed, read, owed } => {
                    out.push(Do::Seal(sealed.clone()));
                    match self.begin(sealed, *read, owed, Vec::new(), &[], false) {
                        Ok(()) => {
                            self.note.clear();
                            out.push(Do::Trust);
                        }
                        Err(why) => {
                            self.note = why;
                            out.push(Do::Closed);
                        }
                    }
                }
            }
        }
    }

    fn member_did(&mut self, outs: Vec<Out>, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        let mut trust_changed = false;
        for done in outs {
            match done {
                Out::Datagram(bytes) => out.push(Do::Datagram(bytes)),
                Out::Dial(member) => {
                    let reach = self.run.as_ref().and_then(|run| run.fps.get(member)).and_then(|fp| self.reach.get(fp)).cloned().unwrap_or_default();
                    if !reach.is_empty() {
                        out.push(Do::Dial { to: DialTo::Member(member), reach });
                    }
                }
                Out::LinkSend { link, frame } => out.push(Do::LinkSend { link, frame }),
                Out::LinkClose { link, reason } => {
                    self.links.remove(&link);
                    out.push(Do::LinkClose { link, reason });
                }
                Out::Persist { author, seq, envelope } => out.push(Do::Persist { author, seq, envelope }),
                Out::Deliver(entry) => {
                    let author = self.run.as_ref().map(|run| run.member.sealed().view.name(entry.body.author as usize).to_string()).unwrap_or_default();
                    out.push(Do::Deliver(Delivery { at: Some(EntryRef { author: entry.body.author, seq: entry.body.seq }), body: Some(entry.body), author }));
                }
                Out::Withdrawn(at) => out.push(Do::Withdrawn(at)),
                Out::Ledger(stand) => out.push(Do::Ledger(stand)),
                Out::Event(event) => {
                    trust_changed |= matches!(event, Event::Removed(_) | Event::Rebuilt | Event::Term { .. });
                    self.member_event(event, wall_ms, out);
                }
            }
        }
        if trust_changed {
            out.push(Do::Trust);
        }
        if let Some(run) = &mut self.run {
            let known = run.member.settled_known();
            if rose(run.kept, known) {
                run.kept = known;
                out.push(Do::Settled { term: known.0, mark: known.1 });
            }
        }
        let _ = now;
    }

    fn member_event(&mut self, event: Event, wall_ms: u64, out: &mut Vec<Do>) {
        match event {
            Event::Entry { author, seq, kind, refused } => {
                let Some(run) = &mut self.run else { return };
                let Some(entry) = run.member.entry(author, seq) else { return };
                let state = run.member.state();
                let under = state.frame_of(entry.body.frame_version).unwrap_or_else(|| state.frame());
                let work = frame::rule(under, &kind).is_some_and(|rule| rule.class == Class::Work);
                let ordinal = under.kinds.iter().find(|declared| declared.name == kind).map_or(0, |declared| declared.ordinal);
                if matches!(kind.as_str(), frame::DECLARE | frame::VOID)
                    && refused.is_none()
                    && let Ok(said) = Declare::decode(entry.body.payload.as_slice())
                {
                    run.reason = end_words(&said.note);
                    // The epoch ended when the entry that ended it was
                    // written, by its author's clock, as it began by its
                    // leader's: a later start of the service reads the
                    // same time, and not the time it started at.
                    run.ended_ms = entry.body.wall_ms;
                }
                // A record is no text: its row says what it records, in a
                // line cut at a character, and its size is the line's.
                let (preview, bytes): (Vec<u8>, u64) = if work {
                    (entry.body.payload.iter().take(PREVIEW_BYTES).copied().collect(), entry.body.payload.len() as u64)
                } else {
                    let sealed = &run.member.sealed().view;
                    // A version of the frame says what it changed from the
                    // frame its writer wrote under.
                    let said = frame::record_said(&kind, &entry.body.payload, Some(under), |member| sealed.name(member as usize).to_string());
                    let mut end = said.len().min(PREVIEW_BYTES);
                    while !said.is_char_boundary(end) {
                        end -= 1;
                    }
                    (said.as_bytes()[..end].to_vec(), said.len() as u64)
                };
                let row = WireEntry {
                    at: Some(EntryRef { author: author as u32, seq }),
                    at_ms: entry.body.wall_ms,
                    to: entry.body.to.clone(),
                    kind,
                    ordinal,
                    re: entry.body.re,
                    bytes,
                    preview,
                    refused: refused.unwrap_or_default(),
                    work,
                    term: entry.body.term,
                };
                // An entry that is judged again takes its row's place.
                match run.wire.iter_mut().find(|held| held.at == row.at) {
                    Some(held) => *held = row.clone(),
                    None => {
                        run.wire.push_back(row.clone());
                        if run.wire.len() > WIRE_BACKLOG {
                            run.wire.pop_front();
                            run.wire_dropped += 1;
                        }
                    }
                }
                self.watch(wall_ms, Change::Entry(row), out);
            }
            Event::Frame(_) => {
                let frame = self.run.as_ref().map(|run| run.member.state().frame().clone()).unwrap_or_default();
                self.told.frame = Some(frame.clone());
                self.watch(wall_ms, Change::Frame(frame), out);
            }
            Event::Ended(_) => {
                if let Some(run) = &mut self.run {
                    run.close_refused.clear();
                    if run.ended_ms == 0 {
                        run.ended_ms = wall_ms;
                    }
                }
            }
            Event::Closing => {
                if let Some(run) = &mut self.run {
                    run.close_refused.clear();
                }
            }
            Event::CloseRefused(why) => {
                if let Some(run) = &mut self.run {
                    let pause = match (run.member.state().paused_at(), run.member.pause_waits()) {
                        (Some(_), _) => PauseStands::Holds,
                        (None, true) => PauseStands::Waits,
                        (None, false) => PauseStands::No,
                    };
                    let view = &run.member.sealed().view;
                    run.close_refused = close_refused(&why, pause, |member| view.name(member).to_string());
                }
            }
            // What the rows and the epoch's line say: told by what changed.
            Event::Term { .. }
            | Event::Removed(_)
            | Event::Paused(_)
            | Event::Rekeyed(_)
            | Event::Gone { .. }
            | Event::Forked(_)
            | Event::LeaderHeld(_)
            | Event::Heard { .. }
            | Event::Void { .. }
            | Event::Rebuilt => {}
            Event::Recovered => out.push(Do::Whole),
        }
    }

    // ----- the brain

    /// The brain's state while it is attached; `None` when it is away.
    pub fn brain(&mut self, report: Option<BrainReport>, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        self.brain = report;
        if report.is_none() {
            self.named.clear();
        }
        if let Some(run) = &mut self.run {
            run.member.set_brain(report);
        }
        self.tell(now, wall_ms, out);
    }

    /// The machines this one was paired with before, as its brain keeps
    /// them.
    pub fn known(&mut self, known: Vec<Known>) {
        self.lobby.set_known(known);
    }

    /// The brain took an entry.
    pub fn ack(&mut self, at: EntryRef, out: &mut Vec<Do>) {
        if let Some(run) = &mut self.run {
            run.member.ack(at);
            out.push(Do::Acked(at));
        }
    }

    /// What the brain did not acknowledge, oldest first.
    pub fn owed(&self) -> impl Iterator<Item = ToHand<impl FnOnce() -> Delivery + '_>> + '_ {
        self.run.iter().flat_map(|run| {
            run.member.owed().map(move |entry| ToHand {
                at: (entry.body.author, entry.body.seq),
                starts: run.member.leads() || frame::rule(run.member.state().frame(), &entry.body.kind).is_some_and(|rule| rule.expects_answer),
                size: entry.envelope.body.len(),
                delivery: move || Delivery {
                    at: Some(EntryRef { author: entry.body.author, seq: entry.body.seq }),
                    body: Some(entry.body.clone()),
                    author: run.member.sealed().view.name(entry.body.author as usize).to_string(),
                },
            })
        })
    }

    /// One message of the work, from this instance's intelligence.
    pub fn send(&mut self, now: Time, wall_ms: u64, request: SendRequest, out: &mut Vec<Do>) -> Result<EntryRef, String> {
        let Some(run) = &mut self.run else { return Err("this instance is in no epoch".to_string()) };
        let to: Vec<usize> = request.to.iter().map(|member| *member as usize).collect();
        let mut outs = Vec::new();
        let sent = run.member.send(wall_ms, &request.kind, &to, request.re, request.payload, &mut outs);
        self.member_did(outs, now, wall_ms, out);
        sent
    }

    /// An act of the operator. The answer is a sentence for the operator,
    /// and the entry that was written when one was.
    pub fn control(&mut self, now: Time, wall_ms: u64, request: ControlRequest, out: &mut Vec<Do>) -> Result<(String, Option<EntryRef>), String> {
        let Some(control) = request.control else { return Err("nothing was asked".to_string()) };
        let in_epoch = IN_AN_EPOCH.to_string();
        let no_epoch = "this instance is in no epoch".to_string();
        let lost = self.lost_epoch().is_some();
        let mut member_outs = Vec::new();
        let mut lobby_outs = Vec::new();
        let done: Result<(String, Option<EntryRef>), String> = match (control, &mut self.run) {
            (Control::Open(_), None) => {
                self.lobby.open(now);
                Ok(("This instance takes an invitation for the next five minutes.".to_string(), None))
            }
            (Control::Form(form), None) => {
                let mut invite = Vec::new();
                for whom in &form.invite {
                    invite.push(match &whom.whom {
                        Some(invite_whom::Whom::Machine(id)) => Invite::Machine(KeyFp::from_slice(id).ok_or("a machine's id is 32 bytes")?),
                        Some(invite_whom::Whom::Address(reach)) if reach_ok(reach) => Invite::Address(reach.clone()),
                        // The service asks for a name before the form reaches the core.
                        Some(invite_whom::Whom::Local(name)) => return Err(format!("{name} is a name under .local: the service asks for it before an epoch is formed")),
                        _ => return Err("a machine is invited by its id or by an address and a port".to_string()),
                    });
                }
                let count = invite.len();
                let form = Form { name: form.name, goal: form.goal, bound: form.bound, frame: form.frame.unwrap_or_default(), invite };
                self.lobby.form(now, &self.beacons, form, &mut lobby_outs).map(|()| (format!("Calling {count} machine{}.", if count == 1 { "" } else { "s" }), None))
            }
            (Control::Confirm(confirm), None) => match KeyFp::from_slice(&confirm.peer) {
                Some(peer) => self.lobby.confirm(&peer, confirm.same, now, wall_ms, &mut lobby_outs).map(|()| {
                    (if confirm.same { "The code is confirmed here." } else { "The invitation is ended: the two pages showed two codes." }.to_string(), None)
                }),
                None => Err("a machine's id is 32 bytes".to_string()),
            },
            (Control::Note(note), None) => self.lobby.is_of(&note.charter_sha256).map(|()| {
                self.lobby.note(note.clearance.unwrap_or_default(), &mut lobby_outs);
                (String::new(), None)
            }),
            (Control::Answer(answer), None) => self
                .lobby
                .is_of(&answer.charter_sha256)
                .and_then(|()| self.lobby.answer(answer.accept, answer.clearance.unwrap_or_default(), &mut lobby_outs))
                .map(|()| (if answer.accept { "This instance accepted the charter." } else { "This instance declined." }.to_string(), None)),
            (Control::Start(_), None) => self.lobby.start(&mut lobby_outs).map(|()| ("The epoch began.".to_string(), None)),
            (Control::Withdraw(note), None) => self.lobby.void(wall_ms, &note, &mut lobby_outs).map(|()| ("What was being formed here is ended.".to_string(), None)),
            // The brain formed nothing after all (its turn that drafts the
            // frame was stopped, cut, or could not be run): why is the note of
            // what was last formed here, which the page and /swarm say.
            (Control::NotFormed(why), None) => {
                if self.lobby.phase() == LobbyPhase::Idle {
                    self.note = why;
                    Ok((String::new(), None))
                } else {
                    Err("an epoch is being formed here, or an invitation taken".to_string())
                }
            }
            (Control::Open(_) | Control::Form(_) | Control::Confirm(_) | Control::Note(_) | Control::Answer(_) | Control::Start(_) | Control::NotFormed(_) | Control::Withdraw(_), Some(_)) => Err(in_epoch),
            (Control::Void(note), Some(run)) => run.member.void(wall_ms, &note, &mut member_outs).map(|at| ("The epoch is ended for every member.".to_string(), Some(at))),
            (Control::Leave(reason), Some(run)) => {
                run.member.leave(wall_ms, &reason, &mut member_outs).map(|at| ("This instance leaves the epoch: its leader removes it.".to_string(), Some(at)))
            }
            (Control::Pause(paused), Some(run)) => run
                .member
                .pause(wall_ms, paused, &mut member_outs)
                .map(|at| (if paused { "The epoch's work pauses once a majority holds this." } else { "The epoch's work resumes once a majority holds this." }.to_string(), Some(at))),
            (Control::Promote(_), Some(run)) => run.member.promote(wall_ms, &mut member_outs).map(|at| ("This instance claims the lead on its operator's word.".to_string(), Some(at))),
            (Control::Expel(expel), Some(run)) => {
                let name = run.member.sealed().view.name(expel.member as usize).to_string();
                let view = run.member.state().current();
                let of_two = (0..run.fps.len()).filter(|member| view.is_member(*member)).count() == 2;
                run.member.expel(expel.member as usize, &expel.reason).map(|()| {
                    let said = if of_two {
                        format!("{name} is removed once a majority of the members holds the removal. In an epoch of two that is both: while {name} is away the epoch is not left but by a void.")
                    } else {
                        format!("{name} is removed once the removal is settled.")
                    };
                    (said, None)
                })
            }
            (Control::Declare(declare), Some(run)) => {
                let outcome = Outcome::try_from(declare.outcome).unwrap_or(Outcome::Unspecified);
                run.member.declare(wall_ms, outcome, &declare.note, &mut member_outs).map(|declared| match declared {
                    Declared::Written(at) => ("The epoch ends once a majority holds this.".to_string(), Some(at)),
                    Declared::Closing => (CLOSING.to_string(), None),
                })
            }
            (Control::Ratify(ratify), Some(run)) => run
                .member
                .ratify(wall_ms, ratify.proposal, ratify.frame.unwrap_or_default(), &mut member_outs)
                .map(|(at, version)| (format!("The frame's version {version} takes effect once a majority holds it."), Some(at))),
            (Control::Dismiss(_), Some(run)) => {
                // An epoch taken back is put away while its log is read
                // back, too: a machine that reaches nobody is freed so.
                let over = run.member.state().ended().is_some() || !run.member.state().current().is_member(run.member.me()) || run.member.is_recovering();
                if over {
                    for (link, _) in std::mem::take(&mut self.links) {
                        out.push(Do::LinkClose { link, reason: "the epoch was put away".to_string() });
                    }
                    self.put_away.insert(run.member.epoch().0.to_vec());
                    self.lobby.held_before(run.member.epoch().0.to_vec());
                    self.run = None;
                    self.reach_kept.clear();
                    self.forget_who_is_no_longer_ours();
                    out.push(Do::Closed);
                    out.push(Do::Trust);
                    Ok(("The epoch is put away.".to_string(), None))
                } else {
                    Err("the epoch has not ended: leave it, or void it".to_string())
                }
            }
            (Control::Dismiss(_), None) if self.not_taken_up.is_some() => {
                // The epoch held apart is put away: its id is among the
                // epochs put away already, and the store names it its
                // epoch no longer, so no start takes it up again.
                self.not_taken_up = None;
                out.push(Do::Closed);
                Ok(("The epoch this machine held apart is put away: no start takes it up again.".to_string(), None))
            }
            (Control::Dismiss(_), None) if lost => {
                self.let_go.clone_from(&self.named);
                Ok(("The epoch is let go: nothing of it is held here, and it is taken back from no member.".to_string(), None))
            }
            (Control::Void(_) | Control::Leave(_) | Control::Pause(_) | Control::Promote(_) | Control::Expel(_) | Control::Declare(_) | Control::Ratify(_) | Control::Dismiss(_), None) => Err(no_epoch),
        };
        self.lobby_did(lobby_outs, now, wall_ms, out);
        self.member_did(member_outs, now, wall_ms, out);
        self.tell(now, wall_ms, out);
        done
    }

    /// Entries of one member's log, with what became of each.
    pub fn read(&self, author: usize, from_seq: u64, to_seq: u64, max_bytes: usize) -> ReadReply {
        let Some(run) = &self.run else { return ReadReply::default() };
        let head = run.member.heads().get(author).copied().unwrap_or(0);
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        for seq in from_seq.max(1)..=to_seq.min(head) {
            let Some(entry) = run.member.entry(author, seq) else { break };
            bytes += entry.body.payload.len();
            if !entries.is_empty() && bytes > max_bytes.min(READ_BYTES) {
                break;
            }
            let (judged, refused) = match run.member.state().verdict(entry) {
                Verdict::InEffect => (true, String::new()),
                Verdict::Refused(why) => (true, why),
                Verdict::NeedsClaim(_) | Verdict::NeedsLeader { .. } => (false, String::new()),
            };
            entries.push(ReadEntry { body: Some(entry.body.clone()), judged, refused });
        }
        ReadReply { entries, head }
    }

    // ----- what the watchers are told

    fn phase(&self) -> Phase {
        match &self.run {
            None => match self.lobby.phase() {
                LobbyPhase::Idle => Phase::Idle,
                LobbyPhase::Forming => Phase::Forming,
                LobbyPhase::Invited => Phase::Invited,
            },
            Some(run) => {
                let state = run.member.state();
                let view = state.current();
                if state.ended().is_some() || !view.is_member(run.member.me()) {
                    Phase::Ended
                } else if view.paused {
                    Phase::Paused
                } else if self.brain.is_none_or(|report| report.paused) {
                    Phase::Suspended
                } else {
                    Phase::Running
                }
            }
        }
    }

    fn this(&self, now: Time) -> ThisMachine {
        let (role, member, held, promised) = match &self.run {
            Some(run) => {
                let leads = run.member.state().leader() == run.member.me();
                (if leads { Role::Leader } else { Role::Member }, run.member.me() as u32, run.member.is_held(), run.member.promised())
            }
            None => (Role::None, 0, false, 0),
        };
        // In an epoch the instance is called what its charter calls it:
        // the name it gave, or that name told apart from an equal one.
        let name = match &self.run {
            Some(run) => run.member.sealed().view.name(run.member.me()).to_string(),
            None => self.machine.instance.clone(),
        };
        ThisMachine {
            id: self.me.0.to_vec(),
            name,
            role: role as i32,
            member,
            open: self.lobby.is_open(now),
            held,
            promised,
            release: self.machine.release.clone(),
            link_port: u32::from(self.machine.link_port),
            lost_epoch: self.lost_epoch().map(<[u8]>::to_vec).unwrap_or_default(),
            judgment: self.lobby.judgment().map(Box::new),
            forming_since_ms: self.brain.map_or(0, |report| report.forming_since_ms),
            build: self.machine.build.clone(),
            not_taken_up: if self.run.is_none() { self.not_taken_up.clone().unwrap_or_default() } else { String::new() },
            store_fault: self.store_fault.clone().unwrap_or_default(),
        }
    }

    /// Why the service cannot store what it is handed now, or none once it
    /// can again. Its watchers are told, since an entry of this machine is
    /// sent once it is on the disk and waits until then.
    pub fn store_says(&mut self, fault: Option<String>, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        self.store_fault = fault;
        self.tell(now, wall_ms, out);
    }

    /// Whether a machine heard says another build than this machine's:
    /// it is named for no epoch formed here. A machine that does not know
    /// its own build marks none, and forms nothing (`builds::UNKNOWN`).
    fn other_build(&self, build: &str) -> bool {
        !self.machine.build.is_empty() && !builds::same_build(build, &self.machine.build)
    }

    fn epoch_info(&self) -> Option<EpochInfo> {
        let run = self.run.as_ref()?;
        let state = run.member.state();
        let view = state.current();
        let charter = &run.member.sealed().view.charter;
        Some(EpochInfo {
            id: charter.epoch_id.clone(),
            name: charter.name.clone(),
            goal: charter.goal.clone(),
            leader: state.leader() as u32,
            order: charter.order.clone(),
            term: state.term(),
            bound: charter.turn_bound,
            started_ms: charter.formed_wall_ms,
            ended_ms: run.ended_ms,
            end: state.ended().unwrap_or(Outcome::Unspecified) as i32,
            reason: run.reason.clone(),
            paused: view.paused,
            frame_version: view.frame,
            left: !view.is_member(run.member.me()),
            taken_back: run.taken_back.map(|from| TakenBack { from, whole: !run.member.is_recovering() }),
            ledger: run.member.keeps_ledger().then(|| {
                let (stand, heads) = match run.member.ledger_stand() {
                    Stand::Open => (LedgerStand::Open, Vec::new()),
                    Stand::Frozen(label) if ledger::pause_of(&label).is_some() => (LedgerStand::Paused, Vec::new()),
                    Stand::Frozen(_) => (LedgerStand::NotClosed, Vec::new()),
                    Stand::Sealed { heads, .. } => (LedgerStand::Sealed, heads.iter().map(ledger::Head::to_wire).collect()),
                };
                let (records, settled, digest) = run.ledger_counted.clone();
                LedgerInfo { stand: stand as i32, closing: run.member.is_closing(), refused: run.close_refused.clone(), heads, records, settled, digest }
            }),
        })
    }

    // ----- the epoch's ledger

    /// The epoch this machine holds, as its ledger's keeper needs it: the
    /// machines of its charter, who of them is a member now, and where
    /// each was reached. An epoch that is over and not put away is still
    /// held.
    pub fn ledger_epoch(&self) -> Option<LedgerEpoch> {
        let run = self.run.as_ref()?;
        let sealed = run.member.sealed();
        let machines = sealed
            .view
            .charter
            .members
            .iter()
            .enumerate()
            .map(|(machine, of)| LedgerMachine {
                name: of.instance.clone(),
                ca_certificate: of.ca_certificate.clone(),
                reach: run.fps.get(machine).and_then(|fp| self.reach.get(fp)).cloned().unwrap_or_default(),
            })
            .collect();
        Some(LedgerEpoch {
            id: run.member.epoch().0.to_vec(),
            me: run.member.me(),
            members: run.member.state().current().members,
            machines,
            sealed: sealed.clone(),
            formed_here: sealed.view.leader_of(1) == run.member.me(),
        })
    }

    /// A machine this one was paired with, as the ledger's keeper needs it
    /// to share a sealed ledger with it: named by its name, or by the first
    /// digits of its id (eight at least) where two are paired under one
    /// name. It is read where it was heard, or at `at`.
    pub fn paired(&self, named: &str, at: Option<Endpoint>) -> Result<LedgerMachine, String> {
        let by_id = named.len() >= 8 && named.bytes().all(|b| b.is_ascii_hexdigit());
        let found: Vec<(&KeyFp, &Known)> = self.lobby.paired().filter(|(fp, known)| known.name == named || (by_id && fp.hex().starts_with(&named.to_ascii_lowercase()))).collect();
        let (fp, known) = match found.as_slice() {
            [] => return Err(format!("this machine was paired with no machine named {named}")),
            [one] => *one,
            several => {
                let ids: Vec<String> = several.iter().map(|(fp, _)| fp.hex()[..8].to_string()).collect();
                return Err(format!("this machine was paired with {} machines named {named}: name one by its id ({})", several.len(), ids.join(", ")));
            }
        };
        let reach = match at {
            Some(at) => vec![at],
            None => self.reach.get(fp).cloned().unwrap_or_default(),
        };
        if reach.is_empty() {
            return Err(format!("{} is not heard on this machine's network: say where it is reached", known.name));
        }
        Ok(LedgerMachine { name: known.name.clone(), ca_certificate: known.ca_certificate.clone(), reach })
    }

    /// What this machine's service saw of the ledgers: its own database,
    /// and what each member's told it. Said before a tick.
    pub fn ledger_seen(&mut self, seen: ledger::Seen) {
        if let Some(run) = &mut self.run {
            run.member.ledger_seen(seen);
        }
    }

    /// How much this machine's ledger database holds of the epoch's
    /// ledger, as the service counted it: the epoch's line carries it, and
    /// the watchers are told when it moved.
    pub fn ledger_counted(&mut self, records: u64, settled: u64, digest: String, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        let Some(run) = &mut self.run else { return };
        run.ledger_counted = (records, settled, digest);
        self.tell(now, wall_ms, out);
    }

    /// A ledger database holds the epoch's seal: this machine's own, or a
    /// member's. The member takes the epoch's end from the seal's
    /// statement where nobody is left to tell it
    /// ([`Member::end_by_statement`]); the words it ended with and its
    /// time are the leader's, as the statement carries them.
    pub fn ledger_sealed(&mut self, statement: &LedgerStatement, now: Time, wall_ms: u64, out: &mut Vec<Do>) -> Result<bool, String> {
        self.end_by(statement, false, now, wall_ms, out)
    }

    fn end_by(&mut self, statement: &LedgerStatement, kept: bool, now: Time, wall_ms: u64, out: &mut Vec<Do>) -> Result<bool, String> {
        let Some(run) = &mut self.run else { return Ok(false) };
        let mut outs = Vec::new();
        let taken = run.member.end_by_statement(statement, kept, now, &mut outs)?;
        if taken && let Some(closed) = run.member.ended_by_statement() {
            run.reason = end_words(&closed.note);
            run.ended_ms = closed.wall_ms;
            out.push(Do::KeepEnd(statement.clone()));
        }
        self.member_did(outs, now, wall_ms, out);
        self.tell(now, wall_ms, out);
        Ok(taken)
    }

    /// This member's word that a stream of the epoch's ledger is its own;
    /// `None` in no epoch, and before this start wrote its key.
    pub fn ledger_binding(&self, origin: &[u8; ledger::NAME_LEN]) -> Option<LedgerBinding> {
        self.run.as_ref().and_then(|run| run.member.ledger_binding(origin))
    }

    /// The charter that is before this instance: the one proposed while an
    /// epoch is formed, the epoch's own in one.
    fn charter(&self) -> Vec<u8> {
        match &self.run {
            Some(run) => run.member.sealed().view.bytes.clone(),
            None => self.lobby.charter().map(|view| view.bytes.clone()).unwrap_or_default(),
        }
    }

    /// What this instance's operator may do now, in the words of its
    /// commands.
    fn can(&self) -> Vec<String> {
        let mut can: Vec<&str> = Vec::new();
        match &self.run {
            None => {
                let asks_code = self.lobby.rows().iter().any(|row| row.asks_code);
                let before = self.lobby.charter().is_some() && !self.lobby.answered();
                match self.lobby.phase() {
                    LobbyPhase::Idle => {
                        can.extend(["form", "open"]);
                        if self.lost_epoch().is_some() {
                            can.push("dismiss");
                        }
                    }
                    LobbyPhase::Forming => {
                        can.push("void");
                        if self.lobby.startable() {
                            can.push("start");
                        }
                    }
                    // Its acceptance is taken back until the epoch begins.
                    LobbyPhase::Invited => can.push("decline"),
                }
                if before {
                    can.push("accept");
                }
                if asks_code {
                    can.push("code");
                }
            }
            Some(run) => {
                let state = run.member.state();
                let view = state.current();
                if state.ended().is_some() || !view.is_member(run.member.me()) || run.member.is_recovering() {
                    can.push("dismiss");
                } else if run.member.leads() {
                    can.push("void");
                    if !run.member.is_held() {
                        can.extend([if view.paused { "resume" } else { "pause" }, "expel"]);
                    }
                } else {
                    can.extend(["leave", "promote", "void"]);
                    // A member's operator holds its own instance's swarm
                    // turns, and gives them back: the brain says which
                    // it is, and without a brain neither is offered.
                    if let Some(report) = &self.brain {
                        can.push(if report.paused { "resume" } else { "pause" });
                    }
                }
            }
        }
        can.into_iter().map(str::to_string).collect()
    }

    fn rows(&self, now: Time, wall_ms: u64) -> Vec<MemberRow> {
        let Some(run) = &self.run else { return Vec::new() };
        let member = &run.member;
        let sealed = member.sealed();
        let state = member.state();
        let view = state.current();
        (0..sealed.view.len())
            .map(|index| {
                let own = index == member.me();
                let pulse = member.pulse_of(index);
                let link = if !sealed.is_member(index) || !view.is_member(index) {
                    MemberLink::Out
                } else if own {
                    MemberLink::Own
                } else if member.hears(index, now) {
                    MemberLink::Up
                } else {
                    MemberLink::Lost
                };
                let (brain, paused, turns_hour, gone) = if own {
                    let report = member.brain();
                    (report.map_or(BrainState::Away, |report| report.state), report.is_some_and(|report| report.paused), report.map_or(0, |report| report.turns_this_hour), member.promised())
                } else {
                    match pulse.filter(|_| link == MemberLink::Up) {
                        Some(pulse) => (BrainState::try_from(pulse.brain).unwrap_or(BrainState::Away), pulse.paused, pulse.turns_this_hour, pulse.gone),
                        None => (BrainState::Away, false, 0, 0),
                    }
                };
                let seen_ms = if own { wall_ms } else { member.heard_at(index).map_or(0, |at| wall_ms.saturating_sub(now.since(at))) };
                // Its clock in whole minutes, against what the watchers
                // were told last, and of a member that is heard alone.
                let told = self.told.rows.get(index).map_or(0, |row| row.clock_ahead_min);
                let clock_ahead_min = match (link, member.clock_ahead_ms(index)) {
                    (MemberLink::Up, Some(ahead)) => clock_minutes(ahead, told),
                    _ => 0,
                };
                MemberRow {
                    member: index as u32,
                    id: sealed.view.fps[index].0.to_vec(),
                    name: sealed.view.name(index).to_string(),
                    leads: state.leader() == index,
                    link: link as i32,
                    brain: brain as i32,
                    paused,
                    turns_hour,
                    seen_ms,
                    says_gone: link != MemberLink::Out && gone >= state.term(),
                    forked: member.is_forked(index),
                    clearance: sealed.answers.get(index).and_then(Option::as_ref).map(|answer| answer.clearance.clone()),
                    clock_ahead_min,
                    dates_refused: run.dates.contains(&index),
                    // How far it holds each member's log: a message is
                    // delivered to it, and a version of the frame held,
                    // once its head of the author's log is past the entry.
                    heads: if own { member.heads().to_vec() } else { pulse.map(|pulse| pulse.heads.clone()).unwrap_or_default() },
                }
            })
            .collect()
    }

    /// Tells the watchers what changed since they were last told: the
    /// epoch's line and this instance's, what the operator may do, and
    /// each member's row (when it was last seen alone is no change).
    fn tell(&mut self, now: Time, wall_ms: u64, out: &mut Vec<Do>) {
        let epoch = EpochChange { phase: self.phase() as i32, this: Some(self.this(now)), epoch: self.epoch_info(), charter: self.charter(), note: self.note.clone() };
        if self.told.epoch.as_ref() != Some(&epoch) {
            // Another epoch, or none: a watcher's fold drops the frame it
            // held, so the frame is told again after this line.
            let was = self.told.epoch.as_ref().and_then(|told| told.epoch.as_ref()).map(|info| &info.id);
            if was != epoch.epoch.as_ref().map(|info| &info.id) {
                self.told.frame = None;
            }
            self.told.epoch = Some(epoch.clone());
            self.watch(wall_ms, Change::Epoch(epoch), out);
        }
        // The epoch's frame from its start: the charter's until the leader
        // ratifies another version (the event tells that one as it comes).
        if let Some(frame) = self.run.as_ref().map(|run| run.member.state().frame().clone())
            && self.told.frame.as_ref() != Some(&frame)
        {
            self.told.frame = Some(frame.clone());
            self.watch(wall_ms, Change::Frame(frame), out);
        }
        let can = self.can();
        if self.told.can != can {
            self.told.can.clone_from(&can);
            self.watch(wall_ms, Change::Can(CanList { can }), out);
        }
        let rows = self.rows(now, wall_ms);
        let same = |a: &MemberRow, b: &MemberRow| MemberRow { seen_ms: 0, ..a.clone() } == MemberRow { seen_ms: 0, ..b.clone() };
        for (index, row) in rows.iter().enumerate() {
            if !self.told.rows.get(index).is_some_and(|told| same(told, row)) {
                self.watch(wall_ms, Change::Member(row.clone()), out);
            }
        }
        self.told.rows = rows;
        // Where the members are reached, for the next start.
        if let Some(run) = &self.run {
            let kept: Vec<PeerEndpoints> = run
                .fps
                .iter()
                .enumerate()
                .filter_map(|(index, fp)| self.reach.get(fp).filter(|places| !places.is_empty()).map(|places| PeerEndpoints { member: index as u32, endpoints: places.clone() }))
                .collect();
            if kept != self.reach_kept {
                self.reach_kept.clone_from(&kept);
                out.push(Do::Reach(kept));
            }
        }
    }

    /// The whole state, as a watcher that connects is told it.
    pub fn snapshot(&self, now: Time, wall_ms: u64) -> Snapshot {
        let peers = self
            .beacons
            .found()
            .map(|found| FoundPeer {
                id: found.fp.0.to_vec(),
                name: found.name.clone(),
                reach: Some(found.reach.clone()),
                release: found.release.clone(),
                open: found.open,
                busy: found.busy,
                known: self.lobby.knows_as(&found.fp, &found.name),
                known_as: self.lobby.known_as_another(&found.fp, &found.name).unwrap_or_default().to_string(),
                seen_ms: wall_ms.saturating_sub(now.since(found.seen)),
                build: found.build.clone(),
                other_build: self.other_build(&found.build),
            })
            .collect();
        let (frame, wire, wire_dropped) = match &self.run {
            Some(run) => (Some(run.member.state().frame().clone()), run.wire.iter().cloned().collect(), run.wire_dropped),
            None => (None, Vec::new(), 0),
        };
        Snapshot {
            seq: self.seq,
            now_ms: wall_ms,
            phase: self.phase() as i32,
            this: Some(self.this(now)),
            peers,
            epoch: self.epoch_info(),
            members: self.rows(now, wall_ms),
            invitations: if self.run.is_none() { self.lobby.rows().iter().map(row_of).collect() } else { Vec::new() },
            charter: self.charter(),
            frame,
            wire,
            wire_dropped,
            can: self.can(),
            note: self.note.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::fake::{self, FakeLeaf, FakeTrust};
    use crate::proto::{AnswerCharter, Clearance, ExpelMember, FormEpoch, InviteWhom, NoteOnCharter, Verdict as SoulVerdict};
    use crate::sim::Rng;

    const NAMES: [&str; 4] = ["Embra", "Aspen", "Cerulean", "Dorado"];
    const WALL0: u64 = 1_784_505_600_000;

    fn reach_of(machine: usize) -> Endpoint {
        Endpoint { ip: vec![192, 0, 2, 110 + machine as u8], scope: 0, port: 3347 }
    }

    /// A machine's link-local address, as a card of the receiving machine
    /// heard it: `fe80::200:5eff:fe00:53xx`, with the card's index.
    fn link_local(machine: usize, card: u32) -> Endpoint {
        let mut ip = vec![0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x02, 0x00, 0x5e, 0xff, 0xfe, 0x00, 0x53];
        ip.push(machine as u8);
        Endpoint { ip, scope: card, port: 3347 }
    }

    /// What a machine's store holds, as the node's own outputs wrote it.
    #[derive(Default, Clone)]
    struct Disk {
        sealed: Option<SealedCharter>,
        logs: Vec<Vec<Envelope>>,
        acked: Vec<EntryRef>,
        reach: Vec<PeerEndpoints>,
        settled: Option<(u64, u64)>,
        pending: Option<Pending>,
        taking_back: Option<u32>,
        put_away: Vec<Vec<u8>>,
        end: Option<LedgerStatement>,
    }

    impl Disk {
        /// What the store leaves where it is as an epoch begins and as one
        /// is put away.
        fn outlasts_an_epoch(&mut self) -> (Vec<Vec<u8>>, Option<Pending>) {
            (std::mem::take(&mut self.put_away), self.pending.take())
        }
    }

    thread_local! {
        /// Whether the machines of the towns this test makes keep a ledger
        /// database beside their services.
        static LEDGERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// While it lives, the towns this test makes are of machines that keep
    /// a ledger.
    struct WithLedgers;

    impl WithLedgers {
        fn on() -> Self {
            LEDGERS.with(|ledgers| ledgers.set(true));
            Self
        }
    }

    impl Drop for WithLedgers {
        fn drop(&mut self) {
            LEDGERS.with(|ledgers| ledgers.set(false));
        }
    }

    /// A machine's ledger database, as far as its node is told of it: the
    /// label it is frozen under and the heads of the seal asked of it. It
    /// holds no record.
    #[derive(Clone, Debug, Default, PartialEq)]
    struct LedgerDb {
        frozen: Option<String>,
        seal: Option<Vec<ledger::Head>>,
        /// It answers its service and the other databases.
        answers: bool,
        /// It does what its service tells it; a call to one that does not
        /// fails.
        obeys: bool,
        told: Vec<Stand>,
    }

    /// Machines with their nodes on a network that carries everything at
    /// once and in order.
    struct Town {
        nodes: Vec<Option<Node>>,
        /// Whose identity (name, CA, certificate) each slot runs: its own,
        /// or another machine's, as a copy of that machine does.
        identities: Vec<usize>,
        disks: Vec<Disk>,
        starts: Vec<u64>,
        watched: Vec<Vec<WatchEvent>>,
        delivered: Vec<Vec<Delivery>>,
        links: BTreeMap<LinkId, (usize, usize, bool)>,
        next_link: LinkId,
        now: u64,
        trust_told: Vec<u32>,
        /// How far each machine's wall clock is from the Town's.
        skews: Vec<i64>,
        /// The calls on the candidates' protocol that reached a machine:
        /// from, to, when.
        candidate_calls: Vec<(usize, usize, u64)>,
        /// `(a, b)`: nothing `a` sends on the bus reaches `b`, and neither
        /// reaches the other on a link.
        deaf: Vec<(usize, usize)>,
        /// Sealed charters sent on a link: from, to, when.
        charters_sent: Vec<(usize, usize, u64)>,
        /// Calls on the candidates' protocol are held here while set, and
        /// made by [`Town::release_calls`].
        hold_calls: bool,
        held_calls: Vec<(usize, Do)>,
        /// `(from, to)`: the places `to` hears `from`'s datagrams at, each
        /// datagram once from each, in turn first: a machine on both
        /// families, or with two cards. Without an entry, `reach_of(from)`.
        heard_at: BTreeMap<(usize, usize), Vec<Endpoint>>,
        /// The datagrams each machine sent.
        sent: Vec<usize>,
        /// Where the members are, as each machine told another on a link:
        /// from, to, what.
        peers_told: Vec<(usize, usize, Peers)>,
        /// Each machine's ledger database, where the test's machines keep
        /// one ([`LEDGERS`]).
        ledgers: Vec<LedgerDb>,
    }

    impl Town {
        fn node_of(machine: usize, identity: usize, start: u64, disk: &Disk) -> (Node, Vec<Do>) {
            let me = Machine { instance: NAMES[identity].to_string(), ca_certificate: fake::ca(NAMES[identity]), soul_sha256: vec![identity as u8 + 7; 32], release: "0.33.0".to_string(), build: crate::builds::TEST_BUILD.to_string(), link_port: 3347 };
            let mut stream = machine as u64 * 1_000 + start * 10;
            let parts = Parts {
                trust: Arc::new(FakeTrust),
                leaf: Arc::new(FakeLeaf(fake::leaf(NAMES[identity], start))),
                entropy: Box::new(move || {
                    stream += 1;
                    Box::new(Rng(stream))
                }),
                ledger: LEDGERS.with(std::cell::Cell::get),
            };
            let mut seed = [0u8; 32];
            seed[0] = machine as u8 + 1;
            seed[1] = start as u8;
            let stored = Stored {
                sealed: disk.sealed.clone(),
                logs: disk.logs.clone(),
                acked: disk.acked.clone(),
                reach: disk.reach.clone(),
                settled: disk.settled,
                pending: disk.pending.clone(),
                taking_back: disk.taking_back,
                put_away: disk.put_away.clone(),
                end: disk.end.clone(),
            };
            Node::new(me, StartId(machine as u64 * 1_000 + start), seed, parts, stored, Time(0), WALL0).unwrap()
        }

        fn new(machines: usize) -> Self {
            let mut town = Self {
                nodes: (0..machines).map(|_| None).collect(),
                identities: (0..machines).collect(),
                disks: vec![Disk::default(); machines],
                starts: vec![0; machines],
                watched: vec![Vec::new(); machines],
                delivered: vec![Vec::new(); machines],
                links: BTreeMap::new(),
                next_link: 1,
                now: 0,
                trust_told: vec![0; machines],
                skews: vec![0; machines],
                candidate_calls: Vec::new(),
                deaf: Vec::new(),
                charters_sent: Vec::new(),
                hold_calls: false,
                held_calls: Vec::new(),
                heard_at: BTreeMap::new(),
                sent: vec![0; machines],
                peers_told: Vec::new(),
                ledgers: vec![LedgerDb { answers: true, obeys: true, ..LedgerDb::default() }; machines],
            };
            for machine in 0..machines {
                town.start(machine);
            }
            town
        }

        /// What a machine's service sees of the ledgers: its own database,
        /// and every other machine's that answers.
        fn ledgers_seen(&self, machine: usize) -> ledger::Seen {
            let own = &self.ledgers[machine];
            ledger::Seen {
                own: own.answers.then(|| ledger::Own { frozen: own.frozen.clone(), heads: Vec::new(), seal: own.seal.clone(), unsure: false }),
                members: (0..self.ledgers.len())
                    .map(|other| {
                        let theirs = &self.ledgers[other];
                        (other != machine && theirs.answers).then(|| ledger::Told { frozen: theirs.frozen.clone(), heads: Vec::new() })
                    })
                    .collect(),
            }
        }

        fn start(&mut self, machine: usize) {
            self.starts[machine] += 1;
            let (mut node, outs) = Self::node_of(machine, self.identities[machine], self.starts[machine], &self.disks[machine]);
            let mut more = Vec::new();
            node.brain(Some(BrainReport { state: BrainState::Idle, paused: false, turns_this_hour: 0, forming_since_ms: 0 }), Time(self.now), self.wall(), &mut more);
            self.nodes[machine] = Some(node);
            self.act(machine, outs);
            self.act(machine, more);
        }

        fn stop(&mut self, machine: usize) {
            self.nodes[machine] = None;
            let gone: Vec<LinkId> = self.links.iter().filter(|(_, ends)| ends.0 == machine || ends.1 == machine).map(|(link, _)| *link).collect();
            for link in gone {
                self.drop_link(link);
            }
        }

        fn wall(&self) -> u64 {
            WALL0 + self.now
        }

        fn node(&self, machine: usize) -> &Node {
            self.nodes[machine].as_ref().expect("the service runs")
        }

        fn drop_link(&mut self, link: LinkId) {
            if let Some((a, b, _)) = self.links.remove(&link) {
                for end in [a, b] {
                    let (now, wall) = (Time(self.now), self.wall());
                    let mut outs = Vec::new();
                    if let Some(node) = self.nodes[end].as_mut() {
                        node.link_down(now, wall, link, &mut outs);
                    }
                    self.act(end, outs);
                }
            }
        }

        fn machine_at(&self, reach: &[Endpoint]) -> Option<usize> {
            (0..self.nodes.len()).find(|machine| reach.contains(&reach_of(*machine)))
        }

        /// What the machines ask for is done in the order it was asked: a
        /// link carries its frames in the order they were sent. Done newest
        /// first, a frame overtook an earlier one of its own link (a
        /// charter's proposal the verdict of the pairing it follows, between
        /// machines paired before), which no stream does.
        fn act(&mut self, machine: usize, outs: Vec<Do>) {
            let mut todo: std::collections::VecDeque<(usize, Do)> = outs.into_iter().map(|out| (machine, out)).collect();
            while let Some((machine, done)) = todo.pop_front() {
                let (now, wall) = (Time(self.now), self.wall());
                let mut made = Vec::new();
                let mut at = machine;
                match done {
                    Do::Datagram(bytes) => {
                        self.sent[machine] += 1;
                        for to in (0..self.nodes.len()).filter(|to| *to != machine && !self.deaf.contains(&(machine, *to))) {
                            let mut places = self.heard_at.get(&(machine, to)).cloned().unwrap_or_else(|| vec![reach_of(machine)]);
                            let turn = self.sent[machine] % places.len().max(1);
                            places.rotate_left(turn);
                            let mut outs = Vec::new();
                            if let Some(node) = self.nodes[to].as_mut() {
                                for place in &places {
                                    node.datagram(now, wall, place, &bytes, &mut outs);
                                }
                            }
                            todo.extend(outs.into_iter().map(|out| (to, out)));
                        }
                    }
                    Do::Dial { to: DialTo::Candidate(token), reach } if self.hold_calls => {
                        self.held_calls.push((machine, Do::Dial { to: DialTo::Candidate(token), reach }));
                    }
                    Do::Dial { to, reach } => {
                        let deaf = self.deaf.clone();
                        let target = self.machine_at(&reach).filter(|target| self.nodes[*target].is_some() && !deaf.contains(&(machine, *target)) && !deaf.contains(&(*target, machine)));
                        let linked = |a: usize, b: usize| self.links.values().any(|ends| ((ends.0, ends.1) == (a, b) || (ends.0, ends.1) == (b, a)) && ends.2);
                        match (to, target) {
                            (DialTo::Member(member), _) => {
                                // The places in their order. The other end takes a member's link only when it
                                // is that member and holds the dialler's key; any other refuses in the handshake.
                                let mut answered = None;
                                let mut made = false;
                                for place in &reach {
                                    let reachable = |slot: usize| self.nodes[slot].is_some() && !deaf.contains(&(machine, slot)) && !deaf.contains(&(slot, machine));
                                    let Some(target) = (0..self.nodes.len()).find(|slot| reach_of(*slot) == *place && reachable(*slot)) else { continue };
                                    if linked(machine, target) {
                                        made = true;
                                        break;
                                    }
                                    let me = self.identities[machine];
                                    let admits = self.identities[target] == member && self.node(target).pins().iter().any(|(pinned, _)| *pinned == me);
                                    if !admits {
                                        answered.get_or_insert(place.clone());
                                        continue;
                                    }
                                    let link = self.next_link;
                                    self.next_link += 1;
                                    self.links.insert(link, (machine, target, true));
                                    for (end, peer) in [(machine, target), (target, machine)] {
                                        let mut outs = Vec::new();
                                        let index = self.identities[peer];
                                        self.nodes[end].as_mut().unwrap().member_link_up(now, wall, link, index, &reach_of(peer), &mut outs);
                                        todo.extend(outs.into_iter().map(|out| (end, out)));
                                    }
                                    made = true;
                                    break;
                                }
                                if !made && let Some(node) = self.nodes[machine].as_mut() {
                                    node.dial_failed(to, answered, false);
                                }
                            }
                            (DialTo::Candidate(token), Some(target)) => {
                                self.candidate_calls.push((machine, target, self.now));
                                let link = self.next_link;
                                self.next_link += 1;
                                self.links.insert(link, (machine, target, false));
                                let identities = self.identities.clone();
                                let shown = |of: usize, start: u64| Shown { leaf: fake::leaf(NAMES[identities[of]], start), ca_certificate: fake::ca(NAMES[identities[of]]), exporter: vec![link as u8; 32], from: reach_of(of) };
                                for (end, peer, dialled) in [(machine, target, Some(token)), (target, machine, None)] {
                                    let mut outs = Vec::new();
                                    let shown = shown(peer, self.starts[peer]);
                                    self.nodes[end].as_mut().unwrap().candidate_link_up(now, wall, link, shown, dialled, &mut outs);
                                    todo.extend(outs.into_iter().map(|out| (end, out)));
                                }
                            }
                            (to, _) => {
                                if let Some(node) = self.nodes[machine].as_mut() {
                                    node.dial_failed(to, None, false);
                                }
                            }
                        }
                    }
                    Do::LinkSend { link, frame } => {
                        if let Some((a, b, _)) = self.links.get(&link).copied() {
                            at = if a == machine { b } else { a };
                            if matches!(frame.frame, Some(link_frame::Frame::SealedCharter(_))) {
                                self.charters_sent.push((machine, at, self.now));
                            }
                            if let Some(link_frame::Frame::Peers(peers)) = &frame.frame {
                                self.peers_told.push((machine, at, peers.clone()));
                            }
                            if let Some(node) = self.nodes[at].as_mut() {
                                node.link_frame(now, wall, link, frame, &mut made);
                            }
                        }
                    }
                    Do::LinkClose { link, .. } => self.drop_link(link),
                    Do::Persist { author, seq, envelope } => {
                        let disk = &mut self.disks[machine];
                        if disk.logs.len() <= author {
                            disk.logs.resize(author + 1, Vec::new());
                        }
                        assert_eq!(disk.logs[author].len() as u64 + 1, seq, "a log is stored in its order");
                        disk.logs[author].push(envelope);
                        if let Some(node) = self.nodes[machine].as_mut() {
                            node.persisted(now, wall, author, seq, &mut made);
                        }
                    }
                    Do::Seal(sealed) => {
                        let members = Sealed::read(&sealed, &FakeTrust).unwrap().view.len();
                        let (put_away, pending) = self.disks[machine].outlasts_an_epoch();
                        self.disks[machine] = Disk { sealed: Some(sealed), logs: vec![Vec::new(); members], put_away, pending, ..Disk::default() };
                    }
                    Do::SealAgain { sealed, from } => {
                        let members = Sealed::read(&sealed, &FakeTrust).unwrap().view.len();
                        let (put_away, pending) = self.disks[machine].outlasts_an_epoch();
                        self.disks[machine] = Disk { sealed: Some(sealed), logs: vec![Vec::new(); members], taking_back: Some(from), put_away, pending, ..Disk::default() };
                    }
                    Do::Whole => self.disks[machine].taking_back = None,
                    Do::Keep(pending) => self.disks[machine].pending = pending,
                    Do::Acked(at) => self.disks[machine].acked.push(at),
                    Do::Reach(reach) => self.disks[machine].reach = reach,
                    Do::Settled { term, mark } => self.disks[machine].settled = Some((term, mark)),
                    Do::Closed => {
                        // The directory stays, as the record: an epoch put away.
                        let (mut put_away, pending) = self.disks[machine].outlasts_an_epoch();
                        if let Some(sealed) = &self.disks[machine].sealed {
                            put_away.push(Sealed::read(sealed, &FakeTrust).unwrap().view.epoch.0.to_vec());
                        }
                        self.disks[machine] = Disk { put_away, pending, ..Disk::default() };
                    }
                    Do::Deliver(delivery) => self.delivered[machine].push(delivery),
                    Do::Withdrawn(_) => {}
                    Do::KeepEnd(statement) => self.disks[machine].end = Some(statement),
                    Do::Ledger(stand) => {
                        let db = &mut self.ledgers[machine];
                        db.told.push(stand.clone());
                        if db.answers && db.obeys {
                            match stand {
                                Stand::Open => db.frozen = None,
                                Stand::Frozen(label) => db.frozen = Some(label),
                                Stand::Sealed { heads, .. } => db.seal = Some(heads),
                            }
                        }
                    }
                    Do::Watch(event) => self.watched[machine].push(*event),
                    Do::Trust => self.trust_told[machine] += 1,
                }
                todo.extend(made.into_iter().map(|out| (at, out)));
            }
        }

        fn run(&mut self, ms: u64) {
            for _ in 0..ms / 100 {
                self.now += 100;
                for machine in 0..self.nodes.len() {
                    let (now, wall) = (Time(self.now), self.wall().saturating_add_signed(self.skews[machine]));
                    let mut outs = Vec::new();
                    let seen = self.ledgers_seen(machine);
                    if let Some(node) = self.nodes[machine].as_mut() {
                        node.ledger_seen(seen);
                        node.tick(now, wall, &mut outs);
                    }
                    self.act(machine, outs);
                }
            }
        }

        fn control(&mut self, machine: usize, control: Control) -> Result<(String, Option<EntryRef>), String> {
            let (now, wall) = (Time(self.now), self.wall());
            let mut outs = Vec::new();
            let done = self.nodes[machine].as_mut().unwrap().control(now, wall, ControlRequest { control: Some(control) }, &mut outs);
            self.act(machine, outs);
            done
        }

        /// The SHA-256 of the charter before the machine.
        fn before(&self, machine: usize) -> Vec<u8> {
            self.node(machine).lobby.charter().map(|view| view.sha256.to_vec()).unwrap_or_default()
        }

        /// Its answer to that charter.
        fn answer(&mut self, machine: usize, accept: bool, clearance: Clearance) -> Result<(String, Option<EntryRef>), String> {
            let charter_sha256 = self.before(machine);
            self.control(machine, Control::Answer(AnswerCharter { accept, clearance: Some(clearance), charter_sha256 }))
        }

        /// What its soul made of it, while its operator decides.
        fn note(&mut self, machine: usize, clearance: Clearance) -> Result<(String, Option<EntryRef>), String> {
            let charter_sha256 = self.before(machine);
            self.control(machine, Control::Note(NoteOnCharter { clearance: Some(clearance), charter_sha256 }))
        }

        fn send(&mut self, machine: usize, kind: &str, to: &[usize], payload: &[u8]) -> Result<EntryRef, String> {
            let (now, wall) = (Time(self.now), self.wall());
            let mut outs = Vec::new();
            let request = SendRequest { kind: kind.to_string(), to: to.iter().map(|member| *member as u32).collect(), re: None, payload: payload.to_vec() };
            let done = self.nodes[machine].as_mut().unwrap().send(now, wall, request, &mut outs);
            self.act(machine, outs);
            done
        }

        fn snapshot(&self, machine: usize) -> Snapshot {
            self.node(machine).snapshot(Time(self.now), self.wall())
        }

        fn phase(&self, machine: usize) -> Phase {
            Phase::try_from(self.snapshot(machine).phase).unwrap()
        }

        /// The machine's swarm directory is lost, every file of it, and its
        /// service starts again.
        fn lose(&mut self, machine: usize) {
            self.stop(machine);
            self.disks[machine] = Disk::default();
            self.start(machine);
        }

        /// Makes the calls that were held.
        fn release_calls(&mut self) {
            self.hold_calls = false;
            for (machine, call) in std::mem::take(&mut self.held_calls) {
                self.act(machine, vec![call]);
            }
        }

        /// The slot runs as a copy of machine `of`: its name, its CA and its
        /// certificate, on a disk of its own that holds nothing.
        fn make_copy(&mut self, slot: usize, of: usize) {
            self.stop(slot);
            self.identities[slot] = of;
            self.disks[slot] = Disk::default();
            self.start(slot);
        }

        /// The machine's brain names the epoch its open session goes on in.
        fn name_epoch(&mut self, machine: usize, epoch_open: &[u8]) {
            let (now, wall) = (Time(self.now), self.wall());
            let mut outs = Vec::new();
            self.nodes[machine].as_mut().unwrap().brain_names(epoch_open, now, wall, &mut outs);
            self.act(machine, outs);
        }

        /// The first six bytes of the id of the epoch `machine` is in.
        fn epoch_open(&self, machine: usize) -> Vec<u8> {
            self.node(machine).member().map(|member| member.epoch().0[..6].to_vec()).expect("in an epoch")
        }

        /// `from` calls `to` on the candidates' protocol and hands it a
        /// sealed charter: its own epoch's, or `sealed`.
        fn hand(&mut self, from: usize, to: usize, sealed: Option<SealedCharter>) {
            let sealed = sealed.unwrap_or_else(|| self.node(from).run.as_ref().expect("in an epoch").sealed.clone());
            let (now, wall) = (Time(self.now), self.wall());
            let link = self.next_link;
            self.next_link += 1;
            self.links.insert(link, (from, to, false));
            let identity = NAMES[self.identities[from]];
            let shown = Shown { leaf: fake::leaf(identity, self.starts[from]), ca_certificate: fake::ca(identity), exporter: vec![link as u8; 32], from: reach_of(from) };
            let mut outs = Vec::new();
            self.nodes[to].as_mut().unwrap().candidate_link_up(now, wall, link, shown, None, &mut outs);
            self.nodes[to].as_mut().unwrap().link_frame(now, wall, link, frame_of(link_frame::Frame::SealedCharter(sealed)), &mut outs);
            self.act(to, outs);
        }

        /// The first machine forms an epoch with the others: they open,
        /// the codes are confirmed, every soul allows, the epoch starts.
        fn formed(machines: usize) -> Self {
            Self::formed_among(machines, machines)
        }

        /// The first machine forms an epoch with the next `members - 1`;
        /// the machines after them are in none.
        fn formed_among(machines: usize, members: usize) -> Self {
            Self::formed_with(machines, members, None)
        }

        /// `formed_among`, the leader's intelligence having drafted `frame`.
        fn formed_with(machines: usize, members: usize, frame: Option<crate::proto::Frame>) -> Self {
            let mut town = Self::new(machines);
            town.run(BEACON_EVERY_MS);
            for machine in 1..members {
                town.control(machine, Control::Open(true)).unwrap();
            }
            let invite = (1..members).map(|machine| InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(machine).me().0.to_vec())) }).collect();
            let form = FormEpoch { name: "atlas".into(), goal: "Map the three archives and say where they disagree.".into(), bound: 12, frame, invite };
            let calling = if members == 2 { "Calling 1 machine.".to_string() } else { format!("Calling {} machines.", members - 1) };
            assert_eq!(town.control(0, Control::Form(form)).unwrap().0, calling);
            for machine in 1..members {
                let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(machine).me().0.to_vec());
                town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
                town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
            }
            let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
            for machine in 0..members {
                town.answer(machine, true, allow.clone()).unwrap();
            }
            assert_eq!(town.control(0, Control::Start(true)).unwrap().0, "The epoch began.");
            town
        }
    }

    /// An invitation that is declined while the machine that sent it is away
    /// is declined still when that machine calls again, whatever came
    /// between: an epoch with another machine, a start of the service in it,
    /// and its end. What was kept went as the epoch began: the machine that
    /// came back was taken as one that invites anew, and both stood at a
    /// pairing nobody went on with until its time ran out.
    #[test]
    fn a_decline_outlasts_an_epoch_that_begins_after_it() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        let forms = |town: &mut Town, leader: usize, name: &str| {
            town.control(1, Control::Open(true)).unwrap();
            let (at_leader, at_invited) = (town.node(leader).me().0.to_vec(), town.node(1).me().0.to_vec());
            let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(at_invited.clone())) }];
            town.control(leader, Control::Form(FormEpoch { name: name.into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
            town.control(leader, Control::Confirm(crate::proto::ConfirmCode { peer: at_invited, same: true })).unwrap();
            town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: at_leader, same: true })).unwrap();
            town.answer(leader, true, allow.clone()).unwrap();
        };
        forms(&mut town, 2, "borealis");
        town.stop(2);
        town.control(1, Control::Withdraw("Not this week.".into())).unwrap();
        forms(&mut town, 0, "atlas");
        town.answer(1, true, allow.clone()).unwrap();
        town.control(0, Control::Start(true)).unwrap();
        town.run(1_000);
        town.stop(1);
        town.start(1);
        assert_eq!(town.phase(1), Phase::Running);
        town.control(0, Control::Void("enough".into())).unwrap();
        town.run(5_000);
        town.control(1, Control::Dismiss(true)).unwrap();
        town.start(2);
        town.run(20_000);
        let row = town.node(2).lobby.rows().remove(0);
        assert_eq!(row.standing, Standing::Declined, "{row:?}");
        assert!(row.clearance.unwrap().rationale.contains("Not this week."));
        assert_eq!(town.phase(1), Phase::Idle);
    }

    /// The forming instance's watchers see its own soul's judgment of the
    /// charter: none before the first is in, the note while its operator
    /// decides (a judgment that could not be had among them), then the one
    /// its acceptance carries. An invited instance shows none as its own:
    /// its judgment is on the row of the machine that invites it.
    #[test]
    fn the_forming_instances_own_judgment_is_shown_to_its_watchers() {
        let mut town = Town::new(2);
        town.run(BEACON_EVERY_MS);
        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
        town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        let own = |town: &Town, machine: usize| town.snapshot(machine).this.unwrap().judgment.map(|judgment| *judgment);
        assert_eq!(own(&town, 0), None, "the soul is being asked");
        let not_had = Clearance { verdict: SoulVerdict::NotHad as i32, rationale: "the provider did not answer".into(), ..Clearance::default() };
        town.note(0, not_had.clone()).unwrap();
        assert_eq!(own(&town, 0), Some(not_had.clone()));
        assert!(town.answer(0, true, not_had).is_err(), "nothing is accepted on a judgment that could not be had");
        let unjudged = Clearance { verdict: SoulVerdict::Unjudged as i32, ..Clearance::default() };
        town.note(0, unjudged.clone()).unwrap();
        assert_eq!(own(&town, 0), Some(unjudged.clone()), "the note while its operator decides");
        town.answer(0, true, unjudged.clone()).unwrap();
        town.note(0, Clearance { verdict: SoulVerdict::Allow as i32, ..Clearance::default() }).unwrap();
        assert_eq!(own(&town, 0), Some(unjudged), "the judgment its acceptance carries, which a later note does not move");
        assert_eq!(own(&town, 1), None);

        // A soul that allows: accepted by itself, with no note before.
        let mut town = Town::new(2);
        town.run(BEACON_EVERY_MS);
        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
        town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        town.answer(0, true, allow.clone()).unwrap();
        assert_eq!(own(&town, 0), Some(allow));
    }

    /// An answer and a note are of the charter they name. The brain read
    /// one, and until its word is here that invitation can have been taken
    /// back and another machine's have come in its place. The word was
    /// taken as one on whatever charter was there: a refusal of the first
    /// declined the second, and a joining typed for the first joined the
    /// second with the first one's judgment.
    #[test]
    fn an_answer_and_a_note_are_of_the_charter_they_name() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        let invited_by = |town: &mut Town, from: usize| {
            town.control(1, Control::Open(true)).unwrap();
            let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
            town.control(from, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
            let (leader, invited) = (town.node(from).me().0.to_vec(), town.node(1).me().0.to_vec());
            town.control(from, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
            town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
            town.before(1)
        };
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        let answer = |accept: bool, of: &[u8]| Control::Answer(AnswerCharter { accept, clearance: Some(allow.clone()), charter_sha256: of.to_vec() });
        let note = |of: &[u8]| Control::Note(NoteOnCharter { clearance: Some(allow.clone()), charter_sha256: of.to_vec() });

        let first = invited_by(&mut town, 0);
        town.control(0, Control::Withdraw(String::new())).unwrap();
        for control in [answer(true, &first), answer(false, &first), note(&first)] {
            assert_eq!(town.control(1, control).unwrap_err(), "no charter is before this instance");
        }
        let second = invited_by(&mut town, 2);
        assert!(first.len() == 32 && second.len() == 32 && first != second);
        for control in [answer(true, &first), answer(false, &first), note(&first), answer(true, &[])] {
            assert_eq!(town.control(1, control).unwrap_err(), "another charter is before this instance now");
        }
        let row = |town: &Town, machine: usize| town.snapshot(machine).invitations[0].clone();
        assert_eq!((row(&town, 1).standing(), row(&town, 1).clearance), (InviteStanding::Proposed, None), "the second waits for its answer, and no judgment is shown of it");
        assert_eq!(row(&town, 2).standing(), InviteStanding::Proposed);

        town.control(1, note(&second)).unwrap();
        assert_eq!(row(&town, 1).clearance, Some(allow.clone()));
        town.control(1, answer(true, &second)).unwrap();
        assert_eq!(row(&town, 2).standing(), InviteStanding::Accepted);
    }

    /// While its brain forms an epoch and drafts its frame, the service
    /// says so to its watchers; and when the brain formed nothing, why is
    /// the note of what was last formed here. Told while an epoch is being
    /// formed or taken here, that is refused.
    #[test]
    fn this_machine_says_that_its_brain_forms_an_epoch_and_why_it_formed_nothing() {
        let mut town = Town::new(2);
        town.run(BEACON_EVERY_MS);
        let report = |forming_since_ms: u64| BrainReport { state: BrainState::Turn, paused: false, turns_this_hour: 0, forming_since_ms };
        let (now, wall) = (Time(town.now), town.wall());
        town.nodes[0].as_mut().unwrap().brain(Some(report(wall - 5_000)), now, wall, &mut Vec::new());
        assert_eq!(town.snapshot(0).this.unwrap().forming_since_ms, wall - 5_000);
        town.nodes[0].as_mut().unwrap().brain(Some(report(0)), now, wall, &mut Vec::new());
        assert_eq!(town.snapshot(0).this.unwrap().forming_since_ms, 0);
        town.control(0, Control::NotFormed("the turn that drafts its frame was stopped.".into())).unwrap();
        assert_eq!(town.snapshot(0).note, "the turn that drafts its frame was stopped.");

        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        assert!(town.control(0, Control::NotFormed("x".into())).is_err(), "an epoch is being formed here");
    }

    /// Every watcher holds the charter's frame from the epoch's start, and
    /// each later version once: a fold drops its frame when the epoch's
    /// line names another epoch, so the frame is told after that line.
    /// Without it every brain showed version 0 with no terms until the
    /// first ratify, and the leader's first change was made against an
    /// empty frame (the swarm tracker's #1 and #2).
    #[test]
    fn the_watchers_are_told_the_charters_frame_when_the_epoch_begins() {
        let term = |term: &str, meaning: &str| crate::proto::FrameTerm { term: term.into(), meaning: meaning.into(), by: 0 };
        let drafted = crate::proto::Frame { terms: vec![term("K7", "The seventh archive.")], ..Default::default() };
        let mut town = Town::formed_with(3, 3, Some(drafted.clone()));
        town.run(5_000);
        for machine in 0..3 {
            let watched = &town.watched[machine];
            let began = watched.iter().position(|event| matches!(&event.change, Some(Change::Epoch(change)) if change.epoch.is_some())).expect("the epoch's line");
            let frames: Vec<&crate::proto::Frame> = watched.iter().filter_map(|event| match &event.change {
                Some(Change::Frame(frame)) => Some(frame),
                _ => None,
            }).collect();
            assert_eq!(frames, [&drafted], "machine {machine}: the charter's frame, once");
            let told = watched.iter().position(|event| matches!(&event.change, Some(Change::Frame(_)))).unwrap();
            assert!(told > began, "machine {machine}: after the line that names the epoch");
        }
        // A version the leader ratifies is told once more, and only once.
        let next = crate::proto::Frame { terms: vec![term("K7", "The seventh archive."), term("shelf", "A storage tier.")], ..Default::default() };
        town.control(0, Control::Ratify(crate::proto::RatifyFrame { proposal: None, frame: Some(next) })).unwrap();
        town.run(5_000);
        for machine in 0..3 {
            let versions: Vec<(u32, usize)> = town.watched[machine]
                .iter()
                .filter_map(|event| match &event.change {
                    Some(Change::Frame(frame)) => Some((frame.version, frame.terms.len())),
                    _ => None,
                })
                .collect();
            assert_eq!(versions, [(0, 1), (1, 2)], "machine {machine}");
        }
    }

    /// Each member's row says how far it holds each member's log: its own
    /// row what this machine holds, another's what its last pulse said. A
    /// message is delivered to a member once that member's head of the
    /// author's log is at the entry or past it (the swarm tracker's #47
    /// and #55); a member that was never heard says nothing.
    #[test]
    fn a_members_row_says_how_far_it_holds_each_log() {
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        let at = town.send(1, "finding", &[], b"The cold shelf has no index.").unwrap();
        town.run(5_000);
        for machine in 0..3 {
            let rows = town.snapshot(machine).members;
            for row in &rows {
                assert_eq!(row.heads.len(), 3, "machine {machine}, member {}: a head for each member's log", row.member);
                assert!(row.heads[1] >= at.seq, "machine {machine}, member {}: it holds 1.{} ({:?})", row.member, at.seq, row.heads);
            }
        }
        // A member that stops is said as it was last heard.
        town.stop(2);
        let held = town.snapshot(0).members[2].heads.clone();
        let at = town.send(1, "finding", &[], b"K7 is cold.").unwrap();
        town.run(5_000);
        let rows = town.snapshot(0).members;
        assert_eq!(rows[2].heads, held, "what it last said it holds");
        assert!(rows[2].heads[1] < at.seq && rows[0].heads[1] >= at.seq && rows[1].heads[1] >= at.seq);
    }

    /// The words an epoch ended with are handed on whole, up to the
    /// charter's bound for a goal, and a longer note is cut at a character
    /// with the cut said: they were cut at 400 characters, unmarked (the
    /// swarm tracker's #4).
    #[test]
    fn the_words_an_epoch_ended_with_are_handed_on_whole() {
        let words = "The map is whole; ".repeat(40);
        assert!(words.len() > 400);
        assert_eq!(end_words(&words), words, "whole");
        assert_eq!(end_words("line one\nline two\u{7}"), "line one line two", "one line, and its words stay apart");
        let long = "\u{fc}".repeat(END_WORDS_MAX);
        let cut = end_words(&long);
        assert!(cut.ends_with(&format!("… [cut: the note is {} bytes]", long.len())), "{}", &cut[cut.len() - 60..]);
        assert!(cut.len() < long.len() && cut.starts_with("\u{fc}\u{fc}"));
        // What every member's watchers are handed when the leader declares.
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        town.control(0, Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: words.clone(), ..Default::default() })).unwrap();
        town.run(5_000);
        for machine in 0..3 {
            assert_eq!(town.snapshot(machine).epoch.unwrap().reason, words, "machine {machine}");
        }
    }

    /// A machine whose service keeps a ledger hands its driver what to
    /// make of the database, and its epoch's line says where the ledger
    /// stands: open, closing at the leader, and sealed where the epoch
    /// ended. A machine whose service keeps none says nothing of one and
    /// ends its epoch as before.
    #[test]
    fn the_leaders_word_closes_the_ledger_and_the_epochs_line_says_where_it_stands() {
        let line = |town: &Town, machine: usize| town.snapshot(machine).epoch.unwrap().ledger;
        let end = || Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: "Every archive is mapped.".into(), ..Default::default() });
        {
            let mut town = Town::formed_among(3, 3);
            town.run(5_000);
            assert!((0..3).all(|machine| line(&town, machine).is_none()), "no ledger is kept: the line says nothing of one");
            assert_eq!(town.control(0, end()).unwrap().0, "The epoch ends once a majority holds this.");
            town.run(5_000);
            assert!((0..3).all(|machine| town.ledgers[machine].told.is_empty() && line(&town, machine).is_none()));
            assert!((0..3).all(|machine| town.snapshot(machine).epoch.unwrap().end() == Outcome::Satisfied && !town.snapshot(machine).epoch.unwrap().paused));
        }
        let _ledgers = WithLedgers::on();
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        for machine in 0..3 {
            assert_eq!(line(&town, machine), Some(LedgerInfo { stand: LedgerStand::Open as i32, ..LedgerInfo::default() }), "machine {machine}");
            assert!(town.ledgers[machine].told.is_empty(), "an open ledger is told nothing");
        }
        assert_eq!(town.control(0, end()).unwrap(), (CLOSING.to_string(), None));
        assert!(line(&town, 0).unwrap().closing && !line(&town, 1).unwrap().closing, "the leader closes it");
        town.run(5_000);
        for machine in 0..3 {
            let epoch = town.snapshot(machine).epoch.unwrap();
            assert_eq!((epoch.end(), epoch.reason.as_str(), epoch.paused), (Outcome::Satisfied, "Every archive is mapped.", true), "machine {machine}");
            assert_eq!(epoch.ledger, Some(LedgerInfo { stand: LedgerStand::Sealed as i32, ..LedgerInfo::default() }), "sealed, at no head: the databases held no record");
            let told = &town.ledgers[machine].told;
            assert!(
                matches!(told.as_slice(), [Stand::Frozen(label), Stand::Sealed { heads, statement }] if ledger::pause_of(label).is_some() && heads.is_empty() && statement.declare.is_some()),
                "machine {machine} was told to freeze under the pause and then to seal: {told:?}"
            );
        }
    }

    /// A machine that was away is shown what a member's sealed ledger says
    /// of the epoch's end. It takes the end once that was before it for a
    /// takeover's time, with the leader's words and the leader's time,
    /// hands it to its store, and a later start holds the epoch as over
    /// from its first word.
    #[test]
    fn an_end_taken_from_a_sealed_ledger_is_kept_and_is_the_epochs_end_at_the_next_start() {
        let _ledgers = WithLedgers::on();
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        // The third machine hears nobody and is heard by nobody.
        for other in 0..2 {
            town.deaf.push((2, other));
            town.deaf.push((other, 2));
        }
        let links: Vec<LinkId> = town.links.iter().filter(|(_, ends)| ends.0 == 2 || ends.1 == 2).map(|(link, _)| *link).collect();
        for link in links {
            town.drop_link(link);
        }
        town.ledgers[2].answers = false;
        town.run(crate::time::HEARD_WITHIN_MS + 1_000);
        town.control(0, Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: "Every archive is mapped.".into(), ..Default::default() })).unwrap();
        town.run(5_000);
        assert_eq!((town.phase(0), town.phase(1), town.phase(2)), (Phase::Ended, Phase::Ended, Phase::Running));
        let statement = town.ledgers[1].told.iter().find_map(|stand| if let Stand::Sealed { statement, .. } = stand { Some(statement.clone()) } else { None }).expect("the second machine was told to seal");
        let theirs = town.snapshot(1).epoch.unwrap();
        town.ledgers[2].answers = true;

        // Shown the statement, the third machine waits, and then takes it.
        let show = |town: &mut Town| {
            let (now, wall) = (Time(town.now), town.wall());
            let mut outs = Vec::new();
            let taken = town.nodes[2].as_mut().unwrap().ledger_sealed(&statement, now, wall, &mut outs);
            town.act(2, outs);
            taken
        };
        assert_eq!(show(&mut town), Ok(false));
        town.run(crate::time::FAILOVER_AFTER_MS - 1_000);
        assert_eq!((show(&mut town), town.phase(2)), (Ok(false), Phase::Running), "not before a takeover's time");
        assert!(town.disks[2].end.is_none());
        town.run(1_000);
        assert_eq!(show(&mut town), Ok(true));
        assert_eq!(show(&mut town), Ok(false), "taken once");
        let mine = town.snapshot(2).epoch.unwrap();
        assert_eq!(town.phase(2), Phase::Ended);
        assert_eq!((mine.end(), mine.reason.as_str(), mine.ended_ms), (Outcome::Satisfied, "Every archive is mapped.", theirs.ended_ms), "the leader's words and the leader's time");
        assert_eq!(mine.ledger.as_ref().map(|ledger| ledger.stand()), Some(LedgerStand::Sealed));
        assert_eq!(town.disks[2].end.as_ref(), Some(&statement), "handed to the store");
        town.run(200);
        assert!(matches!(town.ledgers[2].told.last(), Some(Stand::Sealed { .. })), "and its database is told to seal");

        // The next start holds the epoch as over from its first word.
        town.stop(2);
        town.start(2);
        let first = town.snapshot(2);
        assert_eq!(Phase::try_from(first.phase), Ok(Phase::Ended), "over from its first word");
        let again = first.epoch.unwrap();
        assert_eq!((again.end(), again.reason.as_str(), again.ended_ms), (Outcome::Satisfied, "Every archive is mapped.", theirs.ended_ms));
        // A store that kept a statement that does not read says nothing of an end.
        town.stop(2);
        town.disks[2].end = Some(LedgerStatement { key: None, ..statement.clone() });
        town.start(2);
        assert_eq!(town.phase(2), Phase::Running, "the epoch is as its logs say");
    }

    /// A sealed ledger is shared with a machine this one was paired with:
    /// named by its name, or by the first digits of its id where two are
    /// paired under one name, and read where it was heard or where the
    /// operator says.
    #[test]
    fn a_paired_machine_is_named_by_its_name_or_its_id_and_read_where_it_was_heard() {
        let mut town = Town::formed(2);
        town.run(2_000);
        let other = town.node(1).me();
        let heard = town.node(0).paired(NAMES[1], None).unwrap();
        assert_eq!((heard.name.as_str(), heard.ca_certificate.clone()), (NAMES[1], fake::ca(NAMES[1])));
        assert_eq!(heard.reach, vec![reach_of(1)], "where it was heard");
        assert_eq!(town.node(0).paired(&other.hex()[..8], None).unwrap(), heard, "by the first digits of its id");
        assert_eq!(town.node(0).paired(&other.hex()[..8].to_uppercase(), None).unwrap(), heard);
        let elsewhere = Endpoint { ip: vec![192, 0, 2, 9], scope: 0, port: 3347 };
        assert_eq!(town.node(0).paired(NAMES[1], Some(elsewhere.clone())).unwrap().reach, vec![elsewhere.clone()], "where the operator says");
        assert_eq!(town.node(0).paired("Nobody", None).unwrap_err(), "this machine was paired with no machine named Nobody");
        assert_eq!(town.node(0).paired(&other.hex()[..7], None).unwrap_err(), format!("this machine was paired with no machine named {}", &other.hex()[..7]), "seven digits name no machine");
        // Two machines under one name, neither of them heard.
        let twins = [fake::ca("Twin-one"), fake::ca("Twin-two")];
        town.nodes[0].as_mut().unwrap().known(twins.iter().map(|ca| Known { name: "Twin".to_string(), ca_certificate: ca.clone() }).collect());
        let ids: Vec<String> = twins.iter().map(|ca| FakeTrust.key_fp(ca).unwrap().hex()).collect();
        let both = town.node(0).paired("Twin", None).unwrap_err();
        assert!(both.starts_with("this machine was paired with 2 machines named Twin: name one by its id (") && ids.iter().all(|id| both.contains(&id[..8])), "{both}");
        assert_eq!(town.node(0).paired(&ids[0][..8], None).unwrap_err(), "Twin is not heard on this machine's network: say where it is reached");
        let named = town.node(0).paired(&ids[0][..8], Some(elsewhere.clone())).unwrap();
        assert_eq!((named.ca_certificate, named.reach), (twins[0].clone(), vec![elsewhere]));
    }

    /// The leader's word is not written while a member that is heard has
    /// a ledger that is not gathered: the epoch's line says why and names
    /// the member, and the epoch stays paused until its operator resumes
    /// it or the leader ends it again.
    #[test]
    fn a_close_that_is_refused_is_said_on_the_epochs_line_with_the_member_it_waited_for() {
        let _ledgers = WithLedgers::on();
        let line = |town: &Town, machine: usize| town.snapshot(machine).epoch.unwrap().ledger.unwrap();
        let end = || Control::Declare(Declare { outcome: Outcome::Broken as i32, note: "No way on.".into(), ..Default::default() });
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        town.ledgers[2].obeys = false;
        assert_eq!(town.control(0, end()).unwrap().0, CLOSING);
        assert_eq!(town.control(0, end()).unwrap_err(), "the epoch's end is on its way: its ledger is closed first");
        town.run(crate::time::LEASE_MS + 1_000);
        let refused = format!("The epoch's end was not written: the ledger of {} was not gathered in time. The epoch stays paused: end it again, or resume it.", NAMES[2]);
        assert_eq!(line(&town, 0), LedgerInfo { stand: LedgerStand::Paused as i32, closing: false, refused: refused.clone(), ..LedgerInfo::default() });
        assert_eq!(line(&town, 1), LedgerInfo { stand: LedgerStand::Paused as i32, ..LedgerInfo::default() }, "a member says nothing of the leader's close");
        let epoch = town.snapshot(0).epoch.unwrap();
        assert!(epoch.paused && epoch.end() == Outcome::Unspecified && epoch.ended_ms == 0);
        // The machine whose database did not do it was told to freeze it,
        // again and again.
        let again = town.ledgers[2].told.len();
        assert!((3..=8).contains(&again), "every two seconds while it is otherwise: {again} times in eleven seconds");
        assert!(town.ledgers[2].told.iter().all(|stand| matches!(stand, Stand::Frozen(label) if ledger::pause_of(label).is_some())));
        assert_eq!(town.ledgers[0].told.len(), 1, "a database that did what it was told is told once");

        // The operator resumes the epoch: the ledgers open.
        town.control(0, Control::Pause(false)).unwrap();
        town.run(2_000);
        assert_eq!(line(&town, 0), LedgerInfo { stand: LedgerStand::Open as i32, closing: false, refused: refused.clone(), ..LedgerInfo::default() });
        assert_eq!(town.ledgers[1].told.last(), Some(&Stand::Open));
        // The database does what it is told again, and the leader ends the
        // epoch.
        town.ledgers[2].obeys = true;
        assert_eq!(town.control(0, end()).unwrap().0, CLOSING);
        assert_eq!(line(&town, 0), LedgerInfo { stand: LedgerStand::Open as i32, closing: true, ..LedgerInfo::default() }, "a close that begins says nothing of the one before");
        town.run(5_000);
        for machine in 0..3 {
            assert_eq!(line(&town, machine), LedgerInfo { stand: LedgerStand::Sealed as i32, ..LedgerInfo::default() }, "machine {machine}");
            assert_eq!(town.snapshot(machine).epoch.unwrap().end(), Outcome::Broken);
        }

        // A close that was refused is said no longer once the epoch ended
        // another way, and a voided epoch's ledger is not closed.
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        town.ledgers[2].obeys = false;
        assert_eq!(town.control(0, end()).unwrap().0, CLOSING);
        town.run(crate::time::LEASE_MS + 1_000);
        assert_eq!(line(&town, 0).refused, refused);
        town.control(1, Control::Void("enough".into())).unwrap();
        town.run(3_000);
        for machine in 0..3 {
            assert_eq!(line(&town, machine), LedgerInfo { stand: LedgerStand::NotClosed as i32, ..LedgerInfo::default() }, "machine {machine}");
            assert_eq!(town.snapshot(machine).epoch.unwrap().end(), Outcome::Voided);
        }

        // The other reasons, in the words the line says them in, with where
        // the epoch's work stands: paused, going on until a majority holds
        // the leader's pause, or going on with no pause of its waiting.
        let name = |member: usize| NAMES[member].to_string();
        assert_eq!(close_refused(&CloseFault::NotLeading, PauseStands::Holds, name), "The epoch's end was not written: this instance leads no longer.");
        assert_eq!(close_refused(&CloseFault::Resumed, PauseStands::No, name), "The epoch's end was not written: the epoch was resumed.");
        assert_eq!(
            close_refused(&CloseFault::NoMajority, PauseStands::Holds, name),
            "The epoch's end was not written: this instance counted no majority of the members in time. The epoch stays paused: end it again, or resume it."
        );
        assert_eq!(
            close_refused(&CloseFault::NoMajority, PauseStands::Waits, name),
            "The epoch's end was not written: this instance counted no majority of the members in time. The pause it wrote is not held by a majority yet: the epoch's work goes on, and once a majority holds the pause the epoch stays paused: end it again then, or resume it."
        );
        assert_eq!(
            close_refused(&CloseFault::NoMajority, PauseStands::No, name),
            "The epoch's end was not written: this instance counted no majority of the members in time. The epoch is not paused: its work goes on."
        );
        assert_eq!(
            close_refused(&CloseFault::Waits(vec![1, 2]), PauseStands::Holds, name),
            format!("The epoch's end was not written: the ledger of {}, {} was not gathered in time. The epoch stays paused: end it again, or resume it.", NAMES[1], NAMES[2])
        );
    }

    /// A leader that stops hearing a majority as its end is declared
    /// writes a pause no majority holds: past the lease the line says the
    /// close was refused and that the epoch's work goes on, never that it
    /// stays paused (it is not paused). Once the members are back and hold
    /// the pause, the epoch is paused, as the line said it would be.
    #[test]
    fn a_close_whose_pause_no_majority_holds_says_the_epochs_work_goes_on() {
        let _ledgers = WithLedgers::on();
        let line = |town: &Town| town.snapshot(0).epoch.unwrap().ledger.unwrap();
        let end = || Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: "Done.".into(), ..Default::default() });
        let mut town = Town::formed_among(3, 3);
        town.run(5_000);
        town.stop(1);
        town.stop(2);
        assert_eq!(town.control(0, end()).unwrap().0, CLOSING);
        town.run(crate::time::LEASE_MS + 1_000);
        let refused = format!("The epoch's end was not written: this instance counted no majority of the members in time. {PAUSE_WAITS}");
        assert_eq!(line(&town).refused, refused);
        assert!(!line(&town).closing && !town.snapshot(0).epoch.unwrap().paused, "the epoch is not paused");
        town.start(1);
        town.start(2);
        town.run(20_000);
        assert!(town.snapshot(0).epoch.unwrap().paused, "the pause holds once a majority holds it");
        assert_eq!(line(&town).refused, refused, "the line keeps its sentence");
    }

    /// In an epoch a caller that is no member greets, or is closed. And the
    /// places the service keeps are for the machines this one calls: its
    /// members, the ones it was paired with, the ones it invites; a machine
    /// that is only heard has none.
    #[test]
    fn a_caller_that_does_not_greet_is_closed_in_an_epoch_too_and_a_stranger_has_no_place_kept() {
        let mut town = Town::formed_among(3, 2);
        town.run(BEACON_EVERY_MS);
        let link = town.next_link;
        town.next_link += 1;
        town.links.insert(link, (2, 1, false));
        let shown = Shown { leaf: fake::leaf(NAMES[2], town.starts[2]), ca_certificate: fake::ca(NAMES[2]), exporter: vec![9; 32], from: reach_of(2) };
        let (now, wall) = (Time(town.now), town.wall());
        let mut outs = Vec::new();
        let node = town.nodes[1].as_mut().unwrap();
        node.candidate_link_up(now, wall, link, shown, None, &mut outs);
        assert!(!outs.iter().any(|out| matches!(out, Do::LinkClose { .. })));
        node.link_frame(now, wall, link, frame_of(link_frame::Frame::Pulse(crate::proto::Signed::default())), &mut outs);
        assert!(outs.iter().any(|out| matches!(out, Do::LinkClose { link: closed, .. } if *closed == link)), "{outs:?}");

        assert!(town.node(1).beacons.get(&town.node(2).me()).is_some(), "the third machine is heard");
        assert_eq!(town.node(1).addresses_of_ours(), BTreeSet::from([reach_of(0).ip]), "and the first alone is a member");
        assert!(town.node(2).addresses_of_ours().is_empty());

        // A beacon names a key and shows none: one in a member's name, from
        // another place, is where that machine is called too, and no place
        // is kept for who calls from there.
        let (member, bus) = (town.node(0).machine.clone(), BusKey::from_seed(&[77; 32]));
        let beacon = Beacons::datagram(&member, &town.node(0).me(), StartId(4_242), &bus, Time(town.now), &[], false);
        let elsewhere = Endpoint { ip: vec![192, 0, 2, 200], ..reach_of(0) };
        let mut outs = Vec::new();
        let (now, wall) = (Time(town.now), town.wall());
        town.nodes[1].as_mut().unwrap().datagram(now, wall, &elsewhere, &beacon, &mut outs);
        let member = town.node(0).me();
        assert!(town.node(1).reach[&member].iter().any(|place| place.ip == elsewhere.ip));
        assert_eq!(town.node(1).addresses_of_ours(), BTreeSet::from([reach_of(0).ip]));
    }

    /// The words an operator declines an invitation with reach the
    /// machine that invited it, in the decline's clearance; they were
    /// dropped at the control before (the swarm tracker's #8).
    #[test]
    fn the_words_an_invitation_is_declined_with_reach_the_inviter() {
        let mut town = Town::new(2);
        town.run(BEACON_EVERY_MS);
        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
        town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        assert_eq!(town.control(1, Control::Void("not this week".into())).unwrap_err(), "this instance is in no epoch", "a void is an epoch's");
        assert_eq!(town.control(1, Control::Withdraw("not this week".into())).unwrap().0, "What was being formed here is ended.");
        town.run(1_000);
        let row = town.snapshot(0).invitations.into_iter().next().expect("the invitation's row");
        assert_eq!(row.standing(), InviteStanding::Declined);
        let clearance = row.clearance.expect("the decline's clearance");
        assert_eq!((clearance.verdict(), clearance.rationale.as_str()), (SoulVerdict::Unjudged, "Its operator declined: not this week."));
    }

    /// A machine that accepted is offered the decline still, and one typed
    /// as the epoch begins ends no epoch: it is the instance's own answer
    /// that is taken back, and never the others' work.
    #[test]
    fn a_decline_typed_as_the_epoch_begins_ends_no_epoch() {
        let mut town = Town::new(2);
        town.run(BEACON_EVERY_MS);
        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
        town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for machine in [1, 0] {
            let charter_sha256 = town.before(machine);
            town.control(machine, Control::Answer(AnswerCharter { accept: true, clearance: Some(allow.clone()), charter_sha256 })).unwrap();
        }
        assert!(town.snapshot(1).can.contains(&"decline".to_string()), "{:?}", town.snapshot(1).can);
        town.control(0, Control::Start(true)).unwrap();
        town.run(2_000);
        assert_eq!(town.control(1, Control::Withdraw("not this week".into())).unwrap_err(), IN_AN_EPOCH);
        town.run(2_000);
        assert!((0..2).all(|machine| town.node(machine).member().is_some_and(|member| member.state().ended().is_none())));
    }

    /// The leader's change of the frame is answered with the version the
    /// service set: the number the frame takes, and not the entry's id.
    #[test]
    fn the_frame_reply_names_the_version_the_service_set() {
        let mut town = Town::formed_among(2, 2);
        town.run(5_000);
        let next = crate::proto::Frame { terms: vec![crate::proto::FrameTerm { term: "K7".into(), meaning: "The seventh archive.".into(), by: 0 }], ..Default::default() };
        let said = town.control(0, Control::Ratify(crate::proto::RatifyFrame { proposal: None, frame: Some(next) })).unwrap().0;
        assert_eq!(said, "The frame's version 1 takes effect once a majority holds it.");
    }

    /// A record's row says what it records in a line, and its size is the
    /// line's: a ratify names the frame's version, what it changed, its
    /// terms and its kinds, and a line longer than the preview is cut at a
    /// character.
    #[test]
    fn a_records_row_says_what_it_records_in_a_line_cut_at_a_character() {
        let mut town = Town::formed_among(2, 2);
        town.run(5_000);
        // Forty terms of thirty two-byte letters: a line of more than 2 KiB.
        let terms = (0..40).map(|n| crate::proto::FrameTerm { term: format!("{n:02}{}", "\u{fc}".repeat(30)), meaning: "m".into(), by: 0 }).collect();
        town.control(0, Control::Ratify(crate::proto::RatifyFrame { proposal: None, frame: Some(crate::proto::Frame { terms, ..Default::default() }) })).unwrap();
        town.run(5_000);
        let wire = &town.node(0).run.as_ref().expect("in an epoch").wire;
        let row = wire.iter().find(|row| row.kind == frame::RATIFY).expect("the ratify's row");
        let line = std::str::from_utf8(&row.preview).expect("cut at a character");
        assert!(!row.work && line.starts_with("frame version 1 (terms added: 00\u{fc}\u{fc}"), "what the version changed comes first: {line}");
        assert!(row.preview.len() <= PREVIEW_BYTES && row.bytes > row.preview.len() as u64, "{} of {} bytes", row.preview.len(), row.bytes);
    }

    // ----- an epoch taken back after a swarm directory was lost

    fn sealed_of(town: &Town, machine: usize) -> SealedCharter {
        town.node(machine).run.as_ref().expect("in an epoch").sealed.clone()
    }

    /// A machine whose swarm directory was lost takes back the epoch its
    /// brain says goes on, and no other: handed the charter while its brain
    /// names nothing or another epoch, it takes nothing. Until its own log
    /// is back the epoch is not this machine's on its disk; then it is.
    #[test]
    fn a_machine_takes_back_only_the_epoch_its_brain_says_goes_on() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.lose(2);
        assert_eq!(town.phase(2), Phase::Idle);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none(), "its brain names no epoch");
        town.name_epoch(2, &[9; 6]);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none(), "its brain names another epoch");
        town.name_epoch(2, &open);
        let this = town.snapshot(2).this.unwrap();
        assert_eq!(this.lost_epoch, open, "the page is told that nothing of the epoch is here");
        assert!(town.snapshot(2).can.iter().any(|can| can == "dismiss"));
        // While the brain is away, what it named is not taken for its word.
        let (now, wall) = (Time(town.now), town.wall());
        town.nodes[2].as_mut().unwrap().brain(None, now, wall, &mut Vec::new());
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none() && town.snapshot(2).this.unwrap().lost_epoch.is_empty(), "its brain is away");
        town.nodes[2].as_mut().unwrap().brain(Some(BrainReport { state: BrainState::Idle, paused: false, turns_this_hour: 0, forming_since_ms: 0 }), now, wall, &mut Vec::new());
        town.name_epoch(2, &open);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_some_and(Member::is_recovering), "it takes the epoch back, and reads its own log back first");
        assert_eq!(town.snapshot(2).epoch.unwrap().taken_back, Some(TakenBack { from: 0, whole: false }));
        assert_eq!(town.snapshot(2).can, ["dismiss"], "while it reads, its operator may only put it away");
        assert_eq!(town.disks[2].taking_back, Some(0), "not yet the machine's epoch on its disk");
        assert!(town.snapshot(2).this.unwrap().lost_epoch.is_empty());
        town.run(15_000);
        assert!(town.node(2).member().is_some_and(|member| !member.is_recovering()), "its own log is read back");
        assert_eq!(town.snapshot(2).epoch.unwrap().taken_back, Some(TakenBack { from: 0, whole: true }));
        assert_eq!(town.disks[2].taking_back, None, "the epoch is the machine's own again");
        assert_eq!(town.phase(2), Phase::Running);
        let task = town.send(0, frame::TASK, &[2], b"Compare the two archives.").unwrap();
        town.run(1_000);
        assert!(town.delivered[2].iter().any(|delivery| delivery.at == Some(task)), "and its brain is handed work again");
    }

    /// An epoch put away here is never taken back: its directory is the
    /// record, read again at every start.
    #[test]
    fn a_machine_that_put_an_epoch_away_is_not_handed_it_again() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.control(0, Control::Void("enough".into())).unwrap();
        town.run(2_000);
        assert_eq!(town.control(2, Control::Dismiss(true)).unwrap().0, "The epoch is put away.");
        town.name_epoch(2, &open);
        assert!(town.snapshot(2).this.unwrap().lost_epoch.is_empty(), "its directory is here: nothing is lost");
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none());
        town.stop(2);
        town.start(2);
        town.name_epoch(2, &open);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none(), "nor after its service started again");
    }

    /// The charter is taken back from a machine that accepted it, and from
    /// no other: one that holds its bytes and is not in it, or declined it,
    /// hands nothing.
    #[test]
    fn a_charter_handed_by_a_machine_that_is_no_member_is_not_taken() {
        let mut town = Town::new(4);
        town.run(BEACON_EVERY_MS);
        for machine in 1..4 {
            town.control(machine, Control::Open(true)).unwrap();
        }
        let invite = (1..3).map(|machine| InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(machine).me().0.to_vec())) }).collect();
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        for machine in 1..3 {
            let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(machine).me().0.to_vec());
            town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
            town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        }
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for machine in 0..3 {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        assert_eq!(town.control(0, Control::Start(true)).unwrap().0, "The epoch began.");
        town.run(5_000);
        let (open, sealed) = (town.epoch_open(2), sealed_of(&town, 0));
        town.lose(2);
        town.name_epoch(2, &open);
        town.hand(3, 2, Some(sealed.clone()));
        assert!(town.node(2).member().is_none(), "the fourth machine is not in the charter");
        town.hand(0, 2, Some(sealed));
        assert!(town.node(2).member().is_some(), "the leader is a member");
    }

    /// A machine the charter names that declined it is no member either:
    /// what it hands is not taken.
    #[test]
    fn a_charter_handed_by_a_machine_that_declined_it_is_not_taken() {
        let mut town = Town::new(4);
        town.run(BEACON_EVERY_MS);
        for machine in 1..4 {
            town.control(machine, Control::Open(true)).unwrap();
        }
        let invite = (1..4).map(|machine| InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(machine).me().0.to_vec())) }).collect();
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        for machine in 1..4 {
            let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(machine).me().0.to_vec());
            town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
            town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        }
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for (machine, accept) in [(0, true), (1, true), (2, true), (3, false)] {
            town.answer(machine, accept, allow.clone()).unwrap();
        }
        assert_eq!(town.control(0, Control::Start(true)).unwrap().0, "The epoch began.");
        town.run(5_000);
        let (open, sealed) = (town.epoch_open(2), sealed_of(&town, 0));
        town.lose(2);
        town.name_epoch(2, &open);
        town.hand(3, 2, Some(sealed));
        assert!(town.node(2).member().is_none(), "the fourth machine declined");
    }

    /// A charter this machine did not accept is not taken, whoever hands
    /// it.
    #[test]
    fn a_charter_without_this_machines_own_acceptance_is_not_taken() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        for machine in 1..3 {
            town.control(machine, Control::Open(true)).unwrap();
        }
        let invite = (1..3).map(|machine| InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(machine).me().0.to_vec())) }).collect();
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        for machine in 1..3 {
            let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(machine).me().0.to_vec());
            town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
            town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        }
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for (machine, accept) in [(0, true), (1, true), (2, false)] {
            town.answer(machine, accept, allow.clone()).unwrap();
        }
        assert_eq!(town.control(0, Control::Start(true)).unwrap().0, "The epoch began.");
        town.run(2_000);
        let open = town.epoch_open(0);
        town.name_epoch(2, &open);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none(), "it declined that charter");
        assert!(town.disks[2].sealed.is_none() && town.disks[2].put_away.is_empty(), "and nothing of it is written");
    }

    /// A machine that forms an epoch, or holds an invitation, takes no
    /// epoch back.
    #[test]
    fn a_machine_that_forms_an_epoch_or_has_an_invitation_takes_no_epoch_back() {
        let mut town = Town::formed_among(4, 3);
        town.run(5_000);
        let (open, sealed) = (town.epoch_open(2), sealed_of(&town, 0));
        town.lose(2);
        town.run(BEACON_EVERY_MS);
        town.name_epoch(2, &open);
        town.control(3, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(3).me().0.to_vec())) }];
        town.control(2, Control::Form(FormEpoch { name: "second".into(), goal: "Another.".into(), bound: 6, frame: None, invite })).unwrap();
        assert_eq!(town.phase(2), Phase::Forming);
        town.hand(0, 2, Some(sealed.clone()));
        assert!(town.node(2).member().is_none(), "it forms an epoch");
        town.control(2, Control::Withdraw(String::new())).unwrap();
        town.control(2, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(2).me().0.to_vec())) }];
        town.control(3, Control::Form(FormEpoch { name: "third".into(), goal: "Yet another.".into(), bound: 6, frame: None, invite })).unwrap();
        assert_eq!(town.phase(2), Phase::Invited);
        town.hand(0, 2, Some(sealed));
        assert!(town.node(2).member().is_none(), "it holds an invitation");
    }

    /// A machine named under `.local` is the service's to ask for: a form
    /// that reaches the core with one is refused, and nothing is formed.
    #[test]
    fn a_name_under_local_that_reaches_the_core_is_refused() {
        let mut town = Town::new(2);
        town.run(5_000);
        let invite = vec![
            InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) },
            InviteWhom { whom: Some(invite_whom::Whom::Local("orrery.local".into())) },
        ];
        let refused = town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap_err();
        assert_eq!(refused, "orrery.local is a name under .local: the service asks for it before an epoch is formed");
        assert_eq!(town.phase(0), Phase::Idle);
    }

    /// A machine that took its epoch back and reaches nobody reads nothing
    /// back and writes nothing; its operator puts the epoch away, and it is
    /// not taken back after that.
    #[test]
    fn a_machine_that_took_its_epoch_back_and_reaches_nobody_is_freed_by_its_operator() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let (open, sealed) = (town.epoch_open(2), sealed_of(&town, 0));
        town.stop(0);
        town.stop(1);
        town.lose(2);
        town.name_epoch(2, &open);
        town.hand(0, 2, Some(sealed.clone()));
        town.run(30_000);
        assert!(town.node(2).member().is_some_and(Member::is_recovering), "it reaches nobody, and reads nothing back");
        assert!(town.disks[2].logs.iter().all(Vec::is_empty), "nor writes anything");
        assert_eq!(town.snapshot(2).can, ["dismiss"]);
        assert_eq!(town.control(2, Control::Dismiss(true)).unwrap().0, "The epoch is put away.");
        assert_eq!(town.phase(2), Phase::Idle);
        assert!(town.snapshot(2).this.unwrap().lost_epoch.is_empty());
        town.hand(0, 2, Some(sealed));
        assert!(town.node(2).member().is_none(), "an epoch put away is not taken back");
    }

    /// The epoch's line carries how much this machine's ledger database
    /// holds, as its service counted it: the records, how many of them are
    /// settled, and the seal's digest once it is taken. The watchers are
    /// told when a count moved, and not when it was said again; a machine
    /// in no epoch has no line to carry it.
    #[test]
    fn the_epochs_line_says_how_much_the_ledger_holds_and_the_watchers_are_told_when_it_moved() {
        let _ledgers = WithLedgers::on();
        let mut town = Town::formed(2);
        town.run(3_000);
        let lines = |town: &Town| town.watched[0].iter().filter(|event| matches!(&event.change, Some(Change::Epoch(_)))).count();
        let counted = |town: &mut Town, records: u64, settled: u64, digest: &str| {
            let (now, wall) = (Time(town.now), town.wall());
            let mut outs = Vec::new();
            town.nodes[0].as_mut().unwrap().ledger_counted(records, settled, digest.to_string(), now, wall, &mut outs);
            town.act(0, outs);
        };
        let said = |town: &Town| {
            let line = town.snapshot(0).epoch.unwrap().ledger.unwrap();
            (line.records, line.settled, line.digest)
        };
        assert_eq!(said(&town), (0, 0, String::new()));
        let before = lines(&town);
        counted(&mut town, 7, 5, "");
        assert_eq!((said(&town), lines(&town)), ((7, 5, String::new()), before + 1), "told once");
        counted(&mut town, 7, 5, "");
        assert_eq!(lines(&town), before + 1, "the same count again is nothing new");
        counted(&mut town, 7, 7, "2d35");
        assert_eq!((said(&town), lines(&town)), ((7, 7, "2d35".to_string()), before + 2));
        let told = town.watched[0].iter().rev().find_map(|event| match &event.change {
            Some(Change::Epoch(change)) => change.epoch.as_ref().and_then(|epoch| epoch.ledger.clone()),
            _ => None,
        });
        assert_eq!(told.map(|line| (line.records, line.settled, line.digest)), Some((7, 7, "2d35".to_string())));

        // In no epoch there is no line.
        let mut idle = Town::new(1);
        let before = idle.watched[0].len();
        counted(&mut idle, 3, 3, "");
        assert!(idle.snapshot(0).epoch.is_none() && idle.watched[0].len() == before);
    }

    /// A machine's own store kept the sealed charter without its leader's
    /// set, as a release before the set kept one: at the next start the
    /// epoch is the machine's all the same. Handed over by a member, such
    /// a charter is none, and neither is one with an answer left out: a
    /// machine that takes its epoch back takes the charter as its leader
    /// sealed it, and no epoch of fewer members.
    #[test]
    fn a_charter_kept_without_its_set_is_the_machines_epoch_and_one_handed_without_it_is_none() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let sealed = sealed_of(&town, 0);
        assert!(sealed.set.is_some() && sealed.acceptances.len() == 3, "the town's charter is sealed as a set");

        town.stop(1);
        town.disks[1].sealed.as_mut().unwrap().set = None;
        town.start(1);
        town.run(3_000);
        assert!(town.node(1).member().is_some() && town.phase(1) == town.phase(0), "the second machine is in its epoch still");
        assert!(sealed_of(&town, 1).set.is_none());

        let open = town.epoch_open(2);
        town.lose(2);
        town.name_epoch(2, &open);
        let member_of = |acceptance: &crate::proto::Acceptance| crate::proto::AcceptanceBody::decode(acceptance.signed.as_slice()).unwrap().member;
        let fewer = SealedCharter { acceptances: sealed.acceptances.iter().filter(|acceptance| member_of(acceptance) != 1).cloned().collect(), ..sealed.clone() };
        assert_eq!(fewer.acceptances.len(), 2, "the leader's answer and the third machine's own: every one of them verifies");
        for wrong in [fewer, SealedCharter { set: None, ..sealed.clone() }] {
            town.hand(0, 2, Some(wrong));
            assert!(town.node(2).member().is_none(), "no epoch of fewer members, and none without its leader's word");
        }
        town.hand(1, 2, None);
        assert!(town.node(2).member().is_none(), "what the second machine's store kept is handed in vain");
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_some_and(Member::is_recovering), "the charter as its leader sealed it is taken back");
        assert_eq!(sealed_of(&town, 2), sealed);
    }

    /// A sealed charter is handed to a machine that lost its epoch, and not
    /// to one that is in it. A link another machine had made before the
    /// epoch began carried it all the same, and with the epoch's session
    /// open the machine began its running epoch anew, with no log.
    #[test]
    fn a_charter_that_is_handed_over_in_an_epoch_changes_nothing_in_it() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        let ids: Vec<Vec<u8>> = (0..3).map(|machine| town.node(machine).me().0.to_vec()).collect();
        for machine in [1, 2] {
            town.control(machine, Control::Open(true)).unwrap();
        }
        let invite = ids[1..].iter().map(|id| InviteWhom { whom: Some(invite_whom::Whom::Machine(id.clone())) }).collect();
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        for machine in [1, 2] {
            town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: ids[machine].clone(), same: true })).unwrap();
            town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: ids[0].clone(), same: true })).unwrap();
        }
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for machine in [1, 2, 0] {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        // The third machine's link to the second, from before the epoch.
        let link = town.next_link;
        town.next_link += 1;
        town.links.insert(link, (2, 1, false));
        let shown = Shown { leaf: fake::leaf(NAMES[2], town.starts[2]), ca_certificate: fake::ca(NAMES[2]), exporter: vec![9; 32], from: reach_of(2) };
        let (now, wall) = (Time(town.now), town.wall());
        let mut outs = Vec::new();
        town.nodes[1].as_mut().unwrap().candidate_link_up(now, wall, link, shown, None, &mut outs);
        town.act(1, outs);

        town.control(0, Control::Start(true)).unwrap();
        town.run(5_000);
        let open = town.epoch_open(1);
        town.name_epoch(1, &open);
        let held = town.node(1).member().unwrap().heads().to_vec();
        assert!(held.iter().all(|head| *head > 0), "{held:?}");
        let sealed = sealed_of(&town, 2);
        assert!(!town.links.contains_key(&link), "the links of the forming ended with it");
        // And were one there still, what it brings is not taken.
        let from = town.node(2).me();
        let mut outs = Vec::new();
        let (now, wall) = (Time(town.now), town.wall());
        town.nodes[1].as_mut().unwrap().take_back(link, from, sealed, now, wall, &mut outs);
        assert!(outs.iter().all(|out| !matches!(out, Do::SealAgain { .. })), "nothing is begun again");
        let member = town.node(1).member().unwrap();
        assert_eq!((member.heads(), member.is_recovering()), (held.as_slice(), false));
        town.act(1, outs);
        town.run(3_000);
        assert_eq!(town.phase(1), town.phase(0));
    }

    /// An epoch the brain names and of which nothing is here can be let go
    /// by the operator: no member's charter takes it back after that.
    #[test]
    fn a_lost_epoch_its_operator_let_go_is_not_taken_back() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.lose(2);
        town.name_epoch(2, &open);
        assert_eq!(town.control(2, Control::Dismiss(true)).unwrap().0, "The epoch is let go: nothing of it is held here, and it is taken back from no member.");
        assert!(town.snapshot(2).this.unwrap().lost_epoch.is_empty());
        assert_eq!(town.snapshot(2).can, ["form", "open"]);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none());
        // Its brain then names no epoch: nothing is taken back either.
        town.name_epoch(2, &[]);
        town.hand(0, 2, None);
        assert!(town.node(2).member().is_none());
    }

    /// A service started again while it reads its own log back goes on
    /// reading it: it is no ordinary start, which would write after the
    /// wait.
    #[test]
    fn a_service_started_again_while_it_reads_its_log_goes_on_reading_it() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let (open, sealed) = (town.epoch_open(2), sealed_of(&town, 0));
        town.stop(0);
        town.stop(1);
        town.lose(2);
        town.name_epoch(2, &open);
        town.hand(0, 2, Some(sealed));
        town.run(2_000);
        town.stop(2);
        town.start(2);
        assert!(town.node(2).member().is_some_and(Member::is_recovering), "it reads its log back still");
        assert_eq!(town.snapshot(2).epoch.unwrap().taken_back, Some(TakenBack { from: 0, whole: false }));
        town.run(10_000);
        assert!(town.disks[2].logs.iter().all(Vec::is_empty), "and writes nothing");
        town.start(0);
        town.start(1);
        town.run(20_000);
        assert!(town.node(2).member().is_some_and(|member| !member.is_recovering()));
        assert_eq!(town.disks[2].taking_back, None);
    }

    // ----- a member hands a machine that lost its files its charter

    /// The machine a member's calls are refused by, and that has been
    /// absent long enough, is handed the sealed charter back by a member:
    /// it takes its epoch back, reads its own log back, and its brain is
    /// handed work again.
    #[test]
    fn a_member_that_lost_its_directory_is_handed_its_charter_and_takes_its_epoch_back() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(HANDED_BACK_AFTER_MS + 10_000);
        let taken = town.snapshot(2).epoch.and_then(|epoch| epoch.taken_back).expect("a member handed it the charter");
        assert!(taken.from < 2);
        town.run(15_000);
        assert!(town.node(2).member().is_some_and(|member| !member.is_recovering()));
        assert_eq!(town.disks[2].taking_back, None);
        let task = town.send(0, frame::TASK, &[2], b"Compare the two archives.").unwrap();
        town.run(1_000);
        assert!(town.delivered[2].iter().any(|delivery| delivery.at == Some(task)));
    }

    /// Any member hands the charter back, and not the inviter alone.
    #[test]
    fn any_member_hands_the_charter_and_not_the_inviter_alone() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.stop(0);
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(HANDED_BACK_AFTER_MS + 10_000);
        assert_eq!(town.snapshot(2).epoch.and_then(|epoch| epoch.taken_back).map(|taken| taken.from), Some(1), "the inviter is away: the other member hands it");
        town.run(20_000);
        assert!(town.node(2).member().is_some_and(|member| !member.is_recovering()), "it reads its log back from that member");
    }

    /// A machine is not handed its charter until it has been absent the
    /// whole absence time: the original starting again is never mistaken
    /// for a machine that lost its files.
    #[test]
    fn a_member_that_was_heard_a_moment_ago_is_not_handed_its_charter_yet() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        let lost_at = town.now;
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(HANDED_BACK_AFTER_MS - 20_000);
        assert!(town.node(2).member().is_none(), "absent for less than the absence time");
        assert!(!town.candidate_calls.iter().any(|(_, to, at)| *to == 2 && *at > lost_at), "and nobody called it to hand it anything");
        town.run(30_000);
        assert!(town.node(2).member().is_some());
    }

    /// A copy of a machine (its identity on another disk) is handed
    /// nothing while the machine itself is heard, wherever the copy
    /// answers a member's call.
    #[test]
    fn a_copy_of_a_machine_is_handed_nothing_while_the_machine_is_heard() {
        let mut town = Town::formed_among(4, 3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.make_copy(3, 2);
        town.name_epoch(3, &open);
        for _ in 0..12 {
            // The links to the machine drop now and then: the members call it again, at whichever place answers.
            let links: Vec<LinkId> = town.links.iter().filter(|(_, ends)| (ends.0 == 2 || ends.1 == 2) && ends.2).map(|(link, _)| *link).collect();
            for link in links {
                town.drop_link(link);
            }
            town.run(30_000);
        }
        assert!(town.node(3).member().is_none(), "the copy is handed nothing");
        assert!(town.node(2).member().is_some_and(|member| !member.is_recovering()), "and the machine itself is a member as it was");
    }

    /// An epoch that is over hands nothing back, and nobody hands a
    /// machine that was removed its charter.
    #[test]
    fn an_epoch_that_is_over_and_a_machine_that_was_removed_are_handed_nothing() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.control(0, Control::Void("enough".into())).unwrap();
        town.run(2_000);
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(HANDED_BACK_AFTER_MS + 30_000);
        assert!(town.node(2).member().is_none(), "the epoch is over");

        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.control(2, Control::Leave("done here".into())).unwrap();
        town.run(5_000);
        assert!(!town.node(0).member().unwrap().state().current().is_member(2), "it was removed");
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(HANDED_BACK_AFTER_MS + 30_000);
        assert!(town.node(2).member().is_none(), "a machine that was removed is handed nothing");
    }

    /// A machine that reads its own log back hands nobody a charter: its
    /// view of the epoch is not whole yet.
    #[test]
    fn a_machine_that_reads_its_own_log_back_hands_no_charter() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let (open, sealed) = (town.epoch_open(1), sealed_of(&town, 0));
        town.lose(1);
        town.name_epoch(1, &open);
        town.hand(0, 1, Some(sealed));
        town.stop(0);
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(HANDED_BACK_AFTER_MS + 30_000);
        assert!(town.node(1).member().is_some_and(Member::is_recovering), "the second machine reaches nobody it can read its log from");
        assert!(town.node(2).member().is_none(), "and hands the third nothing");
    }

    /// A copy of a machine is handed nothing while another member hears
    /// the machine, even by a member that does not: that member names it
    /// able in its pulse.
    #[test]
    fn a_copy_of_a_machine_is_handed_nothing_while_another_member_hears_the_machine() {
        let mut town = Town::formed_among(4, 3);
        town.run(5_000);
        let open = town.epoch_open(2);
        // The leader and the third machine do not reach each other; the second hears both.
        town.deaf.extend([(0, 2), (2, 0)]);
        let links: Vec<LinkId> = town.links.iter().filter(|(_, ends)| ((ends.0, ends.1) == (0, 2) || (ends.0, ends.1) == (2, 0)) && ends.2).map(|(link, _)| *link).collect();
        for link in links {
            town.drop_link(link);
        }
        town.make_copy(3, 2);
        town.name_epoch(3, &open);
        town.run(HANDED_BACK_AFTER_MS + 60_000);
        assert!(town.node(3).member().is_none(), "the copy is handed nothing");
        assert!(!town.charters_sent.iter().any(|(_, to, _)| *to == 3));
    }

    /// The charter goes back to the member alone: another machine that
    /// answers where the member was reached is handed nothing.
    #[test]
    fn a_charter_is_handed_back_to_the_member_alone_and_not_to_another_machine_at_its_place() {
        let mut town = Town::formed_among(4, 3);
        town.run(5_000);
        let since = town.now;
        // Where the third machine was reached, the fourth machine answers from now on.
        town.make_copy(2, 3);
        town.run(HANDED_BACK_AFTER_MS + 60_000);
        assert!(town.candidate_calls.iter().any(|(_, to, at)| *to == 2 && *at > since), "it is called");
        assert!(!town.charters_sent.iter().any(|(_, to, at)| *to == 2 && *at > since), "and handed no charter: it is another machine");
    }

    /// A machine heard again while the call that hands it the charter is
    /// made is handed nothing: what answers may be a copy of it.
    #[test]
    fn a_machine_heard_again_while_the_hand_is_made_is_handed_nothing() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let open = town.epoch_open(2);
        let disk = town.disks[2].clone();
        town.lose(2);
        town.name_epoch(2, &open);
        town.hold_calls = true;
        town.run(HANDED_BACK_AFTER_MS + 10_000);
        assert!(!town.held_calls.is_empty(), "a member calls it to hand it the charter");
        // Before the call is made the machine is back, with its own directory.
        town.stop(2);
        town.disks[2] = disk;
        town.start(2);
        town.run(5_000);
        assert!(town.node(0).member().is_some_and(|member| member.hears(2, Time(town.now))), "it is heard again");
        let before = town.now;
        town.release_calls();
        assert!(!town.charters_sent.iter().any(|(_, to, at)| *to == 2 && *at >= before), "the call is made, and no charter is handed");
    }

    /// A machine that was removed, and knows it, hands nobody a charter,
    /// though a call of its was refused while it was a member.
    #[test]
    fn a_machine_that_was_removed_hands_no_charter() {
        let mut town = Town::formed_among(4, 4);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(30_000);
        town.control(3, Control::Leave("done here".into())).unwrap();
        town.run(5_000);
        assert!(!town.node(3).member().unwrap().state().current().is_member(3), "the fourth machine knows it was removed");
        town.stop(0);
        town.stop(1);
        town.run(HANDED_BACK_AFTER_MS + 60_000);
        assert!(town.node(2).member().is_none(), "only the removed machine is left to hand it, and it hands nothing");
    }

    /// A member removed after its call was refused is handed nothing.
    #[test]
    fn a_member_removed_after_its_call_was_refused_is_handed_nothing() {
        let mut town = Town::formed_among(4, 4);
        town.run(5_000);
        let open = town.epoch_open(2);
        town.lose(2);
        town.name_epoch(2, &open);
        town.run(30_000);
        town.control(0, Control::Expel(ExpelMember { member: 2, reason: "its operator's word".into() })).unwrap();
        town.run(10_000);
        assert!(!town.node(0).member().unwrap().state().current().is_member(2), "it was removed");
        town.run(HANDED_BACK_AFTER_MS + 60_000);
        assert!(town.node(2).member().is_none(), "and is handed nothing");
    }

    /// A machine that asks a member for the charter in the name of a
    /// member that is linked or heard is a copy of it: it is told that the
    /// instance is in an epoch, and handed nothing.
    #[test]
    fn a_member_that_asks_for_the_charter_while_it_is_heard_is_refused() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let ask = |town: &mut Town| {
            let (now, wall) = (Time(town.now), town.wall());
            let link = town.next_link;
            town.next_link += 1;
            let shown = Shown { leaf: fake::leaf(NAMES[2], 99), ca_certificate: fake::ca(NAMES[2]), exporter: vec![7; 32], from: reach_of(3) };
            let hello = PairHello { invite_id: Vec::new(), instance: NAMES[2].into(), soul_sha256: vec![9; 32], epoch_name: "atlas".into(), leads: false, link_port: 3347 };
            let mut outs = Vec::new();
            let node = town.nodes[0].as_mut().unwrap();
            node.candidate_link_up(now, wall, link, shown, None, &mut outs);
            node.link_frame(now, wall, link, frame_of(link_frame::Frame::PairHello(hello)), &mut outs);
            outs.iter().any(|out| matches!(out, Do::LinkSend { frame: LinkFrame { frame: Some(link_frame::Frame::SealedCharter(_)) }, .. }))
        };
        assert!(!ask(&mut town), "the third machine is heard: what asks in its name is handed nothing");
        town.stop(2);
        town.run(10_000);
        assert!(ask(&mut town), "once it is heard no longer, a machine that accepted is handed the charter it asks for");
    }

    /// A machine that accepted and was not reached when the epoch began is
    /// handed the charter by another member while its inviter is away.
    #[test]
    fn a_machine_that_accepted_is_handed_the_charter_by_another_member_while_its_inviter_is_away() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        for machine in 1..3 {
            town.control(machine, Control::Open(true)).unwrap();
        }
        let invite = (1..3).map(|machine| InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(machine).me().0.to_vec())) }).collect();
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        for machine in 1..3 {
            let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(machine).me().0.to_vec());
            town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
            town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        }
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for machine in 0..3 {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        // The third machine accepted and stops before the epoch begins; then the inviter goes away.
        town.stop(2);
        assert_eq!(town.control(0, Control::Start(true)).unwrap().0, "The epoch began.");
        town.run(5_000);
        town.stop(0);
        town.start(2);
        assert_eq!(town.phase(2), Phase::Invited, "it waits for the charter it accepted");
        town.run(HANDED_BACK_AFTER_MS + 30_000);
        assert!(town.node(2).member().is_some_and(|member| !member.is_recovering()), "the second machine handed it the charter");
        assert!(town.snapshot(2).epoch.is_some_and(|epoch| epoch.taken_back.is_none()), "an epoch it begins, not one it takes back");
    }

    /// A machine that accepted, was not reached when the epoch began and
    /// was removed since is handed nothing: its inviter calls it no more,
    /// and a member it asks tells it where that member stands. Both ways
    /// of handing looked at the charter's members, among which the machine
    /// still stands: it was handed the charter with every member's
    /// judgment and began the epoch, every member refused its calls, and
    /// it stayed a member in its own eyes until its operator voided (the
    /// second look at the swarm, 2026-12-17).
    #[test]
    fn a_machine_that_was_removed_before_it_joined_is_handed_no_charter() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        for machine in 1..3 {
            town.control(machine, Control::Open(true)).unwrap();
        }
        let invite = (1..3).map(|machine| InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(machine).me().0.to_vec())) }).collect();
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: None, invite })).unwrap();
        for machine in 1..3 {
            let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(machine).me().0.to_vec());
            town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
            town.control(machine, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        }
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, rationale: "Within what this soul allows.".into(), ..Clearance::default() };
        for machine in 0..3 {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        // The third machine accepted and stops before the epoch begins; its leader's operator then removes it.
        town.stop(2);
        assert_eq!(town.control(0, Control::Start(true)).unwrap().0, "The epoch began.");
        town.run(20_000);
        town.control(0, Control::Expel(crate::proto::ExpelMember { member: 2, reason: "it never came".into() })).unwrap();
        town.run(10_000);
        for member in 0..2 {
            assert!(!town.node(member).member().unwrap().state().current().is_member(2), "it was removed, as machine {member} holds it");
        }
        let sent = town.charters_sent.len();
        town.start(2);
        assert_eq!(town.phase(2), Phase::Invited, "it waits for the charter it accepted");
        town.run(HANDED_BACK_AFTER_MS + 60_000);
        assert!(town.node(2).member().is_none(), "it is handed nothing, and begins no epoch");
        assert_eq!(town.charters_sent.len(), sent, "no member sent it the charter: {:?}", town.charters_sent.iter().skip(sent).map(|(from, to, _)| (*from, *to)).collect::<Vec<_>>());
    }

    /// Two members of an epoch that were never paired with each other know
    /// where the other is reached for as long as the epoch lasts, heard or
    /// not. With the epoch put away nothing is left to call that member for.
    #[test]
    fn where_a_member_was_reached_goes_with_the_epoch_when_it_is_neither_paired_nor_heard() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let (leader, third) = (town.node(0).me(), town.node(2).me());
        town.stop(2);
        town.run(crate::lobby::FOUND_FOR_MS + 10_000);
        assert!(town.node(1).beacons.get(&third).is_none() && town.node(1).reach.contains_key(&third), "unheard, and a member still");
        town.control(0, Control::Void("done".into())).unwrap();
        town.run(5_000);
        town.control(1, Control::Dismiss(true)).unwrap();
        assert!(!town.node(1).reach.contains_key(&third) && town.node(1).reach.contains_key(&leader), "the one it is paired with stays");
        assert!(town.node(1).shown_at.keys().all(|fp| *fp == leader));
    }

    /// A machine that reads its own log back knows no more of its epoch
    /// than the charter says, which still names a member that was removed
    /// since. It hands that member nothing, and says no goodbye either: that
    /// would end the wait of a member that was not removed.
    #[test]
    fn a_machine_that_reads_its_log_back_neither_hands_a_charter_nor_says_goodbye() {
        let mut town = Town::formed(3);
        town.run(5_000);
        town.stop(2);
        town.run(10_000);
        let ask = |town: &mut Town| -> Vec<&'static str> {
            let (now, wall) = (Time(town.now), town.wall());
            let link = town.next_link;
            town.next_link += 1;
            let shown = Shown { leaf: fake::leaf(NAMES[2], 99), ca_certificate: fake::ca(NAMES[2]), exporter: vec![7; 32], from: reach_of(3) };
            let hello = PairHello { invite_id: Vec::new(), instance: NAMES[2].into(), soul_sha256: vec![9; 32], epoch_name: "atlas".into(), leads: false, link_port: 3347 };
            let mut outs = Vec::new();
            let node = town.nodes[1].as_mut().unwrap();
            node.candidate_link_up(now, wall, link, shown, None, &mut outs);
            node.link_frame(now, wall, link, frame_of(link_frame::Frame::PairHello(hello)), &mut outs);
            outs.iter()
                .filter_map(|out| match out {
                    Do::LinkSend { frame: LinkFrame { frame: Some(link_frame::Frame::SealedCharter(_)) }, .. } => Some("the charter"),
                    Do::LinkSend { frame: LinkFrame { frame: Some(link_frame::Frame::Bye(_)) }, .. } => Some("goodbye"),
                    Do::LinkClose { .. } => Some("closed"),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(ask(&mut town), ["the charter", "closed"], "a member that is away is handed it by any member");

        // The second machine loses its directory, takes the epoch back, and
        // reads its own log back while it hears nobody.
        let open = town.epoch_open(1);
        town.lose(1);
        town.name_epoch(1, &open);
        let mut waited = 0;
        while town.node(1).member().is_none() {
            assert!(waited < 2 * HANDED_BACK_AFTER_MS, "the first machine hands it the charter");
            town.run(100);
            waited += 100;
        }
        assert!(town.node(1).member().is_some_and(Member::is_recovering));
        assert_eq!(ask(&mut town), ["closed"]);
        town.run(60_000);
        assert!(town.node(1).member().is_some_and(|member| !member.is_recovering()));
        assert_eq!(ask(&mut town), ["the charter", "closed"], "and hands it over once its log is whole");
    }

    /// A member hands a charter back again at intervals that double, up
    /// to the absence time: a machine that does not take it (a release
    /// before this one, a brain that names no epoch) is not called every
    /// few seconds for good.
    #[test]
    fn a_charter_that_is_not_taken_is_handed_again_at_intervals_that_double() {
        let mut town = Town::formed(2);
        town.run(5_000);
        let lost_at = town.now;
        town.lose(1);
        town.run(HANDED_BACK_AFTER_MS + 800_000);
        let calls: Vec<u64> = town.candidate_calls.iter().filter(|(from, to, at)| *from == 0 && *to == 1 && *at > lost_at).map(|(_, _, at)| *at).collect();
        let waits: Vec<u64> = calls.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(waits.first(), Some(&HAND_EVERY_MS), "{waits:?}");
        for pair in waits.windows(2) {
            assert_eq!(pair[1], (2 * pair[0]).min(HANDED_BACK_AFTER_MS), "each wait twice the one before, up to the absence time: {waits:?}");
        }
        assert_eq!(waits.last(), Some(&HANDED_BACK_AFTER_MS), "the absence time is reached: {waits:?}");
        assert!(town.node(1).member().is_none(), "its brain names no epoch: it takes none");
    }

    /// The link between two members, made again: each end tells the
    /// other where the members are.
    fn link_again(town: &mut Town, a: usize, b: usize) {
        let link = town.links.iter().find(|(_, ends)| (ends.0, ends.1) == (a, b) || (ends.0, ends.1) == (b, a)).map(|(link, _)| *link).expect("the two are linked");
        town.drop_link(link);
        town.run(10_000);
        assert!(town.links.values().any(|ends| (ends.0, ends.1) == (a, b) || (ends.0, ends.1) == (b, a)), "linked again");
    }

    /// Where a member reached the others is told to each member it links
    /// with, and a scope is no part of it: a card of this machine means
    /// nothing on another.
    #[test]
    fn a_place_is_told_to_another_machine_without_this_machines_card() {
        let mut town = Town::formed(3);
        // Machine 0 hears machine 1 on a card of its own as well.
        town.heard_at.insert((1, 0), vec![reach_of(1), link_local(1, 3)]);
        town.run(4_000);
        let aspen = town.node(1).me();
        assert!(town.node(0).reach[&aspen].contains(&link_local(1, 3)), "held here with the card it was heard through");
        town.peers_told.clear();
        link_again(&mut town, 0, 2);
        let told: Vec<Endpoint> = town.peers_told.iter().filter(|(from, to, _)| (*from, *to) == (0, 2)).flat_map(|(_, _, peers)| peers.peers.iter().flat_map(|peer| peer.endpoints.clone())).collect();
        assert!(told.contains(&link_local(1, 0)), "the place, told: {told:?}");
        assert!(told.iter().all(|place| place.scope == 0), "no card: {told:?}");
    }

    /// A place a member told is kept after the places this machine found,
    /// without the card the member named; told at an address this machine
    /// found already, it changes nothing of it.
    #[test]
    fn a_place_another_machine_told_has_no_card_here_and_does_not_stand_over_one_found_here() {
        let mut town = Town::formed(3);
        town.heard_at.insert((1, 0), vec![reach_of(1), link_local(1, 3)]);
        town.run(4_000);
        let aspen = town.node(1).me();
        let (elsewhere, more) = (link_local(9, 8), [link_local(10, 8), link_local(11, 8)]);
        let link = town.links.iter().find(|(_, ends)| (ends.0, ends.1) == (0, 2) || (ends.0, ends.1) == (2, 0)).map(|(link, _)| *link).unwrap();
        let told = Peers { peers: vec![PeerEndpoints { member: 1, endpoints: vec![link_local(1, 7), elsewhere.clone(), more[0].clone(), more[1].clone()] }] };
        let (now, wall) = (Time(town.now), town.wall());
        let mut outs = Vec::new();
        town.nodes[0].as_mut().unwrap().link_frame(now, wall, link, frame_of(link_frame::Frame::Peers(told)), &mut outs);
        town.act(0, outs);
        let places = &town.node(0).reach[&aspen];
        assert_eq!(places[..2], [reach_of(1), link_local(1, 3)], "what was found here, first and with its card");
        assert_eq!(places[2..], [Endpoint { scope: 0, ..elsewhere }, Endpoint { scope: 0, ..more[0].clone() }], "places only told, after them, with no card, and four in all");
    }

    /// A place is an address and a port: reached through another card of
    /// this machine, it is the same place, and the four a machine keeps
    /// are four addresses.
    #[test]
    fn one_address_is_one_place_whatever_card_it_was_reached_through() {
        let mut town = Town::formed(2);
        let aspen = town.node(1).me();
        // Machine 1 is heard on one card of machine 0's after another.
        for card in [3, 4, 5, 6] {
            town.heard_at.insert((1, 0), vec![link_local(1, card)]);
            town.run(crate::lobby::SHOWN_WHILE_HEARD_MS + BEACON_EVERY_MS);
            assert_eq!(town.node(0).reach[&aspen][0], link_local(1, card), "shown, and reached, through card {card} now");
        }
        assert_eq!(town.node(0).reach[&aspen], [link_local(1, 6), reach_of(1)], "one place for the address, with the card it was reached through last");
        // Kept so: the store has one place for it.
        let kept = town.disks[0].reach.iter().find(|kept| kept.member == 1).expect("kept");
        assert_eq!(kept.endpoints, [link_local(1, 6), reach_of(1)]);
    }

    /// A machine heard on two families, each beacon once at each address
    /// and in either order, is shown at one address, the better, and is
    /// reached at both: the shown one first.
    #[test]
    fn a_machine_heard_on_two_families_is_shown_at_one_address_and_reached_at_both() {
        let mut town = Town::new(2);
        town.heard_at.insert((1, 0), vec![reach_of(1), link_local(1, 3)]);
        town.run(BEACON_EVERY_MS + 100);
        let aspen = town.node(1).me();
        let told = |town: &Town| town.watched[0].iter().filter(|event| matches!(&event.change, Some(Change::Peer(peer)) if peer.id == aspen.0)).count();
        let first = told(&town);
        assert!(first >= 1);
        town.run(60_000);
        assert_eq!(told(&town), first, "a minute of beacons in either order: nothing changed to tell");
        assert_eq!(town.snapshot(0).peers.iter().find(|peer| peer.id == aspen.0).and_then(|peer| peer.reach.clone()), Some(reach_of(1)));
        assert_eq!(town.node(0).reach[&aspen], [reach_of(1), link_local(1, 3)]);
    }

    /// The whole way through one node: machines find each other on the
    /// bus, an epoch is formed, each machine's store is handed its sealed
    /// charter, the members link up, the leader gives the bus its key, a
    /// task reaches the member it names, and the watchers were told each
    /// step.
    #[test]
    fn an_epoch_is_formed_and_runs_through_the_nodes() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        let found = town.snapshot(0);
        assert_eq!(Phase::try_from(found.phase), Ok(Phase::Idle));
        assert_eq!(found.peers.iter().map(|peer| (peer.name.as_str(), peer.reach.clone(), peer.known)).collect::<Vec<_>>(), [
            ("Aspen", Some(reach_of(1)), false),
            ("Cerulean", Some(reach_of(2)), false)
        ]);
        assert_eq!(found.can, ["form", "open"]);

        let mut town = Town::formed(3);
        for machine in 0..3 {
            assert!(town.disks[machine].sealed.is_some(), "machine {machine} stored the sealed charter");
            assert!(town.disks[machine].pending.is_none());
            assert!(town.trust_told[machine] >= 1, "the keys its links are verified to changed");
            assert_eq!(town.node(machine).pins().len(), 2);
        }
        town.run(4_000);
        for machine in 0..3 {
            let snapshot = town.snapshot(machine);
            assert_eq!(Phase::try_from(snapshot.phase), Ok(Phase::Running), "machine {machine}");
            let this = snapshot.this.unwrap();
            assert_eq!(Role::try_from(this.role), Ok(if machine == 0 { Role::Leader } else { Role::Member }));
            let epoch = snapshot.epoch.unwrap();
            assert_eq!((epoch.name.as_str(), epoch.leader, epoch.term, epoch.bound), ("atlas", 0, 1, 12));
            let links: Vec<MemberLink> = snapshot.members.iter().map(|row| MemberLink::try_from(row.link).unwrap()).collect();
            assert_eq!(links.iter().filter(|link| **link == MemberLink::Up).count(), 2, "machine {machine}: {links:?}");
            assert_eq!(links[machine], MemberLink::Own);
            assert!(snapshot.members.iter().all(|row| row.clearance.as_ref().is_some_and(|clearance| clearance.verdict == SoulVerdict::Allow as i32)));
            assert!(town.node(machine).member().unwrap().sealing().is_some(), "the bus has its key at {machine}");
            assert_eq!(snapshot.can, if machine == 0 { vec!["void", "pause", "expel"] } else { vec!["leave", "promote", "void", "pause"] });
        }
        // A member's operator holds its own instance's swarm turns: its
        // page offers to give them back, and the leader's is not asked.
        // With no brain there is nobody to hold or to free.
        for (report, phase, can) in [
            (Some(BrainReport { state: BrainState::Idle, paused: true, turns_this_hour: 0, forming_since_ms: 0 }), Phase::Suspended, vec!["leave", "promote", "void", "resume"]),
            (None, Phase::Suspended, vec!["leave", "promote", "void"]),
            (Some(BrainReport { state: BrainState::Idle, paused: false, turns_this_hour: 0, forming_since_ms: 0 }), Phase::Running, vec!["leave", "promote", "void", "pause"]),
        ] {
            let (now, wall) = (Time(town.now), town.wall());
            let mut outs = Vec::new();
            town.nodes[2].as_mut().unwrap().brain(report, now, wall, &mut outs);
            town.act(2, outs);
            town.run(100);
            let snapshot = town.snapshot(2);
            assert_eq!((Phase::try_from(snapshot.phase), &snapshot.can), (Ok(phase), &can.into_iter().map(str::to_string).collect::<Vec<_>>()));
            let told = town.watched[2].iter().rev().find_map(|event| match &event.change {
                Some(Change::Can(list)) => Some(list.can.clone()),
                _ => None,
            });
            assert_eq!(told, Some(snapshot.can), "a watcher is told when what may be done changes");
        }
        assert_eq!(town.snapshot(0).can, ["void", "pause", "expel"]);

        let task = town.send(0, frame::TASK, &[1], b"Compare the two archives.").unwrap();
        town.run(500);
        assert_eq!(town.delivered[1].iter().map(|delivery| (delivery.at, delivery.author.as_str())).collect::<Vec<_>>(), [(Some(task), "Embra")]);
        assert!(town.delivered[2].is_empty());
        let row = town.snapshot(2).wire.into_iter().find(|row| row.at == Some(task)).expect("every member's page shows it");
        assert_eq!((row.kind.as_str(), row.to.as_slice(), row.preview.as_slice(), row.work, row.refused.as_str()), ("task", &[1][..], &b"Compare the two archives."[..], true, ""));
        assert_eq!(town.send(1, frame::TASK, &[2], b"no").unwrap_err(), "the kind \"task\" is the leader's, and this instance does not lead");
        assert_eq!(town.control(1, Control::Open(true)).unwrap_err(), "this instance is in an epoch");

        // What a watcher that was there from the start was told is what a snapshot says now.
        let told_phases: Vec<Phase> = town.watched[1]
            .iter()
            .filter_map(|event| match &event.change {
                Some(Change::Epoch(change)) => Some(Phase::try_from(change.phase).unwrap()),
                _ => None,
            })
            .collect();
        assert!(told_phases.contains(&Phase::Invited) && told_phases.last() == Some(&Phase::Running), "{told_phases:?}");
        assert!(town.watched[1].iter().any(|event| matches!(&event.change, Some(Change::Paired(paired)) if paired.name == "Embra")));
        assert!(town.watched[1].iter().any(|event| matches!(&event.change, Some(Change::Charter(before)) if before.member == 1 && !before.leads)));
        let seqs: Vec<u64> = town.watched[1].iter().map(|event| event.seq).collect();
        assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "every change has the next number");
        assert_eq!(town.snapshot(1).seq, *seqs.last().unwrap());
    }

    /// A charter is handed to the brain after the line that says it is
    /// before this instance and after the list that says it can be
    /// accepted. The brain asks its soul about a charter only while the
    /// line holds it and the list offers the answer, and ends a judgment
    /// whose charter waits for none: told the other way round, a brain that
    /// was quick found no such charter before it and asked nobody.
    #[test]
    fn a_charter_is_told_after_the_line_that_holds_it() {
        let town = Town::formed(3);
        for (machine, watched) in town.watched.iter().enumerate() {
            let mut held: Option<Vec<u8>> = None;
            let mut can: Vec<String> = Vec::new();
            let mut told = 0;
            for event in watched {
                match &event.change {
                    Some(Change::Epoch(line)) => held = Some(line.charter.clone()),
                    Some(Change::Can(list)) => can.clone_from(&list.can),
                    Some(Change::Charter(before)) => {
                        told += 1;
                        assert!(can.iter().any(|word| word == "accept"), "machine {machine}: the list told last offers the answer: {can:?}");
                        assert_eq!(held.as_ref(), Some(&before.charter), "machine {machine}: the line told last holds the charter");
                    }
                    _ => {}
                }
            }
            assert_eq!(told, 1, "machine {machine} is told its charter once");
        }
    }

    /// A service that is restarted takes its epoch up from its store: the
    /// charter, the logs, what its brain acknowledged and where the
    /// members were reached. Work the brain did not acknowledge is handed
    /// over again; what it did is not.
    #[test]
    fn a_restarted_service_takes_its_epoch_up_from_its_store() {
        let mut town = Town::formed(3);
        town.run(4_000);
        let first = town.send(0, frame::TASK, &[1], b"first").unwrap();
        let second = town.send(0, frame::FINDING, &[], b"second").unwrap();
        town.run(500);
        let (now, wall) = (Time(town.now), town.wall());
        let mut outs = Vec::new();
        town.nodes[1].as_mut().unwrap().ack(second, &mut outs);
        town.act(1, outs);
        assert_eq!(town.node(1).owed().map(|owed| (owed.delivery)().at).collect::<Vec<_>>(), [Some(first)]);
        assert!(!town.disks[1].reach.is_empty(), "where the members are reached is kept");

        town.stop(1);
        town.delivered[1].clear();
        town.start(1);
        assert_eq!(town.phase(1), Phase::Running, "in its epoch from its first moment");
        town.run(4_000);
        assert_eq!(town.delivered[1].iter().map(|delivery| delivery.at).collect::<Vec<_>>(), [Some(first)], "owed again; the acknowledged one is not");
        let snapshot = town.snapshot(1);
        assert_eq!(snapshot.members.iter().filter(|row| row.link == MemberLink::Up as i32).count(), 2, "it called the members where they were reached");
        assert!(town.node(1).member().unwrap().sealing().is_some(), "and was handed the bus's key");
        let _ = (now, wall);
    }

    /// A service that starts again hands its brain what the brain read and
    /// did not acknowledge, and not what this machine answered: the report
    /// in its own log, which its store kept, says that work is done.
    #[test]
    fn a_service_started_again_hands_over_what_was_read_and_not_what_was_answered() {
        let mut town = Town::formed(3);
        town.run(4_000);
        let answered = town.send(0, frame::TASK, &[1], b"first").unwrap();
        let read = town.send(0, frame::TASK, &[1], b"second").unwrap();
        town.run(500);
        assert_eq!(town.node(1).owed().map(|owed| (owed.delivery)().at).collect::<Vec<_>>(), [Some(answered), Some(read)]);
        let (now, wall) = (Time(town.now), town.wall());
        let mut outs = Vec::new();
        let request = SendRequest { kind: frame::REPORT.to_string(), to: vec![0], re: Some(answered), payload: b"done".to_vec() };
        town.nodes[1].as_mut().unwrap().send(now, wall, request, &mut outs).unwrap();
        town.act(1, outs);
        town.run(500);

        town.stop(1);
        town.delivered[1].clear();
        town.start(1);
        town.run(4_000);
        assert_eq!(town.delivered[1].iter().map(|delivery| delivery.at).collect::<Vec<_>>(), [Some(read)], "owed again: what was read; not what was answered");
    }

    /// An epoch that ended stays, as the record, until the operator puts
    /// it away: then the machine is in none and can form or be invited
    /// again.
    #[test]
    fn an_epoch_that_ended_is_put_away_by_the_operator() {
        let mut town = Town::formed(2);
        town.run(4_000);
        assert_eq!(town.control(1, Control::Dismiss(true)).unwrap_err(), "the epoch has not ended: leave it, or void it");
        town.control(1, Control::Void("enough".into())).unwrap();
        town.run(1_000);
        for machine in 0..2 {
            let snapshot = town.snapshot(machine);
            assert_eq!(Phase::try_from(snapshot.phase), Ok(Phase::Ended));
            let epoch = snapshot.epoch.unwrap();
            assert_eq!((Outcome::try_from(epoch.end), epoch.reason.as_str()), (Ok(Outcome::Voided), "enough"));
            assert!(epoch.ended_ms >= WALL0);
            assert_eq!(snapshot.can, ["dismiss"]);
        }
        assert_eq!(town.control(0, Control::Dismiss(true)).unwrap().0, "The epoch is put away.");
        assert_eq!(town.phase(0), Phase::Idle);
        assert!(town.disks[0].sealed.is_none() && town.node(0).pins().is_empty());
        assert_eq!(town.snapshot(0).can, ["form", "open"]);
        // The machines know each other now: the next epoch needs no code and no open window.
        town.control(1, Control::Dismiss(true)).unwrap();
        town.run(BEACON_EVERY_MS);
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "second".into(), goal: "Again.".into(), bound: 6, frame: None, invite })).unwrap();
        let rows = town.snapshot(0).invitations;
        assert_eq!((rows.len(), InviteStanding::try_from(rows[0].standing)), (1, Ok(InviteStanding::Proposed)), "paired with no code, and the charter is proposed");
        // And it is before the invited machine, which answers it: the
        // proposal follows the pairing's last frame on the link.
        let rows = town.snapshot(1).invitations;
        assert_eq!((rows.len(), InviteStanding::try_from(rows[0].standing)), (1, Ok(InviteStanding::Proposed)));
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, ..Clearance::default() };
        town.answer(1, true, allow).unwrap();
    }

    /// The node says each epoch it put away to its lobby: what the store
    /// read at this start, and one the operator puts away while it runs. A
    /// charter that names such an epoch is refused where it is proposed, so
    /// that no epoch begins in the directory of one that was here before
    /// (the second look at the swarm, 2026-12-17). The simulated town draws
    /// its random bytes from the machine and the number of its start, so a
    /// machine that starts as it first did draws its first epoch's id again.
    #[test]
    fn an_epoch_that_was_put_away_is_begun_again_by_no_charter() {
        let refusal = "its charter is not one this machine can take: it names an epoch this machine held before and put away";
        let ended_and_put_away = || {
            let mut town = Town::formed(2);
            town.run(4_000);
            let id = Sealed::read(town.disks[1].sealed.as_ref().unwrap(), &FakeTrust).unwrap().view.epoch.0.to_vec();
            town.control(0, Control::Void("enough".into())).unwrap();
            town.run(1_000);
            for machine in 0..2 {
                town.control(machine, Control::Dismiss(true)).unwrap();
            }
            assert_eq!(town.disks[1].put_away, std::slice::from_ref(&id));
            (town, id)
        };
        // The first machine starts as it first did, on a directory that holds nothing, and forms again.
        let forms_again = |town: &mut Town| {
            town.stop(0);
            town.disks[0] = Disk::default();
            town.starts[0] = 0;
            town.start(0);
            town.run(BEACON_EVERY_MS);
            town.control(1, Control::Open(true)).unwrap();
            let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
            town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the three archives and say where they disagree.".into(), bound: 12, frame: None, invite })).unwrap();
            let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
            let _ = town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true }));
            let _ = town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true }));
            town.run(1_000);
        };

        // Put away while the service runs: the operator's dismissal says it.
        let (mut town, id) = ended_and_put_away();
        forms_again(&mut town);
        let rows = town.snapshot(0).invitations;
        assert_eq!(InviteStanding::try_from(rows[0].standing), Ok(InviteStanding::Failed), "{:?}", rows[0]);
        assert!(rows[0].why.ends_with(refusal), "{}", rows[0].why);
        assert_eq!(town.phase(1), Phase::Idle);
        assert!(town.disks[1].sealed.is_none() && town.disks[1].put_away == [id.clone()], "nothing of it is written");

        // Put away before this start: the store's record says it.
        let (mut town, id) = ended_and_put_away();
        town.stop(1);
        town.start(1);
        forms_again(&mut town);
        let rows = town.snapshot(0).invitations;
        assert_eq!(InviteStanding::try_from(rows[0].standing), Ok(InviteStanding::Failed), "{:?}", rows[0]);
        assert!(rows[0].why.ends_with(refusal), "{}", rows[0].why);
        assert!(town.disks[1].sealed.is_none() && town.disks[1].put_away == [id]);

        // The machine that formed it holds it too, and forms nothing under its id.
        let (mut town, _) = ended_and_put_away();
        town.stop(0);
        town.starts[0] = 0;
        town.start(0);
        town.run(BEACON_EVERY_MS);
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        let form = FormEpoch { name: "atlas".into(), goal: "Again.".into(), bound: 6, frame: None, invite };
        assert_eq!(town.control(0, Control::Form(form)).unwrap_err(), "the id drawn for the epoch is one this machine held before: nothing is formed");
    }

    /// Where a machine was heard is kept while it is heard, while it is a
    /// member of this machine's epoch, and while the two are paired: a
    /// place was kept for every key a beacon ever named, so a host on the
    /// segment that names key after key grew the table for as long as the
    /// service ran (the second look at the swarm, 2026-12-17).
    #[test]
    fn where_a_machine_was_heard_is_forgotten_with_it() {
        // Machines in no epoch, never paired: heard, then gone.
        let lost = crate::lobby::FOUND_FOR_MS + crate::lobby::SHOWN_WHILE_HEARD_MS + BEACON_EVERY_MS * 2;
        let mut town = Town::new(4);
        town.run(BEACON_EVERY_MS * 2);
        assert_eq!(town.node(0).reach.len(), 3);
        for machine in 1..4 {
            town.stop(machine);
        }
        town.run(lost);
        assert!(town.node(0).reach.is_empty(), "{:?}", town.node(0).reach.keys().collect::<Vec<_>>());
        // A member of its epoch that is not heard is still dialled where it
        // was: one the machine is not paired with too (two invited machines
        // are members of one epoch and were never paired with each other).
        let mut town = Town::formed_among(4, 3);
        town.run(4_000);
        let (leader, fellow, outsider) = (town.node(0).me(), town.node(2).me(), town.node(3).me());
        assert!(!town.node(1).lobby.knows(&fellow), "the two invited machines are not paired");
        for fp in [&leader, &fellow, &outsider] {
            assert!(town.node(1).reach.contains_key(fp));
        }
        town.stop(2);
        town.stop(3);
        town.run(lost);
        assert!(town.node(1).reach.contains_key(&fellow), "a member's place is kept");
        assert!(!town.node(1).reach.contains_key(&outsider), "a machine that is neither a member nor paired is forgotten");
        // And a machine it was paired with, once the epoch is put away: it is no member then.
        town.control(0, Control::Void("enough".into())).unwrap();
        town.run(1_000);
        town.control(1, Control::Dismiss(true)).unwrap();
        town.run(BEACON_EVERY_MS);
        assert!(town.node(1).run.is_none() && town.node(1).lobby.knows(&leader));
        town.stop(0);
        town.run(lost);
        assert!(town.node(1).reach.contains_key(&leader), "a machine it is paired with is called where it was");
    }

    /// The node runs under the name and the soul's seal its brain says, once
    /// it is in no epoch: in one it is what the charter says, and what is
    /// being formed goes on as it began. It kept those of its start: a
    /// machine whose soul was sealed again while its service ran attested
    /// the earlier seal in its next epoch (the second look at the swarm,
    /// 2026-12-17).
    #[test]
    fn the_next_epoch_is_formed_under_the_name_and_seal_the_brain_says_now() {
        let seal_of = |town: &Town, holder: usize, member: usize| -> (String, Vec<u8>) {
            let sealed = Sealed::read(town.disks[holder].sealed.as_ref().unwrap(), &FakeTrust).unwrap();
            let row = &sealed.view.charter.members[sealed.view.index_of(&town.node(member).me()).unwrap()];
            (row.instance.clone(), row.soul_sha256.clone())
        };
        let mut town = Town::formed(2);
        town.run(4_000);
        let (was_called, sealed_then) = seal_of(&town, 0, 1);
        // Its soul is sealed again while the epoch runs: the epoch's charter is as it was.
        town.nodes[1].as_mut().unwrap().brain_is("Aspen-2".into(), vec![42; 32]);
        town.run(2_000);
        assert_eq!(seal_of(&town, 0, 1), (was_called.clone(), sealed_then.clone()));
        assert_eq!(town.snapshot(1).this.unwrap().name, was_called, "in its epoch it is what the charter calls it");
        assert_eq!((town.node(1).machine.instance.as_str(), &town.node(1).machine.soul_sha256), (was_called.as_str(), &sealed_then), "and it runs under the charter's name and seal");
        town.control(0, Control::Void("enough".into())).unwrap();
        town.run(1_000);
        for machine in 0..2 {
            town.control(machine, Control::Dismiss(true)).unwrap();
        }
        town.run(BEACON_EVERY_MS);
        assert_eq!(town.snapshot(1).this.unwrap().name, "Aspen-2", "in no epoch it is what its brain says");
        // The next epoch is formed with it under the new name and seal.
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "second".into(), goal: "Again.".into(), bound: 6, frame: None, invite })).unwrap();
        // What is being formed goes on as it began, whatever the brain says meanwhile.
        assert_eq!(town.snapshot(1).invitations.len(), 1, "the invitation is before it");
        // The machine that knows it under its earlier name asks its operator to compare the code, and both show it.
        let (there, here) = (town.snapshot(0).invitations[0].clone(), town.snapshot(1).invitations[0].clone());
        assert!(there.asks_code && !here.asks_code && there.code.len() == 6 && there.code == here.code, "{there:?} {here:?}");
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: there.peer, same: true })).unwrap();
        town.nodes[1].as_mut().unwrap().brain_is("Aspen-3".into(), vec![43; 32]);
        town.run(1_000);
        assert_eq!((town.node(1).machine.instance.as_str(), &town.node(1).machine.soul_sha256), ("Aspen-2", &vec![42; 32]), "it answers under the name it was invited by");
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, ..Clearance::default() };
        for machine in 0..2 {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        town.control(0, Control::Start(true)).unwrap();
        town.run(4_000);
        assert_eq!(seal_of(&town, 1, 1), ("Aspen-2".to_string(), vec![42; 32]), "the seal its soul had when the epoch was formed");
        assert_ne!(sealed_then, vec![42; 32]);
        // That epoch over and put away, it is what its brain said last.
        town.control(0, Control::Void("enough".into())).unwrap();
        town.run(1_000);
        town.control(1, Control::Dismiss(true)).unwrap();
        town.run(BEACON_EVERY_MS);
        assert_eq!(town.snapshot(1).this.unwrap().name, "Aspen-3");
    }

    /// A stored epoch that is not this machine's any more (the charter
    /// names another CA key at its place: the machine's CA was made again)
    /// is left where it is, and the node is in no epoch. It still holds
    /// that epoch and every epoch the store listed as put away: the node
    /// made in its place started from nothing and knew none of them, so an
    /// epoch that was put away could be taken back, and a charter could
    /// name one again (the second look at the swarm, 2026-12-17).
    #[test]
    fn a_stored_epoch_that_cannot_be_taken_up_is_held_as_put_away() {
        let town = Town::formed(2);
        let sealed = town.disks[1].sealed.clone().unwrap();
        let epoch = Sealed::read(&sealed, &FakeTrust).unwrap().view.epoch.0.to_vec();
        let earlier = vec![0x5a; 16];
        // The machine that was the member, under another CA key.
        let me = Machine { instance: NAMES[3].to_string(), ca_certificate: fake::ca(NAMES[3]), soul_sha256: vec![10; 32], release: "0.33.0".to_string(), build: crate::builds::TEST_BUILD.to_string(), link_port: 3347 };
        let parts = || Parts { trust: Arc::new(FakeTrust), leaf: Arc::new(FakeLeaf(fake::leaf(NAMES[3], 9))), entropy: Box::new(|| Box::new(Rng(77))), ledger: false };
        let stored = || Stored { sealed: Some(sealed.clone()), logs: town.disks[1].logs.clone(), put_away: vec![earlier.clone()], ..Stored::default() };
        assert!(Node::new(me.clone(), StartId(9), [9; 32], parts(), stored(), Time(0), WALL0).is_err(), "the stored epoch is not this machine's");

        let Made { node, not_taken_up: why, .. } = Node::new_or_in_none(me.clone(), StartId(9), [9; 32], parts, stored(), Time(0), WALL0).ok().unwrap();
        assert!(why.is_some_and(|why| !why.is_empty()), "why the epoch was not taken up");
        assert!(node.run.is_none(), "the instance is in no epoch");
        for id in [&earlier, &epoch] {
            assert!(node.put_away.contains(id) && node.lobby.was_held(id), "held, and not begun again: {id:?}");
        }
        // An epoch that is taken up is held as before, and nothing is added.
        let member = Machine { instance: NAMES[1].to_string(), ca_certificate: fake::ca(NAMES[1]), soul_sha256: vec![8; 32], release: "0.33.0".to_string(), build: crate::builds::TEST_BUILD.to_string(), link_port: 3347 };
        let parts = || Parts { trust: Arc::new(FakeTrust), leaf: Arc::new(FakeLeaf(fake::leaf(NAMES[1], 9))), entropy: Box::new(|| Box::new(Rng(78))), ledger: false };
        let Made { node, not_taken_up: why, .. } = Node::new_or_in_none(member, StartId(9), [9; 32], parts, stored(), Time(0), WALL0).ok().unwrap();
        assert!(why.is_none() && node.run.is_some());
        assert!(node.put_away.contains(&earlier) && !node.put_away.contains(&epoch));
        // A machine whose own CA certificate does not read has no node at all.
        let unread = Machine { ca_certificate: vec![1, 2, 3], ..me };
        assert!(Node::new_or_in_none(unread, StartId(9), [9; 32], parts, Stored::default(), Time(0), WALL0).is_err());
    }

    /// An epoch's machines all run one build (`builds`). A member that
    /// starts on another build than its epoch's takes no part in it: it is
    /// in no epoch, says why on its own line, and writes nothing of it, so
    /// a start on the epoch's build takes it up again as it was. Its
    /// operator puts it away with a dismissal: the store names it its epoch
    /// no longer. A machine that does not know its own build takes up
    /// nothing, and no machine takes back a charter of another build.
    #[test]
    fn a_start_on_another_build_takes_no_part_in_its_epoch_and_a_start_on_its_own_takes_it_up() {
        let town = Town::formed(2);
        let sealed = town.disks[1].sealed.clone().unwrap();
        let read = Sealed::read(&sealed, &FakeTrust).unwrap();
        let epoch = read.view.epoch.0.to_vec();
        let member = |build: &str| Machine { instance: NAMES[1].to_string(), ca_certificate: fake::ca(NAMES[1]), soul_sha256: vec![8; 32], release: "0.33.0".to_string(), build: build.to_string(), link_port: 3347 };
        let parts = || Parts { trust: Arc::new(FakeTrust), leaf: Arc::new(FakeLeaf(fake::leaf(NAMES[1], 9))), entropy: Box::new(|| Box::new(Rng(78))), ledger: false };
        let stored = || Stored { sealed: Some(sealed.clone()), logs: town.disks[1].logs.clone(), ..Stored::default() };
        let later = "0.37.0-phase2 ffffffffff";
        let Made { mut node, outs, not_taken_up: why } = Node::new_or_in_none(member(later), StartId(9), [9; 32], parts, stored(), Time(0), WALL0).ok().unwrap();
        let held = builds::held_apart(builds::TEST_BUILD, later);
        assert_eq!(why.as_deref(), Some(held.as_str()));
        assert!(node.run.is_none() && node.put_away.contains(&epoch), "in no epoch, and the epoch is held apart");
        assert!(!outs.iter().any(|done| matches!(done, Do::Persist { .. } | Do::Seal(_) | Do::SealAgain { .. } | Do::Closed | Do::Settled { .. })), "nothing of it is written: {outs:?}");
        let this = node.snapshot(Time(0), WALL0).this.unwrap();
        assert_eq!((this.build.as_str(), this.not_taken_up.as_str()), (later, held.as_str()), "its operator is told");
        // A start on the epoch's build takes it up again.
        let Made { node: again, not_taken_up: why, .. } = Node::new_or_in_none(member(builds::TEST_BUILD), StartId(10), [9; 32], parts, stored(), Time(0), WALL0).ok().unwrap();
        assert!(why.is_none() && again.run.is_some());
        assert!(again.snapshot(Time(0), WALL0).this.unwrap().not_taken_up.is_empty());
        // A machine that does not know its own build takes up nothing.
        let Made { node: unknown, not_taken_up: why, .. } = Node::new_or_in_none(member(""), StartId(11), [9; 32], parts, stored(), Time(0), WALL0).ok().unwrap();
        assert!(unknown.run.is_none() && why.is_some_and(|why| why.contains(builds::UNKNOWN)));
        // Its operator puts it away.
        let mut outs = Vec::new();
        let (said, _) = node.control(Time(1), WALL0, ControlRequest { control: Some(Control::Dismiss(true)) }, &mut outs).unwrap();
        assert_eq!(said, "The epoch this machine held apart is put away: no start takes it up again.");
        assert!(outs.iter().any(|done| matches!(done, Do::Closed)), "the store names it its epoch no longer");
        assert!(node.snapshot(Time(1), WALL0).this.unwrap().not_taken_up.is_empty());
        assert!(node.control(Time(2), WALL0, ControlRequest { control: Some(Control::Dismiss(true)) }, &mut Vec::new()).is_err(), "nothing is left to put away");
        // A machine whose swarm directory was lost takes back no charter of
        // another build, and one of its own build as before.
        let leader = read.view.fps[0];
        for (build, taken) in [(later, false), (builds::TEST_BUILD, true)] {
            let (mut lost, _) = Node::new(member(build), StartId(12), [9; 32], parts(), Stored::default(), Time(0), WALL0).unwrap();
            lost.named = epoch[..6].to_vec();
            assert_eq!(lost.taken_back_from(&leader, &sealed).is_some(), taken, "{build}");
        }
    }

    /// The sealed charter names the members, the goal and what each soul
    /// said of it: a member hands it to a machine that accepted and to no
    /// other. A machine that calls a member of an epoch it is not in is
    /// told that the instance is in one, and nothing else.
    #[test]
    fn a_machine_that_is_no_member_is_handed_nothing_of_an_epoch() {
        let mut town = Town::new(3);
        town.run(BEACON_EVERY_MS);
        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "A goal.".into(), bound: 12, frame: None, invite })).unwrap();
        let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
        town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader.clone(), same: true })).unwrap();
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, ..Clearance::default() };
        for machine in 0..2 {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        town.control(0, Control::Start(true)).unwrap();
        town.run(4_000);
        assert_eq!((town.phase(0), town.phase(2)), (Phase::Running, Phase::Idle));

        // The third machine invites a member of that epoch.
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(leader)) }];
        town.control(2, Control::Form(FormEpoch { name: "other".into(), goal: "Another goal.".into(), bound: 6, frame: None, invite })).unwrap();
        let told: Vec<String> = town.watched[2]
            .iter()
            .filter_map(|event| match &event.change {
                Some(Change::Invitation(row)) if row.standing == InviteStanding::Failed as i32 => Some(row.why.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(told, ["the other machine ended it, saying: this instance is in an epoch"]);
        assert_eq!(town.phase(2), Phase::Idle);
        assert_eq!(town.snapshot(2).note, "no machine that was invited could be paired (the other machine ended it, saying: this instance is in an epoch)");
        assert!(town.disks[2].sealed.is_none() && town.snapshot(2).charter.is_empty());
    }

    /// A member of an epoch that is over forms another and calls a machine
    /// that still holds the old one: it is told so, in a sentence its
    /// operator reads, and the machine that was called keeps what it
    /// holds. Handed the old epoch's sealed charter, as a member that asks
    /// for it is, it called again for as long as its operator waited, and
    /// neither operator was told why (found on three machines).
    #[test]
    fn a_member_that_forms_another_epoch_is_told_that_the_old_one_is_still_held() {
        let mut town = Town::formed(2);
        town.run(4_000);
        town.control(1, Control::Void("enough".into())).unwrap();
        town.run(1_000);
        town.control(0, Control::Dismiss(true)).unwrap();
        town.run(BEACON_EVERY_MS);
        assert_eq!((town.phase(0), town.phase(1)), (Phase::Idle, Phase::Ended));
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "second".into(), goal: "Again.".into(), bound: 6, frame: None, invite })).unwrap();
        town.run(4_000);
        let told: Vec<String> = town.watched[0]
            .iter()
            .filter_map(|event| match &event.change {
                Some(Change::Invitation(row)) if row.standing == InviteStanding::Failed as i32 => Some(row.why.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(told, [format!("the other machine ended it, saying: {OVER_AND_NOT_PUT_AWAY}")]);
        assert_eq!(town.phase(0), Phase::Idle, "nothing is left being formed");
        assert_eq!(town.snapshot(0).note, format!("no machine that was invited could be paired (the other machine ended it, saying: {OVER_AND_NOT_PUT_AWAY})"), "and the note says why");
        let held = town.snapshot(1);
        assert_eq!(Phase::try_from(held.phase), Ok(Phase::Ended), "the old epoch stays until its operator puts it away");
        assert_eq!(held.epoch.unwrap().name, "atlas");

        // Put away, the machine takes the next invitation, with no code and no open window.
        town.control(1, Control::Dismiss(true)).unwrap();
        town.run(BEACON_EVERY_MS);
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "second".into(), goal: "Again.".into(), bound: 6, frame: None, invite })).unwrap();
        town.run(4_000);
        assert_eq!((town.phase(0), town.phase(1)), (Phase::Forming, Phase::Invited));
    }

    /// An epoch that was over is over after the service starts again,
    /// whoever is left to say so. A machine learns how far its leader's
    /// log is settled from pulses, and the leader from who holds it: the
    /// store keeps that mark, and a start takes it up. Without it a
    /// machine that started again was back at its charter, and an epoch
    /// its leader had declared over ran again there: for good once the
    /// others had put it away, with a member's console held for it (found
    /// on three machines).
    #[test]
    fn an_epoch_that_was_over_is_over_after_a_restart_with_nobody_left_to_say_so() {
        // The machine that starts again: a member, then the leader that declared the end.
        for holder in [2, 0] {
            let mut town = Town::formed(3);
            town.run(4_000);
            town.control(0, Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: "Every archive is mapped.".into(), ..Default::default() })).unwrap();
            let declared_ms = town.wall();
            town.run(2_000);
            for machine in 0..3 {
                assert_eq!(town.phase(machine), Phase::Ended, "machine {machine}");
                assert!(town.disks[machine].settled.is_some_and(|(term, mark)| term == 1 && mark > 0), "machine {machine}: its store was handed what is settled");
                assert_eq!(town.snapshot(machine).epoch.unwrap().ended_ms, declared_ms, "machine {machine}: it ended when its end was written");
            }
            for machine in (0..3).filter(|machine| *machine != holder) {
                town.control(machine, Control::Dismiss(true)).unwrap();
            }
            town.stop(holder);
            town.start(holder);
            assert_eq!(town.phase(holder), Phase::Ended, "machine {holder}: over from its first moment");
            town.run(30_000);
            let snapshot = town.snapshot(holder);
            assert_eq!(Phase::try_from(snapshot.phase), Ok(Phase::Ended), "machine {holder}: and nobody had to say so");
            let epoch = snapshot.epoch.unwrap();
            assert_eq!((Outcome::try_from(epoch.end), epoch.reason.as_str()), (Ok(Outcome::Satisfied), "Every archive is mapped."));
            assert_eq!(epoch.ended_ms, declared_ms, "machine {holder}: and it ended when it did, not when the service started again");
            assert_eq!(snapshot.can, ["dismiss"]);
            assert_eq!(town.control(holder, Control::Dismiss(true)).unwrap().0, "The epoch is put away.");
            assert_eq!(town.phase(holder), Phase::Idle);
        }
    }

    /// A machine its leader removed is no member after every machine
    /// started again: it knows so itself, and the machines that remain do
    /// not verify a link to its key for a moment. Back at the charter,
    /// each of them took it for a member until the removal was settled a
    /// second time: its links were taken, and it was handed the bus's next
    /// key and whatever of the logs it asked for.
    #[test]
    fn a_machine_that_was_removed_is_no_member_after_every_machine_started_again() {
        let mut town = Town::formed(3);
        town.run(4_000);
        town.control(0, Control::Expel(ExpelMember { member: 2, reason: "enough".into() })).unwrap();
        town.run(4_000);
        assert_eq!((town.phase(0), town.phase(1), town.phase(2)), (Phase::Running, Phase::Running, Phase::Ended));
        let pinned = |town: &Town, machine: usize| town.node(machine).pins().into_iter().map(|(member, _)| member).collect::<Vec<_>>();
        assert_eq!((pinned(&town, 0), pinned(&town, 1)), (vec![1], vec![0]));

        for machine in 0..3 {
            town.stop(machine);
        }
        for machine in 0..3 {
            town.start(machine);
            assert_eq!(town.phase(machine), if machine == 2 { Phase::Ended } else { Phase::Running }, "machine {machine}: where it stood, from its first moment");
        }
        assert_eq!((pinned(&town, 0), pinned(&town, 1)), (vec![1], vec![0]), "no link is verified to the removed machine's key");
        town.run(8_000);
        assert_eq!((town.phase(0), town.phase(1), town.phase(2)), (Phase::Running, Phase::Running, Phase::Ended));
        assert_eq!((pinned(&town, 0), pinned(&town, 1)), (vec![1], vec![0]));
        for machine in 0..2 {
            let snapshot = town.snapshot(machine);
            assert_eq!(snapshot.members.iter().filter(|row| row.link == MemberLink::Up as i32).count(), 1, "machine {machine}: the two that remain found each other");
            assert!(town.node(machine).member().unwrap().sealing().is_some(), "machine {machine}: and the bus has a key again");
        }
        assert!(town.node(2).member().unwrap().sealing().is_none(), "the removed machine holds no key of the bus");

        // Alone, with nobody left to tell it: it is no member all the same.
        town.stop(0);
        town.stop(1);
        town.stop(2);
        town.start(2);
        assert_eq!(town.phase(2), Phase::Ended);
        town.run(30_000);
        assert_eq!((town.phase(2), town.snapshot(2).can), (Phase::Ended, vec!["dismiss".to_string()]));
    }

    /// The operator's word ends an epoch on its own machine, whatever
    /// that machine has yet to learn. A machine that starts again with a
    /// store that kept nothing of what was settled (one from before it
    /// kept that, or the moment before a power cut) is back at its
    /// charter, and with nobody left to tell it, it stays there. What it
    /// wrote itself before is of a later state than it holds now, and its
    /// log is read in its order: the void its operator types stood behind
    /// those entries for good, the epoch ran on, and nothing put it away
    /// (found on three machines).
    #[test]
    fn an_operators_void_ends_the_epoch_on_a_machine_that_is_behind_with_nobody_left() {
        let mut town = Town::formed(3);
        town.run(4_000);
        town.send(2, frame::FINDING, &[], b"What the third archive holds.").unwrap();
        town.run(1_000);
        town.control(0, Control::Declare(Declare { outcome: Outcome::Satisfied as i32, note: "Every archive is mapped.".into(), ..Default::default() })).unwrap();
        town.run(2_000);
        assert_eq!(town.phase(2), Phase::Ended);
        town.control(0, Control::Dismiss(true)).unwrap();
        town.control(1, Control::Dismiss(true)).unwrap();
        town.stop(2);
        town.disks[2].settled = None;
        town.start(2);
        town.run(crate::time::REJOIN_WAIT_MS + 2_000);
        assert_eq!((town.phase(2), town.snapshot(2).can), (Phase::Running, vec!["leave".to_string(), "promote".to_string(), "void".to_string(), "pause".to_string()]), "back at its charter, it takes the epoch for running");
        assert_eq!(town.control(2, Control::Dismiss(true)).unwrap_err(), "the epoch has not ended: leave it, or void it");

        town.control(2, Control::Void("enough".into())).unwrap();
        town.run(1_000);
        let snapshot = town.snapshot(2);
        assert_eq!(Phase::try_from(snapshot.phase), Ok(Phase::Ended), "its operator's word ended it here");
        assert_eq!(Outcome::try_from(snapshot.epoch.unwrap().end), Ok(Outcome::Voided));
        assert_eq!(snapshot.can, ["dismiss"]);
        assert_eq!(town.control(2, Control::Dismiss(true)).unwrap().0, "The epoch is put away.");
        assert_eq!(town.phase(2), Phase::Idle);
    }

    /// What is read ahead of its place is a void this machine's state
    /// takes for in effect, as one read in its place is. A void its
    /// operator typed earlier, under more of the leader's log than a
    /// start that kept nothing holds now, waits like the entries before
    /// it; the one the operator types then is of the state the machine
    /// is in, and ends the epoch on it.
    #[test]
    fn a_void_read_ahead_of_its_place_is_one_this_state_takes_for_in_effect() {
        let mut town = Town::formed(3);
        town.run(4_000);
        town.send(2, frame::FINDING, &[], b"What the third archive holds.").unwrap();
        town.run(1_000);
        town.control(2, Control::Void("enough".into())).unwrap();
        town.run(2_000);
        assert_eq!((town.phase(0), town.phase(2)), (Phase::Ended, Phase::Ended));
        town.control(0, Control::Dismiss(true)).unwrap();
        town.control(1, Control::Dismiss(true)).unwrap();
        town.stop(2);
        town.disks[2].settled = None;
        town.start(2);
        town.run(crate::time::REJOIN_WAIT_MS + 2_000);
        assert_eq!(town.phase(2), Phase::Running, "the void of before waits behind what was written before it");
        town.control(2, Control::Void("enough, again".into())).unwrap();
        town.run(1_000);
        assert_eq!((town.phase(2), town.snapshot(2).can), (Phase::Ended, vec!["dismiss".to_string()]));
    }

    /// That word is its own machine's alone. Another member holds the
    /// entry in its author's log and reads it where that log's order has
    /// it, by the state it knows then: while an entry before it waits for
    /// more of the leader's log, the void ends nothing there.
    #[test]
    fn a_void_ends_nothing_ahead_of_its_place_on_another_machine() {
        let mut town = Town::formed(3);
        town.run(4_000);
        town.send(2, frame::FINDING, &[], b"What the third archive holds.").unwrap();
        town.run(2_000);

        // Two members start again with stores that kept nothing of what
        // was settled, and the leader stays away: both are back at the
        // charter, and what the third wrote before is of a later state.
        for machine in 0..3 {
            town.stop(machine);
        }
        for machine in [1, 2] {
            town.disks[machine].settled = None;
            town.start(machine);
        }
        town.run(crate::time::REJOIN_WAIT_MS + 4_000);
        assert_eq!((town.phase(1), town.phase(2)), (Phase::Running, Phase::Running));
        town.control(2, Control::Void("enough of it".into())).unwrap();
        town.run(4_000);
        assert_eq!(town.phase(2), Phase::Ended, "its own operator's word, on its own machine");
        assert_eq!(town.node(1).member().unwrap().heads()[2], town.node(2).member().unwrap().heads()[2], "the other member holds the entry");
        assert_eq!(town.phase(1), Phase::Running, "and reads it in its place: it has ended nothing there yet");

        // The leader is back and says what is settled: the entries before
        // the void are read, then the void, and the epoch is over for all.
        town.start(0);
        town.run(6_000);
        assert_eq!((town.phase(0), town.phase(1)), (Phase::Ended, Phase::Ended));
        assert_eq!(Outcome::try_from(town.snapshot(1).epoch.unwrap().end), Ok(Outcome::Voided));
    }

    /// A member's row says how far its clock is from this machine's, in
    /// whole minutes toward zero, and nothing within a minute; and nothing
    /// of a member that is not heard.
    /// A call to a member that failed on its certificate's dates, by this
    /// machine's clock, is said on that member's row: one of the two
    /// clocks is off. Once a link to it is made, the row says it no more.
    #[test]
    fn a_call_refused_for_a_certificates_dates_is_said_on_that_members_row() {
        let mut town = Town::formed(3);
        town.run(5_000);
        let row = |town: &Town| town.snapshot(0).members.iter().find(|row| row.member == 2).map(|row| row.dates_refused);
        assert_eq!(row(&town), Some(false));
        town.nodes[0].as_mut().unwrap().dial_failed(DialTo::Member(2), Some(reach_of(2)), true);
        assert_eq!(row(&town), Some(true));
        town.nodes[0].as_mut().unwrap().dial_failed(DialTo::Member(2), None, false);
        assert_eq!(row(&town), Some(false), "a call that failed for another reason says nothing of the dates");
        town.nodes[0].as_mut().unwrap().dial_failed(DialTo::Member(2), Some(reach_of(2)), true);
        let links: Vec<LinkId> = town.links.iter().filter(|(_, ends)| ((ends.0, ends.1) == (0, 2) || (ends.0, ends.1) == (2, 0)) && ends.2).map(|(link, _)| *link).collect();
        for link in links {
            town.drop_link(link);
        }
        town.run(10_000);
        assert_eq!(row(&town), Some(false), "a link was made again");
    }

    #[test]
    fn a_members_row_says_its_clock_in_whole_minutes_and_nothing_within_one() {
        let mut town = Town::formed(3);
        town.skews[1] = 220_000;
        town.skews[2] = -30_000;
        town.run(4_000);
        let minutes = |town: &Town, machine: usize| town.snapshot(machine).members.iter().map(|row| row.clock_ahead_min).collect::<Vec<_>>();
        assert_eq!(minutes(&town, 0), [0, 3, 0], "3 min 40 s ahead is 3 min; 30 s behind is nothing");
        assert_eq!(minutes(&town, 1), [-3, 0, -4]);
        assert_eq!(minutes(&town, 2), [0, 4, 0]);
        town.stop(1);
        town.run(5_000);
        assert_eq!(minutes(&town, 0), [0, 0, 0], "a member that is not heard says nothing of its clock");
    }

    /// A clock that sits on a minute's edge tells the watchers once: the
    /// minute told stands until the difference is a margin past the
    /// measurements that give it, both ways.
    #[test]
    fn a_clock_on_a_minutes_edge_tells_the_watchers_once() {
        let mut town = Town::formed(2);
        town.run(4_000);
        let told = |town: &Town| -> Vec<i32> {
            town.watched[0].iter().filter_map(|event| match &event.change {
                Some(Change::Member(row)) if row.member == 1 => Some(row.clock_ahead_min),
                _ => None,
            }).collect()
        };
        let before = told(&town).len();
        for (skew, minute) in [(61_000, 0), (66_000, 1), (59_000, 1), (61_000, 1), (56_000, 1), (54_000, 0), (63_000, 0), (66_000, 1), (-61_000, -1), (-56_000, -1), (-54_000, 0)] {
            town.skews[1] = skew;
            town.run(2_000);
            assert_eq!(town.snapshot(0).members[1].clock_ahead_min, minute, "a clock {skew} ms ahead");
        }
        assert_eq!(told(&town)[before..], [1, 0, 1, -1, 0], "each minute told once");
    }

    #[test]
    fn a_clocks_minute_stands_within_its_margin() {
        for (ahead, told, minute) in [
            (0, 0, 0), (59_999, 0, 0), (64_999, 0, 0), (65_000, 0, 1), (-64_999, 0, 0), (-65_000, 0, -1),
            (60_000, 1, 1), (55_000, 1, 1), (54_999, 1, 0), (124_999, 1, 1), (125_000, 1, 2),
            (-60_000, -1, -1), (-55_000, -1, -1), (-54_999, -1, 0), (-124_999, -1, -1), (-125_000, -1, -2),
            (220_000, 0, 3), (-220_000, 0, -3), (i64::MAX, 0, i32::MAX), (i64::MIN, 0, i32::MIN),
        ] {
            assert_eq!(clock_minutes(ahead, told), minute, "{ahead} ms ahead, {told} told");
        }
    }

    #[test]
    fn the_store_is_handed_what_is_settled_when_it_rose_and_never_an_earlier_terms_word() {
        assert!(rose((0, 0), (1, 3)), "the first word");
        assert!(rose((1, 3), (1, 4)) && !rose((1, 4), (1, 4)) && !rose((1, 4), (1, 3)), "within a term it only rises");
        assert!(rose((1, 9), (2, 1)), "a later term's word stands over an earlier one's");
        assert!(!rose((2, 1), (1, 12)), "and an earlier term's never over a later one's");
        assert!(!rose((1, 9), (2, 0)), "a term in which nothing is settled yet says nothing");
    }

    /// A machine that accepted and was not reached when the epoch began is
    /// handed the sealed charter when it is back: the inviter calls it
    /// until it is a member.
    #[test]
    fn a_machine_that_was_away_when_the_epoch_began_is_handed_the_charter() {
        let mut town = Town::new(2);
        town.run(BEACON_EVERY_MS);
        town.control(1, Control::Open(true)).unwrap();
        let invite = vec![InviteWhom { whom: Some(invite_whom::Whom::Machine(town.node(1).me().0.to_vec())) }];
        town.control(0, Control::Form(FormEpoch { name: "atlas".into(), goal: "A goal.".into(), bound: 12, frame: None, invite })).unwrap();
        let (leader, invited) = (town.node(0).me().0.to_vec(), town.node(1).me().0.to_vec());
        town.control(0, Control::Confirm(crate::proto::ConfirmCode { peer: invited, same: true })).unwrap();
        town.control(1, Control::Confirm(crate::proto::ConfirmCode { peer: leader, same: true })).unwrap();
        let allow = Clearance { verdict: SoulVerdict::Allow as i32, ..Clearance::default() };
        for machine in 0..2 {
            town.answer(machine, true, allow.clone()).unwrap();
        }
        // The invited machine's service stops before the inviter starts.
        assert!(town.disks[1].pending.is_some());
        town.stop(1);
        town.control(0, Control::Start(true)).unwrap();
        assert_eq!(town.phase(0), Phase::Running);
        town.run(5_000);
        town.start(1);
        assert_eq!(town.phase(1), Phase::Invited, "it kept its place, and has no charter yet");
        town.run(HAND_EVERY_MS + 2_000);
        assert_eq!(town.phase(1), Phase::Running, "handed the sealed charter, it is a member");
        assert!(town.disks[1].sealed.is_some() && town.disks[1].pending.is_none());
        town.run(3_000);
        assert_eq!(town.snapshot(0).members[1].link, MemberLink::Up as i32);
    }
}
