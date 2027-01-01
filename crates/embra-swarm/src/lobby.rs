//! Before an epoch: the machines found on the network, an invitation, the
//! pairing, the charter and each machine's answer to it.
//!
//! An instance that forms an epoch (the inviter, which will lead it) calls
//! each machine it invites over a candidate link: a TLS session in which
//! each side showed a certificate and its CA's, and nothing more is known.
//! The two are paired by a code both operators compare ([`crate::pairing`]),
//! or need none when each knows the other's CA key from an earlier
//! pairing. With every invited machine paired, the inviter writes the
//! charter, which names them all, and proposes it. Each machine's soul
//! judges it and its operator accepts or declines; the answer is signed by
//! its certificate's key. The inviter's operator starts the epoch: the
//! charter and the answers are the sealed charter, which every member that
//! accepted is handed, and from there [`crate::member`] runs.
//!
//! Like the member, this is handed what arrived and the time, and hands
//! back what is to be done. A machine takes an invitation from a machine
//! it does not know only while its operator opened it to one.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use prost::Message as _;

use crate::builds;
use crate::chain::{LeafKey, Trust, voucher_message};
use crate::charter::{CharterView, Sealed, acceptance_message, instance_name_ok, read_acceptance, set_message};
use crate::crypto::{self, BusKey, Entropy};
use crate::frame;
use crate::id::{EpochId, KeyFp, StartId};
use crate::pairing::{self, EXPORT_LEN, INVITE_ID_LEN};
use crate::proto::{
    Acceptance, AcceptanceBody, Beacon, Bye, Charter, CharterProposal, Clearance, DeclinedInvitation, Endpoint, Frame, KeyRecord, LinkFrame, Member as Machine_,
    PairAnswer, PairHello, PairVerdict, PeerEndpoints, Pending, SealedCharter, SealedSet, Signed, Verdict as SoulVerdict, link_frame,
};
use crate::time::{BEACON_EVERY_MS, PAIRING_WINDOW_MS, Time};
use crate::wire::{self, CTX_BEACON};

/// A link, as the shell names it.
pub type LinkId = u64;

/// The note a forming ends with when no machine it called could be paired;
/// what the machines answered follows it.
pub const NONE_PAIRED: &str = "no machine that was invited could be paired";

/// How much of an epoch's id is shown, and names its session.
const SHOWN_ID_BYTES: usize = 6;

/// Whether an epoch is shown as one of these is: one whose id begins as an
/// earlier one's does is that one to everybody who reads it here.
fn shown_as_one_of(held: &BTreeSet<Vec<u8>>, epoch: &[u8]) -> bool {
    held.iter().any(|held| held.get(..SHOWN_ID_BYTES) == epoch.get(..SHOWN_ID_BYTES))
}

/// A machine that is not heard for this long is no longer listed.
pub const FOUND_FOR_MS: u64 = 4 * BEACON_EVERY_MS;
/// A machine heard at two places is shown at the one it was shown at while
/// that one was heard this recently, unless the other is better: one of its
/// beacons may be lost there.
pub const SHOWN_WHILE_HEARD_MS: u64 = 2 * BEACON_EVERY_MS + 1_000;
/// The most machines that are listed.
pub const FOUND_MAX: usize = 64;
/// A machine that does not answer is called again this often, and one
/// that was paired this often while something waits to be exchanged.
const CALL_EVERY_MS: u64 = 2_000;

/// How many times a pairing is begun for one invitation. A link that goes
/// down before the two codes are compared begins the pairing again, with a
/// new code. Someone between the two machines knows both codes of a
/// pairing as soon as it is made (it is an end of both sessions), and ends
/// each one in which they differ: begun without a count, the pairings came
/// to one whose two codes agree, one chance in a million each.
pub(crate) const PAIRINGS_MAX: u32 = 3;

/// What an invitation ends with when its pairing was begun that often.
fn paired_too_often() -> String {
    format!("its pairing was begun {PAIRINGS_MAX} times and never finished: the link between the two machines does not hold, or someone sits between them")
}
/// What an invitation ends with when that many pairings were begun in one
/// opening and none was finished, and the opening with it.
fn opened_too_often() -> String {
    format!("{PAIRINGS_MAX} pairings were begun since this instance was opened and none was finished: the links to it do not hold, or someone sits between the two machines. It is closed to invitations until its operator opens it again")
}
const RECALL_EVERY_MS: u64 = 3_000;
/// What another machine said as it ended a pairing or an invitation is
/// kept to this many characters.
pub(crate) const RELAYED_MAX: usize = 120;

/// This machine, as it shows itself to the others.
#[derive(Clone, Debug)]
pub struct Machine {
    pub instance: String,
    /// Its CA certificate, in DER.
    pub ca_certificate: Vec<u8>,
    pub soul_sha256: Vec<u8>,
    pub release: String,
    /// The build it runs, as its release stamp says it (`builds`): what
    /// every charter it forms names and every answer it gives. Empty when
    /// the stamp did not read: it then forms, joins and takes up no epoch.
    pub build: String,
    /// Where its service listens for links.
    pub link_port: u16,
}

/// A machine heard on the bus. What a beacon says is a claim and nothing
/// more: who the machine is, is settled by the pairing.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub fp: KeyFp,
    pub name: String,
    pub reach: Endpoint,
    pub release: String,
    /// The build it says it runs: empty from a release before builds were
    /// compared.
    pub build: String,
    /// Its operator opened it to an invitation.
    pub open: bool,
    /// It is in an epoch.
    pub busy: bool,
    pub seen: Time,
    /// When a beacon came from the place it is shown at.
    heard: Time,
    start: u64,
    session_ms: u64,
}

/// What a beacon brought: the machine, when it is new or what it says
/// changed, and another place the machine was heard at, when it was.
#[derive(Debug, Default, PartialEq)]
pub struct Heard {
    pub news: Option<Found>,
    pub also: Option<(KeyFp, Endpoint)>,
    /// The machine that is listed no longer, to make room for this one.
    pub gone: Option<KeyFp>,
}

/// Two places are one when their address and port are: the scope says only
/// through which card of this machine one was reached last.
pub fn same_place(a: &Endpoint, b: &Endpoint) -> bool {
    a.ip == b.ip && a.port == b.port
}

/// How good a place is to show a machine at, the best first: an IPv4
/// address, an IPv6 address that is not link-local, a link-local one, which
/// holds only with a card of this machine.
fn rank(place: &Endpoint) -> u8 {
    match place.ip.as_slice() {
        [_, _, _, _] => 0,
        ip if ip.len() == 16 && ip[0] == 0xfe && ip[1] & 0xc0 == 0x80 => 2,
        _ => 1,
    }
}

/// A machine this one was paired with before: its operator is asked for no
/// code again.
#[derive(Clone, Debug, PartialEq)]
pub struct Known {
    pub name: String,
    pub ca_certificate: Vec<u8>,
}

/// The machines heard on the bus, and this machine's own beacon.
#[derive(Default)]
pub struct Beacons {
    found: BTreeMap<KeyFp, Found>,
}

impl Beacons {
    /// This machine's beacon, as a datagram: its name, its CA key's
    /// fingerprint, where its service listens, its start and bus key, and
    /// whether it is open or in an epoch. It carries no address (the
    /// receiver takes the datagram's) and nothing of the soul.
    pub fn datagram(machine: &Machine, me: &KeyFp, start: StartId, bus: &BusKey, now: Time, epoch_tag: &[u8], open: bool) -> Vec<u8> {
        let beacon = Beacon {
            protocol: wire::PROTOCOL,
            instance: machine.instance.clone(),
            ca_key_sha256: me.0.to_vec(),
            link_port: u32::from(machine.link_port),
            start_id: start.0,
            bus_public_key: bus.public().to_vec(),
            session_ms: now.0,
            epoch_tag: epoch_tag.to_vec(),
            release: machine.release.clone(),
            open,
            build: machine.build.clone(),
        };
        let body = beacon.encode_to_vec();
        let signed = Signed { signature: bus.sign(CTX_BEACON, &body), body };
        wire::beacon_datagram(&signed.encode_to_vec())
    }

    /// Takes a beacon that arrived from `from`: the machine when it is new
    /// or what it says changed, and another place it was heard at.
    ///
    /// A machine on both families, or with two cards, is heard at several
    /// places, each beacon once from each, in no fixed order. It is shown
    /// at one: a place takes the shown one's at once when it is better
    /// (see [`rank`]), and otherwise only once the shown one has not been
    /// heard for [`SHOWN_WHILE_HEARD_MS`]. A copy of a beacon taken already
    /// says nothing new and can still be heard at a better place.
    ///
    /// `ours` says which machines this one has to do with (it is paired with
    /// them, or in an epoch with them). A beacon is signed by a key it
    /// carries itself, so anyone on the network fills the list with machines
    /// that are not there: one of ours takes the place of one that is not.
    pub fn take(&mut self, now: Time, me: &KeyFp, from: &Endpoint, signed: &[u8], ours: &dyn Fn(&KeyFp) -> bool) -> Heard {
        self.take_one(now, me, from, signed, ours).unwrap_or_default()
    }

    fn take_one(&mut self, now: Time, me: &KeyFp, from: &Endpoint, signed: &[u8], ours: &dyn Fn(&KeyFp) -> bool) -> Option<Heard> {
        let signed = Signed::decode(signed).ok()?;
        let beacon = Beacon::decode(signed.body.as_slice()).ok()?;
        let fp = KeyFp::from_slice(&beacon.ca_key_sha256)?;
        if beacon.protocol != wire::PROTOCOL || fp == *me || !instance_name_ok(&beacon.instance) || beacon.release.len() > 32 || !builds::build_ok(&beacon.build) {
            return None;
        }
        let port = u16::try_from(beacon.link_port).ok().filter(|port| *port != 0)?;
        if !crypto::verify(&beacon.bus_public_key, CTX_BEACON, &signed.body, &signed.signature) {
            return None;
        }
        let place = Endpoint { ip: from.ip.clone(), scope: from.scope, port: u32::from(port) };
        let held = self.found.get(&fp);
        // A copy of the beacon taken last is taken again: it may come from a better place.
        if held.is_some_and(|held| held.start == beacon.start_id && beacon.session_ms < held.session_ms) {
            return None;
        }
        let gone = if held.is_none() && self.found.len() >= FOUND_MAX {
            // The one heard longest ago gives way.
            let gives_way = self.found.values().filter(|found| ours(&fp) && !ours(&found.fp)).min_by_key(|found| found.seen).map(|found| found.fp);
            Some(gives_way?)
        } else {
            None
        };
        // Where it is shown, and since when it was heard there.
        let (reach, heard, also) = match held {
            Some(held) if held.reach == place => (place, now, None),
            Some(held) if rank(&place) >= rank(&held.reach) && now.since(held.heard) <= SHOWN_WHILE_HEARD_MS => (held.reach.clone(), held.heard, Some((fp, place))),
            _ => (place, now, None),
        };
        let found = Found {
            fp,
            name: beacon.instance,
            reach,
            release: beacon.release,
            build: beacon.build,
            open: beacon.open,
            busy: !beacon.epoch_tag.is_empty(),
            seen: now,
            heard,
            start: beacon.start_id,
            session_ms: beacon.session_ms,
        };
        let news = held.is_none_or(|held| {
            (&held.name, &held.reach, &held.release, &held.build, held.open, held.busy) != (&found.name, &found.reach, &found.release, &found.build, found.open, found.busy)
        });
        if let Some(gone) = &gone {
            self.found.remove(gone);
        }
        self.found.insert(fp, found.clone());
        Some(Heard { news: news.then_some(found), also, gone })
    }

    /// The machines that were not heard for a while: they are listed no
    /// longer.
    pub fn expire(&mut self, now: Time) -> Vec<KeyFp> {
        let gone: Vec<KeyFp> = self.found.values().filter(|found| now.since(found.seen) > FOUND_FOR_MS).map(|found| found.fp).collect();
        for fp in &gone {
            self.found.remove(fp);
        }
        gone
    }

    pub fn found(&self) -> impl Iterator<Item = &Found> + '_ {
        self.found.values()
    }

    pub fn get(&self, fp: &KeyFp) -> Option<&Found> {
        self.found.get(fp)
    }
}

/// Whom an invitation goes to: a machine that was found, or an address.
#[derive(Clone, Debug, PartialEq)]
pub enum Invite {
    Machine(KeyFp),
    Address(Endpoint),
}

/// `name` with the number `n` after it, within what a name may be long.
fn numbered_name(name: &str, n: usize) -> String {
    let suffix = format!("-{n}");
    let room = crate::charter::INSTANCE_MAX_BYTES.saturating_sub(suffix.len());
    let mut end = name.len().min(room);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &name[..end])
}

/// The name a machine that calls itself `name` has in an epoch whose
/// earlier machines are `taken`: its own, or its own with the first number
/// from 2 that makes it one machine's alone. Names are compared without
/// regard to case, as a charter compares them.
pub fn name_in_epoch<'a>(name: &str, taken: impl Iterator<Item = &'a str> + Clone) -> String {
    let free = |candidate: &str| !taken.clone().any(|other| other.eq_ignore_ascii_case(candidate));
    if free(name) {
        return name.to_string();
    }
    (2..=crate::MAX_MEMBERS + 1).map(|n| numbered_name(name, n)).find(|candidate| free(candidate)).unwrap_or_else(|| name.to_string())
}

/// Whether `in_charter` is what a machine that calls itself `mine` may be
/// named in an epoch: its own name, or that name with a number.
pub fn is_name_in_epoch(in_charter: &str, mine: &str) -> bool {
    in_charter == mine || (2..=crate::MAX_MEMBERS + 1).any(|n| numbered_name(mine, n) == in_charter)
}

/// What an operator fills in to form an epoch. The machines are invited in
/// this order, which is also the order the lead passes in after this
/// instance.
#[derive(Clone, Debug)]
pub struct Form {
    pub name: String,
    pub goal: String,
    /// Swarm turns an hour, per instance.
    pub bound: u32,
    /// The frame's first version.
    pub frame: Frame,
    pub invite: Vec<Invite>,
}

/// Where an invitation stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The other machine is being called.
    Calling,
    /// The two exchange what the code is made of, and the operators
    /// compare it.
    Pairing,
    /// Paired; the charter is not proposed yet.
    Paired,
    /// The charter is before the invited machine.
    Proposed,
    Accepted,
    Declined,
    Failed,
}

/// One invitation as a page shows it: on the inviter one a machine, on an
/// invited machine the one it received.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub peer: Option<KeyFp>,
    pub name: String,
    pub reach: Option<Endpoint>,
    /// The six digits, once they are known and while they matter.
    pub code: String,
    /// This side's operator has the code to compare.
    pub asks_code: bool,
    pub standing: Standing,
    /// The soul's judgment that came with the answer, or that the brain
    /// reported while its operator decides.
    pub clearance: Option<Clearance>,
    /// Why it failed, when it did.
    pub why: String,
}

/// What is to be done.
#[derive(Clone, Debug, PartialEq)]
pub enum LobbyOut {
    /// Call a machine on the candidate protocol; say `link_up` with the
    /// token, or `dial_failed`.
    Dial { token: u64, reach: Endpoint },
    LinkSend { link: LinkId, frame: LinkFrame },
    /// Close the link once what was sent on it is out.
    LinkClose { link: LinkId, reason: String },
    /// Keep this for a restart of the service, or forget what was kept.
    Keep(Option<Pending>),
    Event(LobbyEvent),
    /// The epoch begins: this is its sealed charter, and what it read as
    /// (`read`: by its leader's set where the charter names one; the node
    /// begins from that reading and makes no second). On the inviter,
    /// `owed` are the machines that accepted: each is handed the charter
    /// until it is seen as a member.
    Sealed { sealed: SealedCharter, read: Box<Sealed>, owed: Vec<Owed> },
    /// A machine handed this one, which forms nothing and holds no
    /// invitation, the sealed charter of an epoch: the node decides
    /// whether it is one this machine takes back after its swarm directory
    /// was lost (`Node::take_back`). `fp` is the key TLS showed.
    Handed { link: LinkId, fp: KeyFp, sealed: SealedCharter },
}

/// A machine that accepted and is to be handed the sealed charter.
#[derive(Clone, Debug, PartialEq)]
pub struct Owed {
    /// Its number in the charter.
    pub member: usize,
    pub invite_id: Vec<u8>,
    pub reach: Option<Endpoint>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LobbyEvent {
    /// An invitation's row changed.
    Invitation(Row),
    /// Two machines are paired: each knows the other from now on.
    Paired { fp: KeyFp, name: String, ca_certificate: Vec<u8> },
    /// A charter is before this instance's soul: its own, when it leads.
    Charter { charter: Vec<u8>, member: usize, leads: bool },
    /// What was being formed is over, and why.
    Dropped(String),
}

/// The other end of a candidate link, as TLS showed it.
#[derive(Clone, Debug)]
pub struct Shown {
    /// Its certificate and its CA's, in DER.
    pub leaf: Vec<u8>,
    pub ca_certificate: Vec<u8>,
    /// The session's exported secret ([`pairing::EXPORT_LABEL`]).
    pub exporter: Vec<u8>,
    /// Where the connection comes from, or goes to.
    pub from: Endpoint,
}

struct Candidate {
    fp: KeyFp,
    ca_certificate: Vec<u8>,
    exporter: Vec<u8>,
    from: Endpoint,
}

enum Pair {
    New,
    /// The inviter committed and waits for the invited side's nonce.
    Committed(pairing::Inviter),
    /// The invited side answered and waits for the reveal.
    Answered(pairing::Invited),
    /// The code is known: who confirmed it.
    Code { code: String, mine: bool, theirs: bool },
    Done,
}

/// One side of an invitation.
struct Relation {
    invite_id: Vec<u8>,
    /// The other machine, once TLS showed it.
    fp: Option<KeyFp>,
    /// What it said of itself, and what TLS showed of its CA.
    identity: Option<Machine_>,
    reach: Option<Endpoint>,
    link: Option<LinkId>,
    /// When `link` came up, where this machine called.
    called_up: Option<Time>,
    dial: Option<u64>,
    called_at: Option<Time>,
    since: Time,
    standing: Standing,
    pair: Pair,
    /// How many pairings were begun for this invitation ([`PAIRINGS_MAX`]).
    pairings: u32,
    answer: Option<Acceptance>,
    clearance: Option<Clearance>,
    why: String,
}

impl Relation {
    fn new(invite_id: Vec<u8>, fp: Option<KeyFp>, reach: Option<Endpoint>, now: Time) -> Self {
        Self {
            invite_id,
            fp,
            identity: None,
            reach,
            link: None,
            called_up: None,
            dial: None,
            called_at: None,
            since: now,
            standing: Standing::Calling,
            pair: Pair::New,
            pairings: 0,
            answer: None,
            clearance: None,
            why: String::new(),
        }
    }

    /// The machine is spoken to on `link` from now on; the link before it,
    /// when there was one, whose pairing went with it.
    fn moves_to(&mut self, link: LinkId) -> Option<LinkId> {
        let before = self.link.replace(link);
        if before.is_some() {
            self.pairing_ends();
        }
        before
    }

    /// A pairing that was not finished ends with the link it was on, whose
    /// session its code is made from: it begins again with the next.
    fn pairing_ends(&mut self) {
        if self.standing == Standing::Pairing {
            self.standing = Standing::Calling;
            self.pair = Pair::New;
        }
    }

    fn row(&self) -> Row {
        let (code, asks_code) = match &self.pair {
            Pair::Code { code, mine, .. } => (code.clone(), !mine),
            _ => (String::new(), false),
        };
        Row {
            peer: self.fp,
            name: self.identity.as_ref().map(|identity| identity.instance.clone()).unwrap_or_default(),
            reach: self.reach.clone(),
            code,
            asks_code,
            standing: self.standing,
            clearance: self.clearance.clone(),
            why: self.why.clone(),
        }
    }

    fn live(&self) -> bool {
        !matches!(self.standing, Standing::Failed | Standing::Declined)
    }
}

/// An epoch this instance forms.
struct Draft {
    epoch: EpochId,
    name: String,
    goal: String,
    bound: u32,
    frame: Frame,
    invited: Vec<Relation>,
    /// The charter, once every invited machine is paired or out.
    charter: Option<CharterView>,
    /// Each invited machine's place in the charter, by its place in
    /// `invited`.
    places: Vec<Option<usize>>,
    own: Option<Acceptance>,
    /// This instance's own soul's judgment of the charter: the note while
    /// its operator decides, then the one its acceptance carries.
    judgment: Option<Clearance>,
}

/// An invitation this instance received.
struct Invited {
    inviter: Relation,
    epoch_name: String,
    charter: Option<CharterView>,
    member: usize,
    own: Option<Acceptance>,
}

/// The judgment an acceptance carries, as its body was signed.
fn clearance_of(acceptance: &Acceptance) -> Option<Clearance> {
    AcceptanceBody::decode(acceptance.signed.as_slice()).ok()?.clearance
}

/// The most of an operator's words a decline is sealed with, in characters.
const DECLINE_WORDS_MAX: usize = 1024;

/// Whether an answer may be sealed with a clearance: one of the four
/// verdicts a machine answers on. A note that no judgment was had
/// (`NotHad`) is none: it is what the page shows while the operator
/// decides, its reason is not the soul's, and it can be words that are not
/// the OS's either (a model server's error, part of a reply that was no
/// verdict). Neither is one that it was not asked (`NotAsked`), an
/// unspecified one, or a number this build does not know.
fn is_a_judgment(clearance: &Clearance) -> bool {
    is_a_souls(clearance) || clearance.verdict() == SoulVerdict::Unjudged
}

/// Whether a clearance is what a soul said: a model judged. A note that
/// none did (`Unjudged`) says why a native model that was asked gave no
/// verdict, which is no word of the soul's, as with `NotHad`.
fn is_a_souls(clearance: &Clearance) -> bool {
    matches!(clearance.verdict(), SoulVerdict::Allow | SoulVerdict::Escalate | SoulVerdict::Refuse)
}

/// The clearance an operator's decline is sealed with: what this
/// instance's soul said of the charter when it was asked (its verdict, its
/// judge, its lines and its time), its rationale opened with the
/// operator's words; without a judgment, `Unjudged` and the operator's
/// words. A decline is never sealed as judged by nobody, and never with
/// why there is no verdict ([`is_a_souls`]).
fn declined_by_its_operator(judged: Option<Clearance>, note: &str, wall_ms: u64) -> Clearance {
    let words: String = note.trim().chars().filter(|c| !c.is_control()).collect();
    let words = match words.char_indices().nth(DECLINE_WORDS_MAX) {
        Some((at, _)) => format!("{}…", &words[..at]),
        None => words,
    };
    let said = if words.is_empty() { "Its operator declined.".to_string() } else { format!("Its operator declined: {}.", words.trim_end_matches('.')) };
    match judged.filter(is_a_souls) {
        Some(judged) => {
            let soul = judged.rationale.trim();
            let rationale = if soul.is_empty() { said } else { format!("{said} Its soul had said: {soul}") };
            Clearance { rationale, ..judged }
        }
        None => Clearance { verdict: SoulVerdict::Unjudged as i32, rationale: said, soul_lines: Vec::new(), judge: String::new(), judged_wall_ms: wall_ms },
    }
}

/// Where this instance stands before an epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LobbyPhase {
    Idle,
    Forming,
    Invited,
}

/// An invitation that was declined here: the machine that sent it, its id,
/// and the answer, where its charter had come.
struct Decline {
    machine: KeyFp,
    invite_id: Vec<u8>,
    answer: Option<Acceptance>,
    /// What the machine is told where there is no answer.
    why: String,
}

/// Two calls for one invitation came about at one moment when the second
/// greeting comes within this time of the first link: less than a machine
/// waits between two calls, so one that lost that link is taken at its
/// second at the latest.
const CROSSED_WITHIN_MS: u64 = RECALL_EVERY_MS / 2;

/// How many declines are given again.
const DECLINES_KEPT: usize = 8;

/// What a machine that invites is told where the invitation was declined
/// before its charter came.
const DECLINED_EARLY: &str = "its operator declined";

pub struct Lobby {
    machine: Machine,
    me: KeyFp,
    start: StartId,
    bus_public_key: Vec<u8>,
    trust: Box<dyn Trust + Send>,
    leaf: Box<dyn LeafKey + Send>,
    entropy: Box<dyn Entropy + Send>,
    known: BTreeMap<KeyFp, Known>,
    open_until: Option<Time>,
    /// How many pairings with machines this one did not know were begun
    /// since it was opened and not finished ([`PAIRINGS_MAX`]).
    begun_since_opened: u32,
    links: BTreeMap<LinkId, Candidate>,
    draft: Option<Draft>,
    invited: Option<Invited>,
    /// The invitations declined here last, oldest first, [`DECLINES_KEPT`]
    /// at most. Nothing says that a decline arrived, so it is given again
    /// when that machine calls for that invitation again: it still waits
    /// for one.
    declined: VecDeque<Decline>,
    next_token: u64,
    /// The epochs this machine held before and put away, by their ids: a
    /// charter that names one of them is refused ([`Self::held_before`]).
    put_away: BTreeSet<Vec<u8>>,
}

fn frame_of(frame: link_frame::Frame) -> LinkFrame {
    LinkFrame { frame: Some(frame) }
}

fn bye(link: LinkId, reason: &str, out: &mut Vec<LobbyOut>) {
    out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::Bye(Bye { reason: reason.to_string() })) });
    out.push(LobbyOut::LinkClose { link, reason: reason.to_string() });
}

impl Lobby {
    /// `None` when the machine's own CA certificate does not read.
    pub fn new(
        machine: Machine,
        start: StartId,
        bus_public_key: Vec<u8>,
        trust: Box<dyn Trust + Send>,
        leaf: Box<dyn LeafKey + Send>,
        entropy: Box<dyn Entropy + Send>,
    ) -> Option<Self> {
        let me = trust.key_fp(&machine.ca_certificate)?;
        Some(Self {
            machine,
            me,
            start,
            bus_public_key,
            trust,
            leaf,
            entropy,
            known: BTreeMap::new(),
            open_until: None,
            begun_since_opened: 0,
            links: BTreeMap::new(),
            draft: None,
            invited: None,
            declined: VecDeque::new(),
            next_token: 1,
            put_away: BTreeSet::new(),
        })
    }

    pub fn me(&self) -> KeyFp {
        self.me
    }

    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    /// The machines this one was paired with before, as its brain keeps
    /// them.
    pub fn set_known(&mut self, known: impl IntoIterator<Item = Known>) {
        self.known = known.into_iter().filter_map(|known| self.trust.key_fp(&known.ca_certificate).map(|fp| (fp, known))).collect();
        self.known.remove(&self.me);
    }

    pub fn knows(&self, fp: &KeyFp) -> bool {
        self.known.contains_key(fp)
    }

    /// Whether this machine was paired with that one under the name it says
    /// now. One that says another is asked for its code again, as a machine
    /// that is not known: the name is what its operator goes by, and any
    /// machine that was paired once could take another's. The name it was
    /// paired under stays until the two operators compared a code again.
    pub fn knows_as(&self, fp: &KeyFp, name: &str) -> bool {
        self.known.get(fp).is_some_and(|known| known.name == name)
    }

    /// The name a machine was paired under, where it says another now.
    pub fn known_as_another(&self, fp: &KeyFp, name: &str) -> Option<&str> {
        self.known.get(fp).map(|known| known.name.as_str()).filter(|known| *known != name)
    }

    /// Whether the machine of a pairing on `link` is known under the name it
    /// greeted with.
    fn knows_who_greeted(&mut self, link: LinkId, fp: &KeyFp) -> bool {
        let name = self.relation_of_link(link).and_then(|relation| relation.identity.as_ref()).map(|identity| identity.instance.clone());
        name.is_some_and(|name| self.knows_as(fp, &name))
    }

    /// Where a machine of what is being formed is reached.
    pub fn reach_of(&self, fp: &KeyFp) -> Option<&Endpoint> {
        let relations = self.draft.iter().flat_map(|draft| draft.invited.iter()).chain(self.invited.iter().map(|invited| &invited.inviter));
        relations.into_iter().find(|relation| relation.fp.as_ref() == Some(fp)).and_then(|relation| relation.reach.as_ref())
    }

    /// The addresses this machine calls, or is called from, for what is
    /// being formed.
    pub fn addresses(&self) -> impl Iterator<Item = &[u8]> {
        let relations = self.draft.iter().flat_map(|draft| draft.invited.iter()).chain(self.invited.iter().map(|invited| &invited.inviter));
        relations.filter_map(|relation| relation.reach.as_ref()).map(|reach| reach.ip.as_slice())
    }

    /// The machines this one was paired with, each by its id.
    pub fn paired(&self) -> impl Iterator<Item = (&KeyFp, &Known)> {
        self.known.iter()
    }

    /// An epoch this machine held and put away, by its id: no charter that
    /// names it is taken from here on. The node says each one it knows of,
    /// at its start and when one is put away.
    pub fn held_before(&mut self, epoch: Vec<u8>) {
        self.put_away.insert(epoch);
    }

    /// The name and the soul's seal this instance is formed and invited
    /// under from here on: its intelligence's own, said by its brain. Taken
    /// while nothing is formed and no invitation is before it; what is
    /// being formed was begun under the earlier ones. Whether it was taken.
    pub fn identify(&mut self, instance: &str, soul_sha256: &[u8]) -> bool {
        if self.phase() != LobbyPhase::Idle {
            return false;
        }
        self.machine.instance = instance.to_string();
        self.machine.soul_sha256 = soul_sha256.to_vec();
        true
    }

    /// Whether this machine held an epoch of this id and put it away
    /// ([`shown_as_one_of`]).
    pub fn was_held(&self, epoch: &[u8]) -> bool {
        shown_as_one_of(&self.put_away, epoch)
    }

    pub fn phase(&self) -> LobbyPhase {
        if self.draft.is_some() {
            LobbyPhase::Forming
        } else if self.invited.is_some() {
            LobbyPhase::Invited
        } else {
            LobbyPhase::Idle
        }
    }

    pub fn is_open(&self, now: Time) -> bool {
        self.open_until.is_some_and(|until| now.0 < until.0)
    }

    /// The invitations, as a page lists them.
    pub fn rows(&self) -> Vec<Row> {
        match (&self.draft, &self.invited) {
            (Some(draft), _) => draft.invited.iter().map(Relation::row).collect(),
            (None, Some(invited)) => vec![invited.inviter.row()],
            (None, None) => Vec::new(),
        }
    }

    /// The charter that is proposed, when one is.
    pub fn charter(&self) -> Option<&CharterView> {
        self.draft.as_ref().and_then(|draft| draft.charter.as_ref()).or_else(|| self.invited.as_ref().and_then(|invited| invited.charter.as_ref()))
    }

    /// Whether the charter before this instance is the one of that hash
    /// ([`crate::charter::charter_hash`]): the error says why nothing is
    /// answered or noted on another.
    pub fn is_of(&self, charter_sha256: &[u8]) -> Result<(), String> {
        match self.charter() {
            None => Err("no charter is before this instance".to_string()),
            Some(view) if view.sha256.as_slice() != charter_sha256 => Err("another charter is before this instance now".to_string()),
            Some(_) => Ok(()),
        }
    }

    /// Whether this instance answered the charter before it.
    pub fn answered(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.own.is_some()) || self.invited.as_ref().is_some_and(|invited| invited.own.is_some())
    }

    fn random<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0u8; N];
        self.entropy.fill(&mut bytes);
        bytes
    }

    fn hello(&self, invite_id: &[u8], epoch_name: &str, leads: bool) -> LinkFrame {
        frame_of(link_frame::Frame::PairHello(PairHello {
            invite_id: invite_id.to_vec(),
            instance: self.machine.instance.clone(),
            soul_sha256: self.machine.soul_sha256.clone(),
            epoch_name: epoch_name.to_string(),
            leads,
            link_port: u32::from(self.machine.link_port),
        }))
    }

    // ----- the operator

    /// The operator opens this instance to an invitation, for a while.
    pub fn open(&mut self, now: Time) {
        self.open_until = Some(now.after(PAIRING_WINDOW_MS));
        self.begun_since_opened = 0;
    }

    /// Forms an epoch: the machines named are called.
    pub fn form(&mut self, now: Time, found: &Beacons, form: Form, out: &mut Vec<LobbyOut>) -> Result<(), String> {
        if self.draft.is_some() {
            return Err("this instance forms an epoch already".to_string());
        }
        if self.invited.is_some() {
            return Err("this instance has an invitation before it: answer it first".to_string());
        }
        if form.name.trim().is_empty() || form.goal.trim().is_empty() {
            return Err("an epoch has a name and a goal".to_string());
        }
        if form.bound == 0 {
            return Err("the bound is a number of swarm turns an hour, 1 or more".to_string());
        }
        if self.machine.build.is_empty() {
            return Err(builds::UNKNOWN.to_string());
        }
        // The charter's frame is version 0, and its kinds are numbered here.
        let form = Form { frame: frame::numbered_first(form.frame), ..form };
        frame::check(&form.frame).map_err(|fault| fault.0)?;
        if form.invite.is_empty() || form.invite.len() >= crate::MAX_MEMBERS {
            return Err(format!("an epoch is formed with 1 to {} other machines", crate::MAX_MEMBERS - 1));
        }
        let mut invited = Vec::new();
        for invite in &form.invite {
            let (fp, reach) = match invite {
                Invite::Machine(fp) if *fp == self.me => return Err("this instance leads the epoch it forms, and is not invited to it".to_string()),
                Invite::Machine(fp) => match found.get(fp) {
                    // What a beacon says is a claim: a machine that says
                    // another build is named for nothing here, and one that
                    // claims this one's and runs another refuses the charter.
                    Some(found) if !builds::same_build(&found.build, &self.machine.build) => {
                        return Err(builds::named_of_another_build(&found.name, &found.build, &self.machine.build));
                    }
                    Some(found) => (Some(*fp), found.reach.clone()),
                    None => return Err("a machine that was named is not heard on the network any more".to_string()),
                },
                Invite::Address(reach) => (None, reach.clone()),
            };
            if invited.iter().any(|other: &Relation| (fp.is_some() && other.fp == fp) || other.reach.as_ref().is_some_and(|held| same_place(held, &reach))) {
                return Err("a machine is named twice".to_string());
            }
            let invite_id = self.random::<INVITE_ID_LEN>().to_vec();
            invited.push(Relation::new(invite_id, fp, Some(reach), now));
        }
        let places = vec![None; invited.len()];
        let epoch = EpochId(self.random());
        if self.was_held(epoch.0.as_slice()) {
            // No epoch begins in the place of one that was put away here.
            return Err("the id drawn for the epoch is one this machine held before: nothing is formed".to_string());
        }
        self.draft = Some(Draft { epoch, name: form.name, goal: form.goal, bound: form.bound, frame: form.frame, invited, charter: None, places, own: None, judgment: None });
        self.call_who_is_due(now, out);
        for row in self.rows() {
            out.push(LobbyOut::Event(LobbyEvent::Invitation(row)));
        }
        Ok(())
    }

    /// The operator compared the code with the other machine's page: it is
    /// the same, or it is not.
    pub fn confirm(&mut self, peer: &KeyFp, same: bool, now: Time, wall_ms: u64, out: &mut Vec<LobbyOut>) -> Result<(), String> {
        let relation = match (&mut self.draft, &mut self.invited) {
            (Some(draft), _) => draft.invited.iter_mut().find(|relation| relation.fp.as_ref() == Some(peer)),
            (None, Some(invited)) => Some(&mut invited.inviter).filter(|relation| relation.fp.as_ref() == Some(peer)),
            (None, None) => None,
        };
        let Some(relation) = relation else { return Err("no invitation with that machine".to_string()) };
        let Pair::Code { mine, .. } = &mut relation.pair else { return Err("no code waits to be compared with that machine".to_string()) };
        if *mine {
            return Err("the code was confirmed here already".to_string());
        }
        let answer = if same { PairAnswer::Confirm } else { PairAnswer::Reject };
        if let Some(link) = relation.link {
            out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::PairVerdict(PairVerdict { answer: answer as i32 })) });
        }
        if same {
            *mine = true;
            self.paired_when_both_confirmed(peer, now, wall_ms, out);
        } else {
            self.fail(peer, "the two pages showed two codes: someone may sit between the two machines", out);
        }
        Ok(())
    }

    /// The soul's judgment while the operator has not answered yet, which
    /// the page shows: an invited instance's on the row of the machine that
    /// invites it, the forming instance's as its own ([`Lobby::judgment`]).
    pub fn note(&mut self, clearance: Clearance, out: &mut Vec<LobbyOut>) {
        if let Some(draft) = &mut self.draft {
            if draft.own.is_none() {
                draft.judgment = Some(clearance);
            }
        } else if let Some(invited) = &mut self.invited
            && invited.own.is_none()
        {
            invited.inviter.clearance = Some(clearance);
            out.push(LobbyOut::Event(LobbyEvent::Invitation(invited.inviter.row())));
        }
    }

    /// Where this instance forms an epoch: its own soul's judgment of the
    /// charter, the note while its operator decides, then the one its
    /// acceptance carries. None before the first judgment and where it forms
    /// nothing, and after a restart of the service until the brain says it
    /// again; a clearance without a verdict while the soul is asked again.
    pub fn judgment(&self) -> Option<Clearance> {
        self.draft.as_ref().and_then(|draft| draft.judgment.clone())
    }

    /// This instance's answer to the charter before it: its soul's
    /// judgment and its operator's word, signed by its certificate's key.
    pub fn answer(&mut self, accept: bool, clearance: Clearance, out: &mut Vec<LobbyOut>) -> Result<(), String> {
        if self.charter().is_some() && self.answered() {
            return Err("this instance answered the charter already".to_string());
        }
        self.give(accept, clearance, out)
    }

    /// Seals an answer and gives it. An invited instance's decline is given
    /// after its acceptance too ([`Self::void`]): it takes that back.
    fn give(&mut self, accept: bool, clearance: Clearance, out: &mut Vec<LobbyOut>) -> Result<(), String> {
        let (view, member) = match (&self.draft, &self.invited) {
            (Some(draft), _) => (draft.charter.as_ref(), 0),
            (None, Some(invited)) => (invited.charter.as_ref(), invited.member),
            (None, None) => (None, 0),
        };
        let Some(view) = view else { return Err("no charter is before this instance".to_string()) };
        // What is sealed here the inviting machine reads, and every member
        // once the epoch begins. A note that no judgment was had is this
        // machine's own, for its page: no answer is sealed with it,
        // nor with a clearance that holds no verdict, whoever hands it over.
        if !is_a_judgment(&clearance) {
            return Err("no judgment of the charter was handed over (a note that none was had is not one): nothing is answered with it".to_string());
        }
        let voucher = self.leaf.sign(&voucher_message(&view.epoch, self.start, &self.bus_public_key));
        let key = KeyRecord {
            start_id: self.start.0,
            bus_public_key: self.bus_public_key.clone(),
            leaf_certificate: self.leaf.certificate().to_vec(),
            voucher: voucher.ok_or("this machine's certificate key did not sign")?,
            charter_sha256: view.sha256.to_vec(),
        };
        let signed =
            AcceptanceBody { charter_sha256: view.sha256.to_vec(), member: member as u32, accepted: accept, clearance: Some(clearance.clone()), key: Some(key), build: self.machine.build.clone() }
                .encode_to_vec();
        let signature = self.leaf.sign(&acceptance_message(&signed)).ok_or("this machine's certificate key did not sign")?;
        let acceptance = Acceptance { signed, signature };
        // What is written here is what every member will verify.
        read_acceptance(view, &acceptance, self.trust.as_ref()).map_err(|fault| fault.0)?;

        if let Some(draft) = &mut self.draft {
            draft.own = Some(acceptance);
            draft.judgment = Some(clearance);
            if !accept {
                self.drop_draft("this instance did not accept its own charter", out);
                return Ok(());
            }
        } else if let Some(invited) = &mut self.invited {
            invited.own = Some(acceptance.clone());
            invited.inviter.clearance = Some(clearance);
            invited.inviter.standing = if accept { Standing::Accepted } else { Standing::Declined };
            if let Some(link) = invited.inviter.link {
                out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::Acceptance(acceptance.clone())) });
            }
            out.push(LobbyOut::Event(LobbyEvent::Invitation(invited.inviter.row())));
            if !accept {
                // The inviter is told, now or when it calls again; nothing
                // more is kept of it here.
                let declined = invited.inviter.fp.map(|machine| Decline { machine, invite_id: invited.inviter.invite_id.clone(), answer: Some(acceptance), why: String::new() });
                if let Some(link) = invited.inviter.link {
                    out.push(LobbyOut::LinkClose { link, reason: "declined".to_string() });
                    self.links.remove(&link);
                }
                self.invited = None;
                self.keep_decline(declined);
                out.push(LobbyOut::Keep(self.pending()));
                out.push(LobbyOut::Event(LobbyEvent::Dropped("this instance declined the invitation".to_string())));
                return Ok(());
            }
        }
        out.push(LobbyOut::Keep(self.pending()));
        Ok(())
    }

    fn keep_decline(&mut self, declined: Option<Decline>) {
        self.declined.extend(declined);
        while self.declined.len() > DECLINES_KEPT {
            self.declined.pop_front();
        }
    }

    /// The operator starts the epoch: the charter and the answers are
    /// sealed, and every machine that accepted is handed them.
    pub fn start(&mut self, out: &mut Vec<LobbyOut>) -> Result<(), String> {
        let Some(draft) = &self.draft else { return Err("this instance forms no epoch".to_string()) };
        let Some(view) = &draft.charter else { return Err("the machines that were invited are not all paired yet".to_string()) };
        let Some(own) = &draft.own else { return Err("this instance has not answered its own charter yet".to_string()) };
        let mut acceptances = vec![own.clone()];
        acceptances.extend(draft.invited.iter().filter_map(|relation| relation.answer.clone()));
        // The answers are sealed as a set: this start's certificate key
        // signs them, and it may be a later certificate than this
        // machine's own answer was signed with. The charter says whether
        // its readers ask for that word; one an earlier release formed
        // does not, and carries it unasked.
        let set = SealedSet {
            leaf_certificate: self.leaf.certificate().to_vec(),
            signature: self.leaf.sign(&set_message(&acceptances)).ok_or("this machine's certificate key did not sign")?,
        };
        let sealed = SealedCharter { charter: view.bytes.clone(), acceptances, set: Some(set) };
        let read = Sealed::read(&sealed, self.trust.as_ref()).map_err(|fault| fault.0)?;
        let size = frame_of(link_frame::Frame::SealedCharter(sealed.clone())).encoded_len();
        if size > wire::LINK_FRAME_MAX {
            return Err(format!("the sealed charter is {size} bytes, and a link takes {} at most: name fewer machines", wire::LINK_FRAME_MAX));
        }
        let mut owed = Vec::new();
        for (place, relation) in draft.invited.iter().enumerate().filter(|(_, relation)| relation.standing == Standing::Accepted) {
            if let Some(link) = relation.link {
                out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::SealedCharter(sealed.clone())) });
                out.push(LobbyOut::LinkClose { link, reason: "the epoch began".to_string() });
            }
            if let Some(member) = draft.places[place] {
                owed.push(Owed { member, invite_id: relation.invite_id.clone(), reach: relation.reach.clone() });
            }
        }
        // The machines that did not accept are told that it began without them.
        for relation in draft.invited.iter().filter(|relation| relation.standing != Standing::Accepted) {
            if let Some(link) = relation.link {
                bye(link, "the epoch began without this machine", out);
            }
        }
        self.draft = None;
        self.links.clear();
        // The epoch is this machine's first, and then what was kept of its
        // forming is given up: between the two a power cut found neither.
        out.push(LobbyOut::Sealed { sealed, read: Box::new(read), owed });
        out.push(LobbyOut::Keep(self.pending()));
        Ok(())
    }

    /// Whether the inviter's operator can start: the charter is proposed,
    /// this instance accepted it, and so did one machine at the least.
    pub fn startable(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| {
            draft.charter.is_some() && draft.own.is_some() && draft.invited.iter().any(|relation| relation.standing == Standing::Accepted)
        })
    }

    /// The operator ends what is being formed: the inviter drops its
    /// draft, an invited instance declines, its acceptance given or not.
    /// One that accepted had no way out otherwise while its inviter began
    /// nothing, or was gone for good. An epoch that is begun with an
    /// acceptance that was taken back meanwhile has a member that is away.
    /// `note` is the operator's words: an invited instance's decline is
    /// sealed with them (`declined_by_its_operator`).
    pub fn void(&mut self, wall_ms: u64, note: &str, out: &mut Vec<LobbyOut>) -> Result<(), String> {
        if self.draft.is_some() {
            self.drop_draft("its operator ended it before it began", out);
            return Ok(());
        }
        let Some(invited) = &self.invited else { return Err("nothing is being formed here".to_string()) };
        if invited.charter.is_some() {
            let clearance = declined_by_its_operator(invited.inviter.clearance.clone(), note, wall_ms);
            return self.give(false, clearance, out);
        }
        let declined = invited.inviter.fp.map(|machine| Decline { machine, invite_id: invited.inviter.invite_id.clone(), answer: None, why: DECLINED_EARLY.to_string() });
        if let Some(link) = invited.inviter.link {
            bye(link, DECLINED_EARLY, out);
            self.links.remove(&link);
        }
        self.invited = None;
        self.keep_decline(declined);
        out.push(LobbyOut::Keep(self.pending()));
        out.push(LobbyOut::Event(LobbyEvent::Dropped("this instance declined the invitation".to_string())));
        Ok(())
    }

    // ----- time

    pub fn tick(&mut self, now: Time, wall_ms: u64, out: &mut Vec<LobbyOut>) {
        if self.open_until.is_some_and(|until| now.0 >= until.0) {
            self.open_until = None;
        }
        // A machine that does not answer, or whose code nobody confirms.
        let mut late: Vec<KeyFp> = Vec::new();
        let mut late_unknown = Vec::new();
        if let Some(draft) = &self.draft {
            for (place, relation) in draft.invited.iter().enumerate() {
                if matches!(relation.standing, Standing::Calling | Standing::Pairing) && now.since(relation.since) > PAIRING_WINDOW_MS {
                    match relation.fp {
                        Some(fp) => late.push(fp),
                        None => late_unknown.push(place),
                    }
                }
            }
        }
        for fp in late {
            self.fail(&fp, "it did not answer, or the code was not compared in time", out);
        }
        for place in late_unknown {
            self.fail_at(place, "nothing answers at that address", out);
        }
        if let Some(invited) = &self.invited
            && matches!(invited.inviter.standing, Standing::Calling | Standing::Pairing)
            && now.since(invited.inviter.since) > PAIRING_WINDOW_MS
        {
            self.drop_invitation("the code was not compared in time", out);
        }
        self.call_who_is_due(now, out);
        self.propose_when_all_are_paired(wall_ms, out);
    }

    /// Calls the machines that are to be called: one that was invited and
    /// has not answered, and one that was paired when the link to it is
    /// gone while something waits to be exchanged.
    fn call_who_is_due(&mut self, now: Time, out: &mut Vec<LobbyOut>) {
        let mut next_token = self.next_token;
        let due = |relation: &mut Relation, out: &mut Vec<LobbyOut>, next_token: &mut u64| {
            let every = match relation.standing {
                Standing::Calling => CALL_EVERY_MS,
                Standing::Proposed | Standing::Accepted | Standing::Paired => RECALL_EVERY_MS,
                _ => return,
            };
            let (Some(reach), None, None) = (&relation.reach, relation.link, relation.dial) else { return };
            if relation.called_at.is_some_and(|at| now.since(at) < every) {
                return;
            }
            *next_token += 1;
            relation.dial = Some(*next_token);
            relation.called_at = Some(now);
            out.push(LobbyOut::Dial { token: *next_token, reach: reach.clone() });
        };
        if let Some(draft) = &mut self.draft {
            for relation in &mut draft.invited {
                due(relation, out, &mut next_token);
            }
        }
        if let Some(invited) = &mut self.invited {
            due(&mut invited.inviter, out, &mut next_token);
        }
        self.next_token = next_token;
    }

    // ----- links

    fn relation_of_link(&mut self, link: LinkId) -> Option<&mut Relation> {
        match (&mut self.draft, &mut self.invited) {
            (Some(draft), _) => draft.invited.iter_mut().find(|relation| relation.link == Some(link)),
            (None, Some(invited)) => Some(&mut invited.inviter).filter(|relation| relation.link == Some(link)),
            (None, None) => None,
        }
    }

    /// A call did not come about.
    pub fn dial_failed(&mut self, token: u64) {
        let relations = self.draft.iter_mut().flat_map(|draft| draft.invited.iter_mut()).chain(self.invited.iter_mut().map(|invited| &mut invited.inviter));
        for relation in relations {
            if relation.dial == Some(token) {
                relation.dial = None;
            }
        }
    }

    /// A candidate link is up: TLS showed the other end's certificate and
    /// its CA's, and they hold together. `dialled` is the token of the
    /// call when this machine made it.
    pub fn link_up(&mut self, now: Time, wall_ms: u64, link: LinkId, shown: Shown, dialled: Option<u64>, out: &mut Vec<LobbyOut>) {
        let fp = self.trust.key_fp(&shown.ca_certificate).filter(|_| self.trust.chains(&shown.leaf, &shown.ca_certificate, wall_ms / 1000));
        let Some(fp) = fp.filter(|fp| *fp != self.me && shown.exporter.len() == EXPORT_LEN) else {
            out.push(LobbyOut::LinkClose { link, reason: "its certificate does not hold together, or it is this machine's own".to_string() });
            if let Some(token) = dialled {
                self.dial_failed(token);
            }
            return;
        };
        self.links.insert(link, Candidate { fp, ca_certificate: shown.ca_certificate, exporter: shown.exporter, from: shown.from });
        let Some(token) = dialled else { return };

        // The machine this one called answered.
        let epoch_name = self.draft.as_ref().map(|draft| draft.name.clone()).unwrap_or_default();
        let leads = self.draft.is_some();
        let twice = self.draft.as_ref().is_some_and(|draft| draft.invited.iter().any(|other| other.dial != Some(token) && other.fp == Some(fp)));
        let relations = self.draft.iter_mut().flat_map(|draft| draft.invited.iter_mut()).chain(self.invited.iter_mut().map(|invited| &mut invited.inviter));
        let Some(relation) = relations.into_iter().find(|relation| relation.dial == Some(token)) else {
            out.push(LobbyOut::LinkClose { link, reason: "nothing waits for this call any more".to_string() });
            self.links.remove(&link);
            return;
        };
        relation.dial = None;
        let other_machine = relation.fp.is_some_and(|expected| expected != fp);
        // Another machine at that place (an address that changed hands,
        // someone in the way) says nothing for the one that was called: what
        // the two settled stands, and it is called again. An invited machine
        // that took it for the end was called by nobody any more and took no
        // epoch's charter, though it had accepted it.
        if other_machine && (!leads || !matches!(relation.standing, Standing::Calling | Standing::Pairing)) {
            bye(link, "another machine was called", out);
            self.links.remove(&link);
            return;
        }
        if other_machine || twice {
            let why = if twice { "it was invited twice" } else { "another machine answers where it was found" };
            relation.standing = Standing::Failed;
            relation.why = why.to_string();
            out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
            bye(link, why, out);
            self.links.remove(&link);
            return;
        }
        // The other machine called at the same moment, and its greeting was
        // here first. One link carries an invitation, and it is the call of
        // the machine that forms the epoch.
        if !leads && relation.link.is_some() {
            out.push(LobbyOut::LinkClose { link, reason: "the other machine's call came about first".to_string() });
            self.links.remove(&link);
            return;
        }
        relation.fp = Some(fp);
        relation.called_up = Some(now);
        let before = relation.moves_to(link);
        let invite_id = relation.invite_id.clone();
        let standing = relation.standing;
        let answer = if leads { None } else { relation.answer.clone() };
        // One link carries an invitation: what is said on the one before is
        // for nothing any more.
        if let Some(before) = before {
            out.push(LobbyOut::LinkClose { link: before, reason: "this machine's own call takes its place".to_string() });
            self.links.remove(&before);
        }
        let hello = self.hello(&invite_id, &epoch_name, leads);
        out.push(LobbyOut::LinkSend { link, frame: hello });
        if leads && standing == Standing::Calling {
            self.begin_pairing(now, link, &fp, out);
        } else if leads {
            self.send_what_is_owed(link, out);
        } else if let Some(own) = self.invited.as_ref().and_then(|invited| invited.own.clone()).or(answer) {
            // The invited side called back: its answer again, in case it
            // did not arrive.
            out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::Acceptance(own)) });
        }
    }

    /// The inviter begins a pairing on a link to a machine it invited and
    /// is not paired with: its commitment, and the invitation stands as
    /// pairing from now. Begun [`PAIRINGS_MAX`] times already, the
    /// invitation is over instead.
    fn begin_pairing(&mut self, now: Time, link: LinkId, fp: &KeyFp, out: &mut Vec<LobbyOut>) {
        if self.relation_of_link(link).is_some_and(|relation| relation.pairings >= PAIRINGS_MAX) {
            self.fail(fp, &paired_too_often(), out);
            return;
        }
        let Some(exporter) = self.links.get(&link).map(|candidate| candidate.exporter.clone()) else { return };
        let inviter = pairing::Inviter::new(self.entropy.as_mut());
        let commit = inviter.commit(&exporter);
        out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::PairCommit(commit)) });
        if let Some(relation) = self.relation_of_link(link) {
            relation.standing = Standing::Pairing;
            relation.pair = Pair::Committed(inviter);
            relation.pairings += 1;
            relation.since = now;
            out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
        }
    }

    /// The inviter sends a machine that is paired what it has for it: the
    /// charter, while no answer came.
    fn send_what_is_owed(&mut self, link: LinkId, out: &mut Vec<LobbyOut>) {
        let Some(draft) = &self.draft else { return };
        let Some(place) = draft.invited.iter().position(|relation| relation.link == Some(link)) else { return };
        if let (Some(view), Some(member), Standing::Proposed) = (&draft.charter, draft.places[place], draft.invited[place].standing) {
            let proposal = CharterProposal { charter: view.bytes.clone(), member: member as u32 };
            out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::CharterProposal(proposal)) });
        }
    }

    pub fn link_down(&mut self, link: LinkId) {
        self.links.remove(&link);
        if let Some(relation) = self.relation_of_link(link) {
            relation.link = None;
            relation.called_up = None;
            relation.pairing_ends();
        }
        if self.invited.as_ref().is_some_and(|invited| invited.inviter.standing == Standing::Calling && invited.inviter.reach.is_none()) {
            // The inviter hung up before the two were paired, and this
            // machine has nowhere to call it.
            self.invited = None;
        }
    }

    /// A frame that arrived on a candidate link.
    pub fn link_frame(&mut self, now: Time, wall_ms: u64, link: LinkId, frame: LinkFrame, out: &mut Vec<LobbyOut>) {
        let Some(candidate) = self.links.get(&link) else { return };
        let (fp, exporter) = (candidate.fp, candidate.exporter.clone());
        // A caller greets first, and a link nobody greeted on is for nothing
        // else: one that says another thing is closed, and holds none of the
        // places callers have. A sealed charter alone comes bare.
        let first = matches!(frame.frame, Some(link_frame::Frame::PairHello(_) | link_frame::Frame::SealedCharter(_) | link_frame::Frame::Bye(_)));
        if !first && self.relation_of_link(link).is_none() {
            bye(link, "a caller greets first", out);
            self.links.remove(&link);
            return;
        }
        match frame.frame {
            Some(link_frame::Frame::PairHello(hello)) => self.greeted(now, link, hello, out),
            Some(link_frame::Frame::PairCommit(commit)) => {
                let stranger = !self.knows_who_greeted(link, &fp);
                let Some(invited) = &mut self.invited else { return };
                if invited.inviter.link != Some(link) || !matches!(invited.inviter.pair, Pair::New) {
                    return;
                }
                // The invited side counts too: whoever calls it begins the pairings.
                if invited.inviter.pairings >= PAIRINGS_MAX {
                    self.drop_invitation(&paired_too_often(), out);
                    return;
                }
                // And it counts them over the opening: a caller that ends a
                // pairing can begin the next as another invitation, or as
                // another machine.
                if stranger && self.begun_since_opened >= PAIRINGS_MAX {
                    self.open_until = None;
                    self.drop_invitation(&opened_too_often(), out);
                    return;
                }
                match pairing::Invited::answer(&commit, self.entropy.as_mut()) {
                    Ok((part, nonce)) => {
                        self.begun_since_opened += u32::from(stranger);
                        invited.inviter.pairings += 1;
                        invited.inviter.pair = Pair::Answered(part);
                        // It stands as pairing again, as at the invitation's
                        // first: a link that goes down then begins the
                        // pairing anew here too. Left as calling, this side
                        // kept the pairing that had ended, and answered no
                        // later commitment.
                        invited.inviter.standing = Standing::Pairing;
                        invited.inviter.since = now;
                        out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::PairNonce(nonce)) });
                    }
                    Err(fault) => self.fail(&fp, &fault.to_string(), out),
                }
            }
            Some(link_frame::Frame::PairNonce(nonce)) => {
                let me = self.me;
                let knows = self.knows_who_greeted(link, &fp);
                let Some(relation) = self.relation_of_link(link) else { return };
                let Pair::Committed(_) = &relation.pair else { return };
                let Pair::Committed(inviter) = std::mem::replace(&mut relation.pair, Pair::New) else { return };
                match inviter.reveal(&exporter, &nonce, &me, &fp, &relation.invite_id) {
                    Ok((reveal, code)) => {
                        relation.pair = Pair::Code { code, mine: knows, theirs: false };
                        out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::PairReveal(reveal)) });
                        if knows {
                            out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::PairVerdict(PairVerdict { answer: PairAnswer::Confirm as i32 })) });
                        }
                        out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
                    }
                    Err(fault) => self.fail(&fp, &fault.to_string(), out),
                }
            }
            Some(link_frame::Frame::PairReveal(reveal)) => {
                let me = self.me;
                let knows = self.knows_who_greeted(link, &fp);
                let Some(invited) = &mut self.invited else { return };
                if invited.inviter.link != Some(link) {
                    return;
                }
                let Pair::Answered(_) = &invited.inviter.pair else { return };
                let Pair::Answered(part) = std::mem::replace(&mut invited.inviter.pair, Pair::New) else { return };
                match part.revealed(&exporter, &reveal, &fp, &me, &invited.inviter.invite_id) {
                    Ok(code) => {
                        invited.inviter.pair = Pair::Code { code, mine: knows, theirs: false };
                        if knows {
                            out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::PairVerdict(PairVerdict { answer: PairAnswer::Confirm as i32 })) });
                        }
                        out.push(LobbyOut::Event(LobbyEvent::Invitation(invited.inviter.row())));
                    }
                    Err(fault) => self.fail(&fp, &fault.to_string(), out),
                }
            }
            Some(link_frame::Frame::PairVerdict(verdict)) => {
                let Some(relation) = self.relation_of_link(link) else { return };
                let Pair::Code { theirs, .. } = &mut relation.pair else { return };
                if verdict.answer == PairAnswer::Confirm as i32 {
                    *theirs = true;
                    self.paired_when_both_confirmed(&fp, now, wall_ms, out);
                } else {
                    self.fail(&fp, "its operator found another code there: someone may sit between the two machines", out);
                }
            }
            Some(link_frame::Frame::CharterProposal(proposal)) => self.proposed(link, &fp, &proposal, out),
            Some(link_frame::Frame::Acceptance(acceptance)) => self.answered_by(link, &acceptance, out),
            Some(link_frame::Frame::SealedCharter(sealed)) => self.sealed(link, &fp, sealed, out),
            Some(link_frame::Frame::Bye(said)) => {
                let why = format!("the other machine ended it, saying: {}", said.reason.chars().filter(|c| !c.is_control()).take(RELAYED_MAX).collect::<String>());
                // It ends what this link was for. On another it says nothing
                // of the invitation: a call that was meant for a machine
                // that had this address before, or one that was replaced.
                let is_its_link = self.relation_of_link(link).is_some();
                self.links.remove(&link);
                out.push(LobbyOut::LinkClose { link, reason: "the other machine said goodbye".to_string() });
                if is_its_link {
                    self.fail(&fp, &why, out);
                }
            }
            // What a candidate link does not carry.
            _ => {}
        }
        self.propose_when_all_are_paired(wall_ms, out);
    }

    /// The other end said who it is and what it calls for.
    fn greeted(&mut self, now: Time, link: LinkId, hello: PairHello, out: &mut Vec<LobbyOut>) {
        let Some(candidate) = self.links.get(&link) else { return };
        let (fp, ca_certificate, from) = (candidate.fp, candidate.ca_certificate.clone(), candidate.from.clone());
        if hello.invite_id.len() != INVITE_ID_LEN || !instance_name_ok(&hello.instance) || hello.soul_sha256.len() != 32 {
            bye(link, "its greeting is not one", out);
            self.links.remove(&link);
            return;
        }
        let identity = Machine_ { instance: hello.instance.clone(), ca_key_sha256: fp.0.to_vec(), ca_certificate, soul_sha256: hello.soul_sha256.clone() };
        let its_reach = u16::try_from(hello.link_port).ok().filter(|port| *port != 0).map(|port| Endpoint { ip: from.ip.clone(), scope: from.scope, port: u32::from(port) });

        // The answer to a call this machine made.
        if let Some(relation) = self.relation_of_link(link) {
            if relation.identity.as_ref().is_some_and(|held| !is_name_in_epoch(&held.instance, &identity.instance)) {
                // A machine keeps its name while an invitation stands. What
                // is held is the charter's name for it after a restart: one
                // of two that call themselves the same has a number there.
                let fp = relation.fp;
                if let Some(fp) = fp {
                    self.fail(&fp, "it calls itself by another name than before", out);
                }
                return;
            }
            relation.identity = Some(identity);
            out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
            return;
        }

        if !hello.leads {
            // A machine this one invited calls back.
            let epoch_name = self.draft.as_ref().map(|draft| draft.name.clone()).unwrap_or_default();
            let place = self.draft.as_ref().and_then(|draft| draft.invited.iter().position(|relation| relation.invite_id == hello.invite_id && relation.fp == Some(fp)));
            let (Some(place), Some(draft)) = (place, &mut self.draft) else {
                bye(link, "no invitation of this instance is the one it names", out);
                self.links.remove(&link);
                return;
            };
            let relation = &mut draft.invited[place];
            // Both called at one moment: the call of the machine that forms
            // the epoch stands at both ends. Each took the other's, and
            // closed its own, for as long as the two called in step.
            if relation.link.is_some() && relation.called_up.is_some_and(|at| now.since(at) < CROSSED_WITHIN_MS) {
                out.push(LobbyOut::LinkClose { link, reason: "this machine's own call came about at the same moment".to_string() });
                self.links.remove(&link);
                return;
            }
            relation.called_up = None;
            if let Some(old) = relation.moves_to(link) {
                out.push(LobbyOut::LinkClose { link: old, reason: "the machine called again".to_string() });
                self.links.remove(&old);
            }
            if relation.reach.is_none() {
                relation.reach = its_reach;
            }
            let invite_id = relation.invite_id.clone();
            let unpaired = relation.standing == Standing::Calling;
            let reply = self.hello(&invite_id, &epoch_name, true);
            out.push(LobbyOut::LinkSend { link, frame: reply });
            // It called back before the two were paired (the link went
            // down while the pairing ran, and its call came first): the
            // pairing begins on this link. With nothing begun here the
            // inviter held a link, called no more, and the invitation
            // stood still until its time ran out.
            if unpaired {
                self.begin_pairing(now, link, &fp, out);
            } else {
                self.send_what_is_owed(link, out);
            }
            return;
        }

        // An invitation; one that was declined here is answered again.
        if let Some(declined) = self.declined.iter().find(|declined| declined.machine == fp && declined.invite_id == hello.invite_id) {
            let Some(answer) = &declined.answer else {
                bye(link, &declined.why, out);
                self.links.remove(&link);
                return;
            };
            let answer = frame_of(link_frame::Frame::Acceptance(answer.clone()));
            let reply = self.hello(&hello.invite_id, "", false);
            out.push(LobbyOut::LinkSend { link, frame: reply });
            out.push(LobbyOut::LinkSend { link, frame: answer });
            out.push(LobbyOut::LinkClose { link, reason: "declined".to_string() });
            self.links.remove(&link);
            return;
        }
        if self.draft.is_some() {
            bye(link, "this instance forms an epoch of its own", out);
            self.links.remove(&link);
            return;
        }
        if let Some(invited) = &mut self.invited {
            if invited.inviter.invite_id != hello.invite_id || invited.inviter.fp != Some(fp) {
                bye(link, "this instance has another invitation before it", out);
                self.links.remove(&link);
                return;
            }
            // The inviter calls again.
            if let Some(old) = invited.inviter.moves_to(link) {
                out.push(LobbyOut::LinkClose { link: old, reason: "the machine called again".to_string() });
                self.links.remove(&old);
            }
            let own = invited.own.clone();
            let reply = self.hello(&hello.invite_id, "", false);
            out.push(LobbyOut::LinkSend { link, frame: reply });
            if let Some(own) = own {
                out.push(LobbyOut::LinkSend { link, frame: frame_of(link_frame::Frame::Acceptance(own)) });
            }
            return;
        }
        if !self.is_open(now) && !self.knows_as(&fp, &hello.instance) {
            bye(link, "this instance is not open to an invitation: its operator opens it on its swarm page", out);
            self.links.remove(&link);
            return;
        }
        let mut inviter = Relation::new(hello.invite_id.clone(), Some(fp), its_reach, now);
        inviter.identity = Some(identity);
        inviter.link = Some(link);
        inviter.standing = Standing::Pairing;
        out.push(LobbyOut::Event(LobbyEvent::Invitation(inviter.row())));
        self.invited = Some(Invited { inviter, epoch_name: hello.epoch_name, charter: None, member: 0, own: None });
        let reply = self.hello(&hello.invite_id, "", false);
        out.push(LobbyOut::LinkSend { link, frame: reply });
    }

    /// Both operators confirmed the code, or neither had to: the two
    /// machines are paired.
    fn paired_when_both_confirmed(&mut self, peer: &KeyFp, _now: Time, wall_ms: u64, out: &mut Vec<LobbyOut>) {
        let relations = self.draft.iter_mut().flat_map(|draft| draft.invited.iter_mut()).chain(self.invited.iter_mut().map(|invited| &mut invited.inviter));
        let Some(relation) = relations.into_iter().find(|relation| relation.fp.as_ref() == Some(peer)) else { return };
        if !matches!(relation.pair, Pair::Code { mine: true, theirs: true, .. }) {
            return;
        }
        let Some(identity) = relation.identity.clone() else { return };
        relation.pair = Pair::Done;
        relation.standing = Standing::Paired;
        out.push(LobbyOut::Event(LobbyEvent::Paired { fp: *peer, name: identity.instance.clone(), ca_certificate: identity.ca_certificate.clone() }));
        out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
        // A pairing that is finished takes one off, where it was counted: at
        // the invited machine.
        let held = self.known.insert(*peer, Known { name: identity.instance.clone(), ca_certificate: identity.ca_certificate });
        if held.is_none_or(|held| held.name != identity.instance) && self.invited.is_some() {
            self.begun_since_opened = self.begun_since_opened.saturating_sub(1);
        }
        self.propose_when_all_are_paired(wall_ms, out);
    }

    /// With every invited machine paired or out, the inviter writes the
    /// charter and proposes it: to each of them, and to its own soul.
    fn propose_when_all_are_paired(&mut self, wall_ms: u64, out: &mut Vec<LobbyOut>) {
        let Some(draft) = &mut self.draft else { return };
        if draft.charter.is_some() || draft.invited.iter().any(|relation| matches!(relation.standing, Standing::Calling | Standing::Pairing)) {
            return;
        }
        let paired: Vec<usize> = (0..draft.invited.len()).filter(|place| draft.invited[*place].standing == Standing::Paired).collect();
        if paired.is_empty() {
            // The rows end with what was being formed, and the note is what
            // the operator is left with: what the machines answered goes
            // into it, each answer once.
            let mut answers: Vec<&str> = draft.invited.iter().map(|relation| relation.why.as_str()).filter(|why| !why.is_empty()).collect();
            answers.dedup();
            let note = if answers.is_empty() { NONE_PAIRED.to_string() } else { format!("{NONE_PAIRED} ({})", answers.join("; ")) };
            self.drop_draft_noting(NONE_PAIRED, note, out);
            return;
        }
        let mut members = vec![Machine_ {
            instance: self.machine.instance.clone(),
            ca_key_sha256: self.me.0.to_vec(),
            ca_certificate: self.machine.ca_certificate.clone(),
            soul_sha256: self.machine.soul_sha256.clone(),
        }];
        // A name is one machine's in an epoch. Two instances that call
        // themselves the same are told apart here, in the order they were
        // invited: the second is "<name>-2", and so on. The charter says
        // so to every member, and each one's soul reads it.
        for mut identity in paired.iter().filter_map(|place| draft.invited[*place].identity.clone()) {
            identity.instance = name_in_epoch(&identity.instance, members.iter().map(|member| member.instance.as_str()));
            members.push(identity);
        }
        let charter = Charter {
            epoch_id: draft.epoch.0.to_vec(),
            name: draft.name.clone(),
            goal: draft.goal.clone(),
            order: (0..members.len() as u32).collect(),
            members,
            turn_bound: draft.bound,
            frame: Some(draft.frame.clone()),
            formed_wall_ms: wall_ms,
            sealed_as_a_set: true,
            build: self.machine.build.clone(),
        };
        let view = match CharterView::read(&charter.encode_to_vec(), self.trust.as_ref()) {
            Ok(view) => view,
            Err(fault) => {
                self.drop_draft(&format!("its charter cannot be written: {}", fault.0), out);
                return;
            }
        };
        for (member, place) in paired.iter().enumerate() {
            draft.places[*place] = Some(member + 1);
            draft.invited[*place].standing = Standing::Proposed;
        }
        out.push(LobbyOut::Event(LobbyEvent::Charter { charter: view.bytes.clone(), member: 0, leads: true }));
        draft.charter = Some(view);
        let links: Vec<LinkId> = draft.invited.iter().filter_map(|relation| relation.link).collect();
        for relation in &draft.invited {
            out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
        }
        for link in links {
            self.send_what_is_owed(link, out);
        }
        out.push(LobbyOut::Keep(self.pending()));
    }

    /// The inviter's charter arrived at a machine it paired with.
    fn proposed(&mut self, link: LinkId, fp: &KeyFp, proposal: &CharterProposal, out: &mut Vec<LobbyOut>) {
        let me = self.me;
        let name = self.machine.instance.clone();
        let seal = self.machine.soul_sha256.clone();
        let build = self.machine.build.clone();
        let Some(invited) = &mut self.invited else { return };
        if invited.inviter.link != Some(link) || !matches!(invited.inviter.standing, Standing::Paired | Standing::Proposed) || invited.own.is_some() {
            return;
        }
        let member = proposal.member as usize;
        let read = CharterView::read(&proposal.charter, self.trust.as_ref()).map_err(|fault| fault.0).and_then(|view| {
            // Its name there is the one it gave, or that name told apart from an equal one.
            let names_me = view.fps.get(member) == Some(&me) && is_name_in_epoch(view.name(member), &name);
            let led_by_it = view.fps.get(view.leader_of(1)) == Some(fp);
            // The seal at this machine's place is its own soul's: the
            // acceptance this machine signs attests it, and a member never
            // acts on a judgment its soul did not give.
            let sealed_mine = view.charter.members.get(member).is_some_and(|machine| machine.soul_sha256 == seal);
            if !names_me {
                Err("it does not name this machine where it says it does".to_string())
            } else if !led_by_it {
                Err("the machine that sent it is not the one that leads it".to_string())
            } else if view.charter.name != invited.epoch_name {
                Err("it is of another epoch than the invitation".to_string())
            } else if !sealed_mine {
                Err("it carries another soul's seal at this machine's place".to_string())
            } else if shown_as_one_of(&self.put_away, view.epoch.0.as_slice()) {
                // The id is its inviter's to draw, and one this machine
                // held before would begin an epoch in the place of that one.
                Err("it names an epoch this machine held before and put away".to_string())
            } else {
                Ok(view)
            }
        });
        match read {
            // Before the soul is asked: no judgment is made of a charter
            // this machine cannot take part in. The sentence goes to the
            // inviter whole, which cuts it at 120 characters.
            Ok(view) if !builds::same_build(&view.charter.build, &build) => self.fail(fp, &builds::not_this_build(&view.charter.build, &build), out),
            Ok(view) => {
                if invited.charter.as_ref().is_some_and(|held| held.sha256 != view.sha256) {
                    self.fail(fp, "it proposed a second charter", out);
                    return;
                }
                let first = invited.charter.is_none();
                invited.inviter.standing = Standing::Proposed;
                invited.member = member;
                invited.charter = Some(view.clone());
                if first {
                    out.push(LobbyOut::Event(LobbyEvent::Charter { charter: view.bytes, member, leads: false }));
                    out.push(LobbyOut::Event(LobbyEvent::Invitation(invited.inviter.row())));
                    out.push(LobbyOut::Keep(self.pending()));
                }
            }
            Err(why) => self.fail(fp, &format!("its charter is not one this machine can take: {why}"), out),
        }
    }

    /// An invited machine's answer arrived at the inviter.
    fn answered_by(&mut self, link: LinkId, acceptance: &Acceptance, out: &mut Vec<LobbyOut>) {
        let Some(draft) = &mut self.draft else { return };
        let Some(place) = draft.invited.iter().position(|relation| relation.link == Some(link)) else { return };
        let (Some(view), Some(member)) = (&draft.charter, draft.places[place]) else { return };
        let relation = &mut draft.invited[place];
        if relation.answer.as_ref() == Some(acceptance) {
            return;
        }
        let read = read_acceptance(view, acceptance, self.trust.as_ref());
        // The answer that came first stands, but for one thing: an
        // acceptance is taken back by a decline until the epoch begins.
        let taken_back = relation.standing == Standing::Accepted && read.as_ref().is_ok_and(|answer| answer.member == member && !answer.accepted);
        if relation.answer.is_some() && !taken_back {
            return;
        }
        match read {
            Ok(answer) if answer.member == member => {
                relation.standing = if answer.accepted { Standing::Accepted } else { Standing::Declined };
                relation.why.clear();
                relation.clearance = Some(answer.clearance);
                relation.answer = Some(acceptance.clone());
                out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
                out.push(LobbyOut::Keep(self.pending()));
            }
            Ok(_) => {
                let fp = relation.fp;
                if let Some(fp) = fp {
                    self.fail(&fp, "it answered in another machine's place", out);
                }
            }
            Err(fault) => {
                let fp = relation.fp;
                if let Some(fp) = fp {
                    self.fail(&fp, &format!("its answer does not verify: {}", fault.0), out);
                }
            }
        }
    }

    /// The sealed charter arrived at a machine that accepted, or at one
    /// that forms nothing and holds no invitation: that one is handed to
    /// the node.
    fn sealed(&mut self, link: LinkId, fp: &KeyFp, sealed: SealedCharter, out: &mut Vec<LobbyOut>) {
        if self.invited.is_none() && self.draft.is_none() {
            out.push(LobbyOut::Handed { link, fp: *fp, sealed });
            return;
        }
        // An answer that is kept beside an invitation is an acceptance: a
        // decline ends it. Without one a sealed charter is nothing to this
        // machine, and a link that brought it alone is done.
        let accepted = self.invited.as_ref().and_then(|invited| Some((invited.charter.as_ref()?, invited.own.as_ref()?)));
        let Some((view, own)) = accepted else {
            if self.relation_of_link(link).is_none() {
                bye(link, "this instance accepted no such charter", out);
                self.links.remove(&link);
            }
            return;
        };
        // It is taken on any link, not the inviter's alone: the inviter may
        // have started again since and forgotten whom it owed, and another
        // member hands it. The charter is the one accepted here, with this
        // machine's own answer in it, whoever brings it.
        let holds = Sealed::read(&sealed, self.trust.as_ref()).map_err(|fault| fault.0).and_then(|read| {
            if read.view.sha256 != view.sha256 {
                Err("it is of another charter than the one this machine accepted".to_string())
            } else if !sealed.acceptances.contains(own) {
                Err("this machine's own answer is not in it".to_string())
            } else {
                Ok(read)
            }
        });
        match holds {
            Ok(read) => {
                self.invited = None;
                // Every link of the forming ends with it, as at the machine
                // that began the epoch: the members' own links follow, and
                // nothing is handed to this machine as to one in no epoch.
                for link in std::mem::take(&mut self.links).into_keys() {
                    out.push(LobbyOut::LinkClose { link, reason: "the epoch began".to_string() });
                }
                // In this order, as at the machine that began it.
                out.push(LobbyOut::Sealed { sealed, read: Box::new(read), owed: Vec::new() });
                out.push(LobbyOut::Keep(self.pending()));
            }
            Err(why) => {
                self.fail(fp, &format!("the sealed charter it sent does not hold: {why}"), out);
                if self.links.remove(&link).is_some() {
                    out.push(LobbyOut::LinkClose { link, reason: "the sealed charter it brought does not hold".to_string() });
                }
            }
        }
    }

    // ----- what ends

    fn fail_at(&mut self, place: usize, why: &str, out: &mut Vec<LobbyOut>) {
        let Some(draft) = &mut self.draft else { return };
        let Some(relation) = draft.invited.get_mut(place) else { return };
        if !relation.live() {
            return;
        }
        relation.standing = Standing::Failed;
        relation.why = why.to_string();
        relation.pair = Pair::Done;
        relation.dial = None;
        // Its answer goes with it: an epoch begins with the machines whose
        // rows say that they accepted, and this one may have gone into
        // another meanwhile. One that stands by its answer gives it again
        // when it calls.
        relation.answer = None;
        if let Some(link) = relation.link.take() {
            bye(link, why, out);
            self.links.remove(&link);
        }
        out.push(LobbyOut::Event(LobbyEvent::Invitation(relation.row())));
        out.push(LobbyOut::Keep(self.pending()));
    }

    /// An invitation with `peer` failed: on the inviter that machine is
    /// out of what is formed, on an invited machine the invitation is
    /// over.
    fn fail(&mut self, peer: &KeyFp, why: &str, out: &mut Vec<LobbyOut>) {
        if let Some(draft) = &self.draft {
            if let Some(place) = draft.invited.iter().position(|relation| relation.fp.as_ref() == Some(peer)) {
                self.fail_at(place, why, out);
            }
        } else if self.invited.as_ref().is_some_and(|invited| invited.inviter.fp.as_ref() == Some(peer)) {
            self.drop_invitation(why, out);
        }
    }

    fn drop_invitation(&mut self, why: &str, out: &mut Vec<LobbyOut>) {
        let Some(mut invited) = self.invited.take() else { return };
        if let Some(link) = invited.inviter.link.take() {
            bye(link, why, out);
            self.links.remove(&link);
        }
        invited.inviter.standing = Standing::Failed;
        invited.inviter.why = why.to_string();
        out.push(LobbyOut::Event(LobbyEvent::Invitation(invited.inviter.row())));
        out.push(LobbyOut::Keep(self.pending()));
        out.push(LobbyOut::Event(LobbyEvent::Dropped(why.to_string())));
    }

    fn drop_draft(&mut self, why: &str, out: &mut Vec<LobbyOut>) {
        self.drop_draft_noting(why, why.to_string(), out);
    }

    /// Ends what is being formed: the machines that are still linked are
    /// told `why`, and the operator is left with `note`.
    fn drop_draft_noting(&mut self, why: &str, note: String, out: &mut Vec<LobbyOut>) {
        let Some(mut draft) = self.draft.take() else { return };
        for relation in &mut draft.invited {
            if let Some(link) = relation.link.take() {
                bye(link, why, out);
                self.links.remove(&link);
            }
        }
        out.push(LobbyOut::Keep(self.pending()));
        out.push(LobbyOut::Event(LobbyEvent::Dropped(note)));
    }

    // ----- across a restart

    /// What is kept for a restart of the service: what is formed here, once
    /// its charter is proposed, and the last declines.
    pub fn pending(&self) -> Option<Pending> {
        let given = |declined: &Decline| DeclinedInvitation { machine: declined.machine.0.to_vec(), invite_id: declined.invite_id.clone(), answer: declined.answer.clone(), why: declined.why.clone() };
        let declined: Vec<DeclinedInvitation> = self.declined.iter().map(given).collect();
        match self.formed() {
            None if declined.is_empty() => None,
            formed => Some(Pending { declined, ..formed.unwrap_or_default() }),
        }
    }

    /// What is formed here, or was accepted: nothing before a charter is
    /// proposed, since what comes before it needs the links.
    fn formed(&self) -> Option<Pending> {
        let reach_of = |member: usize, relation: &Relation| PeerEndpoints { member: member as u32, endpoints: relation.reach.iter().cloned().collect() };
        if let Some(draft) = &self.draft {
            let view = draft.charter.as_ref()?;
            let mut invite_ids = vec![Vec::new(); view.len()];
            let mut reach = Vec::new();
            let mut answers = Vec::new();
            for (place, relation) in draft.invited.iter().enumerate() {
                let Some(member) = draft.places[place] else { continue };
                invite_ids[member].clone_from(&relation.invite_id);
                reach.push(reach_of(member, relation));
                answers.extend(relation.answer.clone());
            }
            return Some(Pending { leads: true, charter: view.bytes.clone(), member: 0, acceptance: draft.own.clone(), answers, reach, invite_ids, declined: Vec::new() });
        }
        let invited = self.invited.as_ref()?;
        let view = invited.charter.as_ref()?;
        let leader = view.leader_of(1);
        let mut invite_ids = vec![Vec::new(); view.len()];
        invite_ids[invited.member].clone_from(&invited.inviter.invite_id);
        Some(Pending {
            leads: false,
            charter: view.bytes.clone(),
            member: invited.member as u32,
            acceptance: invited.own.clone(),
            answers: Vec::new(),
            reach: vec![reach_of(leader, &invited.inviter)],
            invite_ids,
            declined: Vec::new(),
        })
    }

    /// Ends what was formed here, or accepted, on another build than this
    /// start's: an epoch's machines all run one (`builds`), and its charter
    /// names the one it was written under. An epoch that had begun is held
    /// apart; what had not is over, and the machine that forms it reads why
    /// when it calls. The operator is left with the same words.
    pub fn end_what_another_build_formed(&mut self, out: &mut Vec<LobbyOut>) {
        let of_another = self.charter().map(|view| &view.charter.build).filter(|build| !builds::same_build(build, &self.machine.build));
        let Some(why) = of_another.map(|build| builds::not_this_build(build, &self.machine.build)) else { return };
        if self.draft.is_some() {
            self.drop_draft(&why, out);
            return;
        }
        let declined = self.invited.as_ref().and_then(|invited| invited.inviter.fp.map(|machine| Decline { machine, invite_id: invited.inviter.invite_id.clone(), answer: None, why: why.clone() }));
        self.keep_decline(declined);
        self.drop_invitation(&why, out);
    }

    /// The invitations that were declined here before the service was
    /// restarted: a machine that was away then calls again for its own.
    pub fn declined_before(&mut self, declined: &[DeclinedInvitation]) {
        for declined in declined {
            self.keep_decline(KeyFp::from_slice(&declined.machine).map(|machine| Decline { machine, invite_id: declined.invite_id.clone(), answer: declined.answer.clone(), why: declined.why.clone() }));
        }
    }

    /// Takes up what was being formed before the service was restarted. The
    /// links are gone: the machines are called again.
    pub fn resume(&mut self, pending: &Pending, now: Time) -> Result<(), String> {
        if pending.charter.is_empty() {
            return Ok(());
        }
        let view = CharterView::read(&pending.charter, self.trust.as_ref()).map_err(|fault| fault.0)?;
        let member = pending.member as usize;
        if view.fps.get(member) != Some(&self.me) {
            return Err("what was kept is of another machine".to_string());
        }
        let reach = |member: usize| pending.reach.iter().find(|reach| reach.member as usize == member).and_then(|reach| reach.endpoints.first().cloned());
        // An invitation's id is kept at the invited machine's place.
        let relation_of = |member: usize, invited: usize| -> Relation {
            let invite_id = pending.invite_ids.get(invited).cloned().unwrap_or_default();
            let mut relation = Relation::new(invite_id, Some(view.fps[member]), reach(member), now);
            relation.identity = Some(view.charter.members[member].clone());
            relation.pair = Pair::Done;
            relation.standing = Standing::Proposed;
            relation
        };
        if pending.leads {
            if member != view.leader_of(1) {
                return Err("what was kept says this machine leads, and the charter does not".to_string());
            }
            let mut invited = Vec::new();
            let mut places = Vec::new();
            for other in (0..view.len()).filter(|other| *other != member) {
                let mut relation = relation_of(other, other);
                for acceptance in &pending.answers {
                    if let Ok(answer) = read_acceptance(&view, acceptance, self.trust.as_ref())
                        && answer.member == other
                    {
                        relation.standing = if answer.accepted { Standing::Accepted } else { Standing::Declined };
                        relation.clearance = Some(answer.clearance);
                        relation.answer = Some(acceptance.clone());
                    }
                }
                invited.push(relation);
                places.push(Some(other));
            }
            let charter = &view.charter;
            self.draft = Some(Draft {
                epoch: view.epoch,
                name: charter.name.clone(),
                goal: charter.goal.clone(),
                bound: charter.turn_bound,
                frame: charter.frame.clone().unwrap_or_default(),
                invited,
                places,
                judgment: pending.acceptance.as_ref().and_then(clearance_of),
                own: pending.acceptance.clone(),
                charter: Some(view),
            });
        } else {
            let mut inviter = relation_of(view.leader_of(1), member);
            if pending.acceptance.is_some() {
                inviter.standing = Standing::Accepted;
                // What its soul said goes with a decline, now too.
                inviter.clearance = pending.acceptance.as_ref().and_then(clearance_of);
            }
            self.invited = Some(Invited { inviter, epoch_name: view.charter.name.clone(), member, own: pending.acceptance.clone(), charter: Some(view) });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::fake::{self, FakeLeaf, FakeTrust};
    use crate::proto::Verdict;
    use crate::sim::Rng;

    const NAMES: [&str; 4] = ["Embra", "Aspen", "Cerulean", "Delta"];

    fn reach_of(machine: usize) -> Endpoint {
        Endpoint { ip: vec![192, 0, 2, 110 + machine as u8], scope: 0, port: 3347 }
    }

    fn allow() -> Clearance {
        Clearance { verdict: Verdict::Allow as i32, rationale: "Within what this soul allows.".into(), soul_lines: Vec::new(), judge: "anthropic fable-5.2".into(), judged_wall_ms: 1 }
    }

    /// An operator's decline is sealed with what this instance's soul said
    /// of the charter and the operator's words first, and without a
    /// judgment as unjudged with the operator's words: never as a judgment
    /// of nobody's (the swarm tracker's #8). The words were dropped before.
    #[test]
    fn an_operators_decline_carries_the_souls_judgment_and_the_operators_words() {
        let declined = |noted: Option<Clearance>, note: &str| -> Clearance {
            let mut room = Room::new(2);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            room.form(&[1]).unwrap();
            room.confirm_both(0, 1);
            assert!(room.lobbies[1].charter().is_some(), "the charter is before the invited instance");
            if let Some(noted) = noted {
                room.with(1, |lobby, _, _, outs| lobby.note(noted, outs));
            }
            room.with(1, |lobby, _, _, outs| lobby.void(WALL + 5, note, outs)).unwrap();
            let row = room.row(0, 1);
            assert_eq!(row.standing, Standing::Declined);
            row.clearance.expect("the decline carries a clearance")
        };
        let escalated = Clearance { verdict: Verdict::Escalate as i32, rationale: "The goal touches what I keep for my operator.".into(), soul_lines: vec!["I keep what my operator tells me.".into()], ..allow() };
        let sealed = declined(Some(escalated.clone()), "  its goal is not mine to serve ");
        assert_eq!(
            sealed,
            Clearance { rationale: "Its operator declined: its goal is not mine to serve. Its soul had said: The goal touches what I keep for my operator.".into(), ..escalated },
            "the soul's verdict, judge, lines and time, with the operator's words first"
        );
        let sealed = declined(None, "not this week");
        assert_eq!(sealed, Clearance { verdict: Verdict::Unjudged as i32, rationale: "Its operator declined: not this week.".into(), soul_lines: Vec::new(), judge: String::new(), judged_wall_ms: WALL + 5 });
        assert_eq!(declined(None, "").rationale, "Its operator declined.");
        let long = "x".repeat(DECLINE_WORDS_MAX + 10);
        assert_eq!(declined(None, &long).rationale, format!("Its operator declined: {}….", "x".repeat(DECLINE_WORDS_MAX)), "a cut is marked");
    }

    /// A note that no judgment was had, or none was asked for, is the page's,
    /// for while the operator decides. Its reason is not the soul's, and can be words
    /// that are not the OS's either: a model server's error, part of a
    /// reply that was no verdict. An operator's decline was sealed with it,
    /// and so the inviting machine read it, and every member once the
    /// epoch began. The decline is sealed as unjudged, with the operator's
    /// words alone, and no answer is sealed with such a note, or with a
    /// clearance that holds no verdict, whoever asks for it.
    #[test]
    fn no_answer_is_sealed_with_why_the_soul_could_not_be_asked() {
        let why = "the judgment could not be completed (provider error: HTTP 500: the judge at 192.0.2.7 is away)";
        let not_had = Clearance { verdict: Verdict::NotHad as i32, rationale: why.into(), soul_lines: Vec::new(), judge: String::new(), judged_wall_ms: WALL + 2 };
        let not_asked = Clearance { verdict: Verdict::NotAsked as i32, ..not_had.clone() };
        let unspecified = Clearance { rationale: why.into(), ..Default::default() };
        let unknown = Clearance { verdict: 99, rationale: why.into(), ..Default::default() };
        // A native model that was asked gave no verdict: an answer on that is the operator's to give, and the note's reason is no soul's word.
        let gave_none = Clearance { verdict: Verdict::Unjudged as i32, ..not_had.clone() };
        let invited = |noted: &Clearance| {
            let mut room = Room::new(2);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            room.form(&[1]).unwrap();
            room.confirm_both(0, 1);
            assert!(room.lobbies[1].charter().is_some(), "the charter is before the invited instance");
            room.with(1, |lobby, _, _, outs| lobby.note(noted.clone(), outs));
            room
        };

        // The operator declines: what the inviting machine is sent, whatever note that is no judgment was kept.
        for noted in [&not_had, &not_asked, &unspecified, &unknown, &gave_none] {
            let mut room = invited(noted);
            room.with(1, |lobby, _, _, outs| lobby.void(WALL + 5, "not this week", outs)).unwrap();
            let row = room.row(0, 1);
            assert_eq!(row.standing, Standing::Declined);
            assert_eq!(
                row.clearance.expect("the decline carries a clearance"),
                Clearance { verdict: Verdict::Unjudged as i32, rationale: "Its operator declined: not this week.".into(), soul_lines: Vec::new(), judge: String::new(), judged_wall_ms: WALL + 5 },
                "unjudged, with the operator's words alone (the note's verdict was {})",
                noted.verdict
            );
        }

        // The one place that seals an answer takes none of the four, for an acceptance or for a decline, at an
        // invited instance (1) and at the one that forms (0): nothing is written for a link or kept.
        let mut room = invited(&not_had);
        for machine in [1, 0] {
            for handed in [&not_had, &not_asked, &unspecified, &unknown] {
                for accept in [true, false] {
                    let (refused, sent) = room.with(machine, |lobby, _, _, outs| {
                        let before = outs.len();
                        (lobby.answer(accept, handed.clone(), outs), outs.len() - before)
                    });
                    assert!(refused.unwrap_err().starts_with("no judgment of the charter was handed over"), "machine {machine}, verdict {}, accept {accept}", handed.verdict);
                    assert_eq!(sent, 0, "nothing was written for a link or the page: machine {machine}, verdict {}, accept {accept}", handed.verdict);
                }
            }
        }
        assert_eq!(room.row(0, 1).standing, Standing::Proposed, "nothing was answered");
        // Both answer still, once their souls were asked.
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert_eq!(room.row(0, 1).standing, Standing::Accepted);
    }

    /// Machines with their lobbies, a bus that carries their beacons and
    /// candidate links between them: frames arrive at once and in order.
    struct Room {
        lobbies: Vec<Lobby>,
        beacons: Vec<Beacons>,
        bus: Vec<BusKey>,
        events: Vec<Vec<LobbyEvent>>,
        kept: Vec<Option<Pending>>,
        sealed: Vec<Option<SealedCharter>>,
        owed: Vec<Vec<Owed>>,
        /// A link's two ends, and whether what it carries is passed on.
        links: BTreeMap<LinkId, (usize, usize)>,
        next_link: LinkId,
        now: u64,
        /// Machines nothing reaches.
        down: Vec<bool>,
        /// What someone between two machines does to a link's exported secret: the two ends then have two.
        between: bool,
    }

    const WALL: u64 = 1_784_505_600_000;

    impl Room {
        fn lobby_of(machine: usize, start: u64) -> (Lobby, BusKey) {
            Self::lobby_called(machine, start, NAMES[machine])
        }

        /// The machine's lobby, with the name its instance gives itself:
        /// its CA and its certificate are the machine's own whatever it is called.
        fn lobby_called(machine: usize, start: u64, instance: &str) -> (Lobby, BusKey) {
            let mut seed = [0u8; 32];
            seed[0] = machine as u8 + 1;
            seed[1] = start as u8;
            let bus = BusKey::from_seed(&seed);
            let me = Machine {
                instance: instance.to_string(),
                ca_certificate: fake::ca(NAMES[machine]),
                soul_sha256: vec![machine as u8 + 7; 32],
                release: "0.33.0".to_string(),
                build: crate::builds::TEST_BUILD.to_string(),
                link_port: 3347,
            };
            let leaf = FakeLeaf(fake::leaf(NAMES[machine], start));
            let lobby = Lobby::new(me, StartId(start + 1_000 * machine as u64), bus.public().to_vec(), Box::new(FakeTrust), Box::new(leaf), Box::new(Rng(machine as u64 * 77 + start))).unwrap();
            (lobby, bus)
        }

        fn new(machines: usize) -> Self {
            Self::called(&NAMES[..machines])
        }

        fn called(names: &[&str]) -> Self {
            let machines = names.len();
            let (lobbies, bus): (Vec<Lobby>, Vec<BusKey>) = (0..machines).map(|machine| Self::lobby_called(machine, 1, names[machine])).unzip();
            let mut room = Self {
                beacons: (0..machines).map(|_| Beacons::default()).collect(),
                events: vec![Vec::new(); machines],
                kept: vec![None; machines],
                sealed: vec![None; machines],
                owed: vec![Vec::new(); machines],
                lobbies,
                bus,
                links: BTreeMap::new(),
                next_link: 1,
                now: 0,
                down: vec![false; machines],
                between: false,
            };
            room.hear_each_other();
            room
        }

        fn time(&self) -> Time {
            Time(self.now)
        }

        /// Every machine sends its beacon and every other one hears it.
        fn hear_each_other(&mut self) {
            for from in 0..self.lobbies.len() {
                if self.down[from] {
                    continue;
                }
                let lobby = &self.lobbies[from];
                let datagram = Beacons::datagram(lobby.machine(), &lobby.me(), lobby.start, &self.bus[from], self.time(), &[], lobby.is_open(self.time()));
                let Ok(wire::Datagram::Beacon(signed)) = wire::read(&datagram) else { panic!("a beacon") };
                for to in (0..self.lobbies.len()).filter(|to| *to != from) {
                    let lobby = &self.lobbies[to];
                    self.beacons[to].take(Time(self.now), &lobby.me(), &reach_of(from), signed, &|fp| lobby.knows(fp));
                }
            }
        }

        fn machine_at(&self, reach: &Endpoint) -> Option<usize> {
            (0..self.lobbies.len()).find(|machine| reach_of(*machine) == *reach)
        }

        fn act(&mut self, machine: usize, outs: Vec<LobbyOut>) {
            let mut todo: Vec<(usize, LobbyOut)> = outs.into_iter().map(|out| (machine, out)).rev().collect();
            while let Some((machine, out)) = todo.pop() {
                let mut made = Vec::new();
                let mut at = machine;
                match out {
                    LobbyOut::Dial { token, reach } => match self.machine_at(&reach).filter(|to| !self.down[*to] && !self.down[machine]) {
                        Some(to) => {
                            let link = self.next_link;
                            self.next_link += 1;
                            self.links.insert(link, (machine, to));
                            let secret = |end: u8| vec![if self.between { end } else { 0 } ^ link as u8; EXPORT_LEN];
                            let shown = |of: usize, end: u8| Shown { leaf: fake::leaf(NAMES[of], 1), ca_certificate: fake::ca(NAMES[of]), exporter: secret(end), from: reach_of(of) };
                            let (to_dialler, to_listener) = (shown(to, 1), shown(machine, 2));
                            let mut first = Vec::new();
                            self.lobbies[machine].link_up(Time(self.now), WALL, link, to_dialler, Some(token), &mut first);
                            let mut second = Vec::new();
                            self.lobbies[to].link_up(Time(self.now), WALL, link, to_listener, None, &mut second);
                            todo.extend(second.into_iter().map(|out| (to, out)).rev());
                            todo.extend(first.into_iter().map(|out| (machine, out)).rev());
                        }
                        None => self.lobbies[machine].dial_failed(token),
                    },
                    LobbyOut::LinkSend { link, frame } => {
                        if let Some((a, b)) = self.links.get(&link).copied() {
                            at = if a == machine { b } else { a };
                            if !self.down[at] {
                                self.lobbies[at].link_frame(Time(self.now), WALL, link, frame, &mut made);
                            }
                        }
                    }
                    LobbyOut::LinkClose { link, .. } => {
                        if let Some((a, b)) = self.links.remove(&link) {
                            for end in [a, b] {
                                self.lobbies[end].link_down(link);
                            }
                        }
                    }
                    LobbyOut::Keep(pending) => self.kept[machine] = pending,
                    LobbyOut::Event(event) => self.events[machine].push(event),
                    LobbyOut::Sealed { sealed, owed, .. } => {
                        self.owed[machine] = owed;
                        self.sealed[machine] = Some(sealed);
                    }
                    // The node's to decide (its tests take an epoch back).
                    LobbyOut::Handed { .. } => {}
                }
                todo.extend(made.into_iter().map(|out| (at, out)).rev());
            }
        }

        fn with<R>(&mut self, machine: usize, call: impl FnOnce(&mut Lobby, &Beacons, Time, &mut Vec<LobbyOut>) -> R) -> R {
            let mut outs = Vec::new();
            let result = call(&mut self.lobbies[machine], &self.beacons[machine], Time(self.now), &mut outs);
            self.act(machine, outs);
            result
        }

        fn run(&mut self, ms: u64) {
            for _ in 0..ms / 100 {
                self.now += 100;
                for machine in 0..self.lobbies.len() {
                    if !self.down[machine] {
                        self.with(machine, |lobby, _, now, outs| lobby.tick(now, WALL, outs));
                    }
                }
            }
        }

        /// Cuts every link of a machine, as its service stopping does.
        fn cut(&mut self, machine: usize) {
            let gone: Vec<LinkId> = self.links.iter().filter(|(_, ends)| ends.0 == machine || ends.1 == machine).map(|(link, _)| *link).collect();
            for link in gone {
                let (a, b) = self.links.remove(&link).unwrap();
                self.lobbies[a].link_down(link);
                self.lobbies[b].link_down(link);
            }
        }

        fn form(&mut self, invite: &[usize]) -> Result<(), String> {
            let fps: Vec<KeyFp> = invite.iter().map(|machine| self.lobbies[*machine].me()).collect();
            let form = Form { name: "atlas".into(), goal: "Map the three archives and say where they disagree.".into(), bound: 12, frame: Frame::default(), invite: fps.into_iter().map(Invite::Machine).collect() };
            self.with(0, |lobby, found, now, outs| lobby.form(now, found, form, outs))
        }

        fn row(&self, machine: usize, peer: usize) -> Row {
            let fp = self.lobbies[peer].me();
            self.lobbies[machine].rows().into_iter().find(|row| row.peer == Some(fp)).unwrap_or_else(|| panic!("machine {machine} has a row for {peer}"))
        }

        /// Both operators compare the code and find it the same.
        fn confirm_both(&mut self, a: usize, b: usize) {
            let (fa, fb) = (self.lobbies[a].me(), self.lobbies[b].me());
            self.with(a, |lobby, _, now, outs| lobby.confirm(&fb, true, now, WALL, outs)).unwrap();
            self.with(b, |lobby, _, now, outs| lobby.confirm(&fa, true, now, WALL, outs)).unwrap();
        }

        fn charter_before(&self, machine: usize) -> Option<(Vec<u8>, usize, bool)> {
            self.events[machine].iter().rev().find_map(|event| match event {
                LobbyEvent::Charter { charter, member, leads } => Some((charter.clone(), *member, *leads)),
                _ => None,
            })
        }
    }

    impl Beacons {
        /// A beacon as a machine takes it that has to do with nobody.
        fn hears(&mut self, now: Time, me: &KeyFp, from: &Endpoint, signed: &[u8]) -> Heard {
            self.take(now, me, from, signed, &|_| false)
        }
    }

    /// A machine of this instance's takes the place of one that is not in a
    /// list that is full: a beacon is signed by a key it carries itself, so
    /// one host fills the list with machines that are not there, and no
    /// machine that came after was listed.
    #[test]
    fn a_machine_that_is_known_takes_a_strangers_place_in_a_full_list() {
        let room = Room::new(2);
        let (lobby, them, mine) = (&room.lobbies[1], room.lobbies[1].me(), room.lobbies[0].me());
        let signed_of = |machine: &Machine, fp: &KeyFp| match wire::read(&Beacons::datagram(machine, fp, lobby.start, &room.bus[1], Time(1_000), &[], false)) {
            Ok(wire::Datagram::Beacon(signed)) => signed.to_vec(),
            other => panic!("a beacon: {other:?}"),
        };
        let stranger = |n: u8| KeyFp([n + 1; 32]);
        let mut heard = Beacons::default();
        for n in 0..FOUND_MAX as u8 {
            assert!(heard.hears(Time(u64::from(n)), &mine, &reach_of(2), &signed_of(lobby.machine(), &stranger(n))).news.is_some(), "{n}");
        }
        assert_eq!(heard.hears(Time(100), &mine, &reach_of(2), &signed_of(lobby.machine(), &stranger(200))), Heard::default(), "one more stranger has no place");
        assert_eq!(heard.hears(Time(100), &mine, &reach_of(1), &signed_of(lobby.machine(), &them)), Heard::default());

        let taken = heard.take(Time(100), &mine, &reach_of(1), &signed_of(lobby.machine(), &them), &|fp| *fp == them);
        assert_eq!((taken.news.map(|found| found.fp), taken.gone), (Some(them), Some(stranger(0))), "the one that was heard longest ago gives way");
        assert!(heard.found().count() == FOUND_MAX && heard.get(&stranger(0)).is_none());
        // A list of machines that are all this one's is full to the next.
        let taken = heard.take(Time(100), &mine, &reach_of(1), &signed_of(lobby.machine(), &stranger(201)), &|_| true);
        assert_eq!(taken, Heard::default());
    }

    /// Every machine with the swarm on says so on the bus, and the others
    /// list it with the address its beacon came from. What changes is
    /// news; the same again is not; a machine that falls silent is listed
    /// no longer; and a beacon is its sender's own or it is nothing.
    #[test]
    fn the_machines_on_the_bus_are_found_and_lost() {
        let mut room = Room::new(3);
        let listed: Vec<(String, Endpoint, bool)> = room.beacons[0].found().map(|found| (found.name.clone(), found.reach.clone(), found.open)).collect();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&("Aspen".to_string(), reach_of(1), false)) && listed.contains(&("Cerulean".to_string(), reach_of(2), false)));

        let (lobby, me) = (&room.lobbies[1], room.lobbies[1].me());
        let beacon = |now: u64, open: bool, tag: &[u8]| Beacons::datagram(lobby.machine(), &me, lobby.start, &room.bus[1], Time(now), tag, open);
        let signed_of = |datagram: &[u8]| match wire::read(datagram) {
            Ok(wire::Datagram::Beacon(signed)) => signed.to_vec(),
            other => panic!("a beacon: {other:?}"),
        };
        let mine = room.lobbies[0].me();
        let mut heard = Beacons::default();
        assert!(heard.hears(Time(0), &mine, &reach_of(1), &signed_of(&beacon(1_000, false, &[]))).news.is_some(), "a machine that is new");
        assert!(heard.hears(Time(100), &mine, &reach_of(1), &signed_of(&beacon(2_000, false, &[]))).news.is_none(), "the same again is no news");
        assert_eq!(heard.hears(Time(200), &mine, &reach_of(1), &signed_of(&beacon(1_500, true, &[]))), Heard::default(), "an older one is not taken");
        let opened = heard.hears(Time(300), &mine, &reach_of(1), &signed_of(&beacon(3_000, true, &[]))).news.expect("it is open now");
        assert!(opened.open && !opened.busy);
        assert!(heard.hears(Time(400), &mine, &reach_of(1), &signed_of(&beacon(4_000, true, &[9; 8]))).news.is_some_and(|found| found.busy), "it is in an epoch");
        // Another address while the one it is shown at is heard is kept for
        // calling; once that one is not heard, the machine is shown there.
        assert_eq!(heard.hears(Time(500), &mine, &reach_of(3), &signed_of(&beacon(5_000, true, &[9; 8]))), Heard { also: Some((me, reach_of(3))), ..Heard::default() });
        let moved = heard.hears(Time(401 + SHOWN_WHILE_HEARD_MS), &mine, &reach_of(3), &signed_of(&beacon(6_000, true, &[9; 8])));
        assert!(moved.news.is_some_and(|found| found.reach == reach_of(3)), "its address changed");

        // A beacon someone altered, and one's own.
        let mut altered = signed_of(&beacon(9_000, false, &[]));
        let last = altered.len() - 70;
        altered[last] ^= 1;
        assert_eq!(heard.hears(Time(7_500), &mine, &reach_of(1), &altered), Heard::default());
        assert_eq!(heard.hears(Time(7_500), &me, &reach_of(1), &signed_of(&beacon(9_000, false, &[]))), Heard::default(), "a machine does not list itself");

        assert!(heard.expire(Time(401 + SHOWN_WHILE_HEARD_MS + FOUND_FOR_MS)).is_empty());
        assert_eq!(heard.expire(Time(402 + SHOWN_WHILE_HEARD_MS + FOUND_FOR_MS)), [me]);
        assert_eq!(heard.found().count(), 0);
        room.run(100);
    }

    /// A link-local address, as a card of the receiving machine heard it.
    fn link_local(machine: usize, card: u32) -> Endpoint {
        let mut ip = vec![0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x02, 0x00, 0x5e, 0xff, 0xfe, 0x00, 0x53];
        ip.push(machine as u8);
        Endpoint { ip, scope: card, port: 3347 }
    }

    /// A machine heard at two places, as a machine on both families is, or
    /// one with two cards on the segment, is shown at one: a place takes
    /// the shown one's at once only when it is better (an IPv4 address, an
    /// IPv6 one, a link-local one), and otherwise once the shown one has
    /// not been heard for two beacons and a second. Each copy of a beacon
    /// counts as heard; a card is part of where it was heard.
    #[test]
    fn an_address_that_is_heard_no_longer_gives_way_to_the_one_that_is() {
        let room = Room::new(2);
        let (lobby, them) = (&room.lobbies[1], room.lobbies[1].me());
        let mine = room.lobbies[0].me();
        let signed = |session_ms: u64| match wire::read(&Beacons::datagram(lobby.machine(), &them, lobby.start, &room.bus[1], Time(session_ms), &[], false)) {
            Ok(wire::Datagram::Beacon(signed)) => signed.to_vec(),
            other => panic!("a beacon: {other:?}"),
        };
        let (v4, v6) = (reach_of(1), Endpoint { ip: vec![0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], scope: 0, port: 3347 });
        let (card3, card4) = (link_local(1, 3), link_local(1, 4));
        let mut heard = Beacons::default();
        let shown = |heard: &Beacons| heard.get(&them).map(|found| found.reach.clone());

        // First heard on a link-local address; its copy from the IPv4
        // address, a better place, is shown at once.
        assert!(heard.hears(Time(0), &mine, &card3, &signed(1_000)).news.is_some());
        assert!(heard.hears(Time(0), &mine, &v4, &signed(1_000)).news.is_some_and(|found| found.reach == v4), "a better place, from a copy");
        // Every later beacon, in either order: shown at the IPv4 address, the others kept for calling.
        for (n, order) in [[&card3, &v4], [&v4, &card3], [&v6, &v4], [&card4, &v6]].into_iter().enumerate() {
            let at = Time(3_000 * (n as u64 + 1));
            for place in order {
                let taken = heard.hears(at, &mine, place, &signed(1_000 + at.0));
                assert!(taken.news.is_none(), "{n}: {place:?}");
                assert_eq!(taken.also, (*place != v4).then(|| (them, place.clone())), "{n}");
            }
            assert_eq!(shown(&heard), Some(v4.clone()));
        }
        // No IPv4 copy came at 12 s: the last one was heard at 9 s. The
        // shown place holds for two beacons and a second from then: one
        // beacon lost there moves nothing.
        let last_heard = 9_000;
        assert_eq!(heard.hears(Time(15_000), &mine, &v6, &signed(16_000)), Heard { also: Some((them, v6.clone())), ..Heard::default() }, "the next beacon, 6 s after");
        let taken = heard.hears(Time(last_heard + SHOWN_WHILE_HEARD_MS), &mine, &v6, &signed(20_000));
        assert_eq!(taken, Heard { also: Some((them, v6.clone())), ..Heard::default() }, "a worse place while the shown one was heard 7 s ago");
        let taken = heard.hears(Time(last_heard + SHOWN_WHILE_HEARD_MS + 1), &mine, &card3, &signed(20_001));
        assert!(taken.news.is_some_and(|found| found.reach == card3), "the shown one is not heard: the place that is");
        // An IPv6 address is better than a link-local one, a card of the
        // same address no better: it waits for the shown card to be unheard.
        let at = last_heard + SHOWN_WHILE_HEARD_MS + 1;
        assert_eq!(heard.hears(Time(at + 100), &mine, &card4, &signed(20_100)).also, Some((them, card4.clone())));
        assert_eq!(shown(&heard), Some(card3.clone()));
        assert!(heard.hears(Time(at + 200), &mine, &v6, &signed(20_200)).news.is_some_and(|found| found.reach == v6));
        // The IPv4 address again: at once.
        assert!(heard.hears(Time(at + 300), &mine, &v4, &signed(20_300)).news.is_some_and(|found| found.reach == v4));
    }

    /// The whole way to an epoch: an instance forms one with two machines
    /// whose operators opened them; each pair compares one code; the
    /// charter names all three; each soul clears it and each operator
    /// accepts; the inviter starts, and every machine holds the same
    /// sealed charter, which the member's own reader takes.
    #[test]
    fn an_epoch_is_formed_by_pairing_proposing_and_answering() {
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        assert_eq!(room.lobbies[0].phase(), LobbyPhase::Forming);
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Invited);

        // One code a pair, the same at both ends, and another for the other pair.
        let codes: Vec<String> = [1, 2].iter().map(|machine| room.row(0, *machine).code).collect();
        for (n, machine) in [1, 2].into_iter().enumerate() {
            let at_the_inviter = room.row(0, machine);
            let at_the_invited = room.row(machine, 0);
            assert_eq!((at_the_inviter.standing, at_the_invited.standing), (Standing::Pairing, Standing::Pairing));
            assert_eq!(at_the_inviter.code, at_the_invited.code);
            assert_eq!(at_the_inviter.code.len(), 6);
            assert!(at_the_inviter.asks_code && at_the_invited.asks_code);
            assert_eq!((at_the_inviter.name.as_str(), at_the_invited.name.as_str()), (NAMES[machine], "Embra"));
            assert_eq!(codes[n], at_the_inviter.code);
        }
        assert_ne!(codes[0], codes[1]);
        assert!(room.lobbies[0].charter().is_none(), "no charter before every machine is paired");

        room.confirm_both(0, 1);
        assert_eq!(room.row(0, 1).standing, Standing::Paired);
        assert!(room.lobbies[0].charter().is_none(), "the third machine is not paired yet");
        room.confirm_both(0, 2);

        // The charter names the three, the inviter first, and is before each soul.
        let (charter, member, leads) = room.charter_before(0).expect("the inviter's own soul judges its charter");
        assert_eq!((member, leads), (0, true));
        let view = CharterView::read(&charter, &FakeTrust).unwrap();
        assert_eq!(view.charter.members.iter().map(|machine| machine.instance.as_str()).collect::<Vec<_>>(), ["Embra", "Aspen", "Cerulean"]);
        assert_eq!((view.charter.name.as_str(), view.charter.turn_bound, view.leader_of(1)), ("atlas", 12, 0));
        for machine in [1, 2] {
            assert_eq!(room.charter_before(machine), Some((charter.clone(), machine, false)));
            assert_eq!(room.row(0, machine).standing, Standing::Proposed);
            assert!(room.events[machine].iter().any(|event| matches!(event, LobbyEvent::Paired { name, .. } if name == "Embra")));
        }
        assert!(room.events[0].iter().filter(|event| matches!(event, LobbyEvent::Paired { .. })).count() == 2);

        assert_eq!(room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap_err(), "this instance has not answered its own charter yet");
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert_eq!(
            room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap_err(),
            "1 machine accepted; an epoch has 2 members at the least"
        );
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        let escalated = Clearance { verdict: Verdict::Escalate as i32, rationale: "The goal touches what I keep for my operator.".into(), ..allow() };
        room.with(2, |lobby, _, _, outs| lobby.answer(true, escalated.clone(), outs)).unwrap();
        assert_eq!((room.row(0, 1).standing, room.row(0, 2).standing), (Standing::Accepted, Standing::Accepted));
        assert_eq!(room.row(0, 2).clearance, Some(escalated), "the inviter's page shows each soul's judgment");
        assert_eq!(room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap_err(), "this instance answered the charter already");

        room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
        let sealed = room.sealed[0].clone().expect("the inviter's epoch begins");
        for machine in [1, 2] {
            assert_eq!(room.sealed[machine].as_ref(), Some(&sealed), "machine {machine} holds the same sealed charter");
            assert_eq!(room.lobbies[machine].phase(), LobbyPhase::Idle, "the lobby's part is over");
        }
        let read = Sealed::read(&sealed, &FakeTrust).unwrap();
        assert_eq!(read.members().collect::<Vec<_>>(), [0, 1, 2]);
        assert!(room.kept.iter().all(Option::is_none), "nothing is kept of what was formed once it began");
        // The inviter goes on handing the charter to each machine that accepted, until it is a member.
        assert_eq!(room.owed[0].iter().map(|owed| (owed.member, owed.reach.clone())).collect::<Vec<_>>(), [(1, Some(reach_of(1))), (2, Some(reach_of(2)))]);
        assert!(room.owed[1].is_empty() && room.links.is_empty(), "the candidate links are closed: the members' links are another matter");
    }

    /// Instances that call themselves the same form an epoch all the
    /// same: a name is one machine's in a charter, so the leader's charter
    /// tells them apart by a number, in the order they were invited, and
    /// each machine takes the charter that names it so. A charter that
    /// gives a machine another name than its own, numbered or not, is not
    /// taken.
    #[test]
    fn machines_that_call_themselves_the_same_are_told_apart_in_the_charter() {
        let mut room = Room::called(&["Embra", "embra", "Embra", "Delta"]);
        for machine in [1, 2, 3] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2, 3]).unwrap();
        for machine in [1, 2, 3] {
            room.confirm_both(0, machine);
        }
        let (charter, _, _) = room.charter_before(0).expect("the charter is written");
        let view = CharterView::read(&charter, &FakeTrust).expect("a charter an epoch can start from");
        assert_eq!(view.charter.members.iter().map(|machine| machine.instance.as_str()).collect::<Vec<_>>(), ["Embra", "embra-2", "Embra-3", "Delta"]);
        for machine in [1, 2, 3] {
            assert_eq!(room.charter_before(machine), Some((charter.clone(), machine, false)), "machine {machine} takes the charter that names it so");
        }

        assert_eq!(name_in_epoch("Embra", ["Atlas", "Boreas"].into_iter()), "Embra");
        assert_eq!(name_in_epoch("Embra", ["EMBRA", "embra-2", "Embra-3"].into_iter()), "Embra-4");
        let long = "a".repeat(32);
        assert_eq!(name_in_epoch(&long, [long.as_str()].into_iter()), format!("{}-2", "a".repeat(30)), "within what a name may be long");
        assert!(crate::charter::instance_name_ok(&name_in_epoch(&long, [long.as_str()].into_iter())));
        assert!(is_name_in_epoch("Embra", "Embra") && is_name_in_epoch("Embra-2", "Embra") && is_name_in_epoch("Embra-17", "Embra"));
        for other in ["Embra-1", "Embra-18", "Embra-x", "Embra2", "embra-2", "Aspen", "Aspen-2", ""] {
            assert!(!is_name_in_epoch(other, "Embra"), "{other}");
        }
    }

    /// A machine takes an invitation from one it does not know only while
    /// its operator opened it. One that is not open says so, and the
    /// inviter's page shows that machine as out and why.
    #[test]
    fn a_machine_that_is_not_open_takes_no_invitation_from_one_it_does_not_know() {
        let mut room = Room::new(3);
        room.with(2, |lobby, _, now, _| lobby.open(now));
        room.form(&[1, 2]).unwrap();
        let refused = room.row(0, 1);
        assert_eq!(refused.standing, Standing::Failed);
        assert_eq!(refused.why, "the other machine ended it, saying: this instance is not open to an invitation: its operator opens it on its swarm page");
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
        assert_eq!(room.row(0, 2).standing, Standing::Pairing);
        // The epoch is formed with the machine that is left.
        room.confirm_both(0, 2);
        let view = CharterView::read(&room.charter_before(0).unwrap().0, &FakeTrust).unwrap();
        assert_eq!(view.charter.members.iter().map(|machine| machine.instance.as_str()).collect::<Vec<_>>(), ["Embra", "Cerulean"]);

        // The window closes by itself.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        assert!(room.lobbies[1].is_open(room.time()));
        room.run(PAIRING_WINDOW_MS);
        assert!(!room.lobbies[1].is_open(room.time()));
        room.hear_each_other();
        room.form(&[1]).unwrap();
        assert!(room.events[0].iter().any(|event| matches!(event, LobbyEvent::Invitation(row) if row.standing == Standing::Failed && row.why.contains("is not open to an invitation"))));
        let note = "no machine that was invited could be paired (the other machine ended it, saying: this instance is not open to an invitation: its operator opens it on its swarm page)";
        assert!(room.events[0].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why == note)), "the note says what the machine answered");
        assert_eq!(room.lobbies[0].phase(), LobbyPhase::Idle);
    }

    /// Two machines that were paired before need no code and no open
    /// window: each knows the other's CA key. A machine that knows the
    /// other while the other does not know it still asks its own operator
    /// nothing, and the other's operator has the code to compare.
    #[test]
    fn machines_that_were_paired_before_need_no_code() {
        let mut room = Room::new(3);
        let known = |machine: usize| Known { name: NAMES[machine].to_string(), ca_certificate: fake::ca(NAMES[machine]) };
        room.lobbies[0].set_known([known(1), known(2)]);
        room.lobbies[1].set_known([known(0)]);
        room.with(2, |lobby, _, now, _| lobby.open(now));
        room.form(&[1, 2]).unwrap();
        assert_eq!(room.row(0, 1).standing, Standing::Paired, "neither operator was asked");
        assert_eq!(room.row(1, 0).standing, Standing::Paired);
        // The third machine does not know the inviter: its operator compares, the inviter's does not.
        let (at_the_inviter, at_the_third) = (room.row(0, 2), room.row(2, 0));
        assert_eq!((at_the_inviter.standing, at_the_inviter.asks_code), (Standing::Pairing, false));
        assert_eq!((at_the_third.standing, at_the_third.asks_code), (Standing::Pairing, true));
        let inviter = room.lobbies[0].me();
        assert_eq!(room.with(0, |lobby, _, now, outs| lobby.confirm(&room_fp(2), true, now, WALL, outs)).unwrap_err(), "the code was confirmed here already");
        room.with(2, |lobby, _, now, outs| lobby.confirm(&inviter, true, now, WALL, outs)).unwrap();
        assert_eq!(room.row(0, 2).standing, Standing::Proposed);
        assert!(room.lobbies[2].knows(&inviter), "paired once, it is known");
    }

    /// A machine is known under the name it was paired under. One that says
    /// another is asked for its code, is taken by no machine that is closed,
    /// and is known by that name once the two operators compared the code.
    #[test]
    fn a_paired_machine_that_says_another_name_is_asked_for_its_code_again() {
        let mut room = Room::new(2);
        let known = |machine: usize, name: &str| Known { name: name.to_string(), ca_certificate: fake::ca(NAMES[machine]) };
        room.lobbies[0].set_known([known(1, "Boreas")]);
        room.lobbies[1].set_known([known(0, "Orrery")]);
        assert_eq!(room.lobbies[0].known_as_another(&room_fp(1), NAMES[1]), Some("Boreas"));
        assert!(room.lobbies[0].knows(&room_fp(1)) && !room.lobbies[0].knows_as(&room_fp(1), NAMES[1]));
        room.form(&[1]).unwrap();
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle, "closed, it takes no invitation of a machine by another name");
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.run(CALL_EVERY_MS + 200);
        if room.lobbies[0].phase() == LobbyPhase::Idle {
            room.form(&[1]).unwrap();
        }
        let rows = [room.row(0, 1), room.row(1, 0)];
        assert!(rows.iter().all(|row| row.standing == Standing::Pairing && row.asks_code), "{rows:?}");
        room.confirm_both(0, 1);
        assert_eq!(room.row(0, 1).standing, Standing::Proposed);
        assert!(room.lobbies[0].knows_as(&room_fp(1), NAMES[1]) && room.lobbies[1].knows_as(&room_fp(0), NAMES[0]));
        assert_eq!(room.lobbies[0].known_as_another(&room_fp(1), NAMES[1]), None);
    }

    /// A caller greets first. One that says another thing is closed, and
    /// one that greeted is not: a stranger's link that said one frame the
    /// lobby had no use for held a caller's place for six minutes.
    #[test]
    fn a_caller_that_says_another_thing_before_it_greeted_is_closed() {
        let said = [
            link_frame::Frame::PairVerdict(PairVerdict { answer: PairAnswer::Confirm as i32 }),
            link_frame::Frame::Pulse(Signed::default()),
            link_frame::Frame::Acceptance(Acceptance::default()),
        ];
        for frame in said {
            let mut room = Room::new(2);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            let shown = Shown { leaf: fake::leaf(NAMES[0], 1), ca_certificate: fake::ca(NAMES[0]), exporter: vec![1; EXPORT_LEN], from: reach_of(0) };
            let mut outs = Vec::new();
            room.lobbies[1].link_up(Time(0), WALL, 77, shown, None, &mut outs);
            assert!(outs.is_empty() && room.lobbies[1].links.len() == 1);
            room.lobbies[1].link_frame(Time(0), WALL, 77, frame_of(frame), &mut outs);
            assert!(outs.iter().any(|out| matches!(out, LobbyOut::LinkClose { link: 77, .. })), "{outs:?}");
            assert!(room.lobbies[1].links.is_empty());
        }
        // A sealed charter comes bare, and is for a machine that forms
        // nothing or accepted it. Another is done with the link that
        // brought it.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        let invitations = room.lobbies[1].links.len();
        for machine in [0, 1] {
            let shown = Shown { leaf: fake::leaf(NAMES[2], 1), ca_certificate: fake::ca(NAMES[2]), exporter: vec![1; EXPORT_LEN], from: reach_of(2) };
            let mut outs = Vec::new();
            room.lobbies[machine].link_up(Time(0), WALL, 77, shown, None, &mut outs);
            room.lobbies[machine].link_frame(Time(0), WALL, 77, frame_of(link_frame::Frame::SealedCharter(SealedCharter::default())), &mut outs);
            assert!(outs.iter().any(|out| matches!(out, LobbyOut::LinkClose { link: 77, .. })), "machine {machine}: {outs:?}");
            assert!(!room.lobbies[machine].links.contains_key(&77));
        }
        assert_eq!((room.lobbies[1].phase(), room.lobbies[1].links.len()), (LobbyPhase::Invited, invitations), "its own invitation stands");
        // A pairing that greeted goes its way.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        assert_eq!(room.row(0, 1).standing, Standing::Proposed);
    }

    fn room_fp(machine: usize) -> KeyFp {
        FakeTrust.key_fp(&fake::ca(NAMES[machine])).unwrap()
    }

    /// The operator who finds another code on the other machine's page
    /// says so, and the invitation is over on both machines: neither knows
    /// the other. With someone between the two who only passes on what it
    /// is sent, the two ends have two sessions and the invited side finds
    /// the inviter's commitment broken before any code is shown.
    #[test]
    fn two_codes_end_the_invitation() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        let inviter = room.lobbies[0].me();
        room.with(1, |lobby, _, now, outs| lobby.confirm(&inviter, false, now, WALL, outs)).unwrap();
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why.starts_with("the two pages showed two codes"))));
        assert!(room.events[0].iter().any(|event| matches!(event, LobbyEvent::Invitation(row) if row.standing == Standing::Failed && row.why == "its operator found another code there: someone may sit between the two machines")));
        assert_eq!(room.lobbies[0].phase(), LobbyPhase::Idle, "nobody is left to form it with");
        assert!(!room.lobbies[0].knows(&room_fp(1)) && !room.lobbies[1].knows(&inviter), "neither knows the other");
        assert!(room.links.is_empty());

        let mut room = Room::new(2);
        room.between = true;
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why == "the other machine revealed another number than the one it had committed to")));
        assert!(!room.events[1].iter().any(|event| matches!(event, LobbyEvent::Invitation(row) if !row.code.is_empty())), "no code was shown there");
        assert_eq!((room.lobbies[0].phase(), room.lobbies[1].phase()), (LobbyPhase::Idle, LobbyPhase::Idle));
    }

    /// A pairing is begun three times for an invitation and no more. A
    /// link that goes down before the two codes are compared begins the
    /// pairing again, with a new code. Someone between the two machines
    /// knows both codes of a pairing as soon as it is made, and can end
    /// each one in which they differ: nothing counted how often, so it
    /// came to one in which they agree, and the two operators compared
    /// that one (the second look at the swarm, 2026-12-17). After the
    /// third pairing the invitation is over on both machines, and each
    /// says why.
    #[test]
    fn a_pairing_is_begun_three_times_for_an_invitation_and_no_more() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        // The link goes down, and the inviter calls again: until a pairing stands, or the invitation is over.
        fn down_and_called_again(room: &mut Room) {
            room.cut(1);
            for _ in 0..100 {
                room.run(200);
                if room.lobbies[0].phase() == LobbyPhase::Idle || room.lobbies[1].phase() == LobbyPhase::Idle || !room.row(0, 1).code.is_empty() {
                    return;
                }
            }
        }
        let mut codes = vec![room.row(0, 1).code.clone()];
        for _ in 1..PAIRINGS_MAX {
            down_and_called_again(&mut room);
            codes.push(room.row(0, 1).code.clone());
        }
        assert!(codes.iter().all(|code| !code.is_empty()) && codes.windows(2).all(|pair| pair[0] != pair[1]), "a code of its own each time: {codes:?}");
        assert_eq!((room.row(0, 1).standing, room.row(1, 0).standing), (Standing::Pairing, Standing::Pairing), "the third pairing stands, and its code can be compared");

        down_and_called_again(&mut room);
        let said = "its pairing was begun 3 times and never finished: the link between the two machines does not hold, or someone sits between them";
        assert!(room.events[0].iter().any(|event| matches!(event, LobbyEvent::Invitation(row) if row.standing == Standing::Failed && row.why == said)), "{:?}", room.events[0].last());
        assert_eq!((room.lobbies[0].phase(), room.lobbies[1].phase()), (LobbyPhase::Idle, LobbyPhase::Idle), "the invitation is over on both machines");
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why.contains("its pairing was begun 3 times"))), "{:?}", room.events[1].last());
        assert!(!room.lobbies[0].knows(&room_fp(1)) && !room.lobbies[1].knows(&room.lobbies[0].me()), "neither knows the other");

        // The invited side counts by itself: an inviter that keeps no count is answered three times and no more.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        for _ in 0..PAIRINGS_MAX + 2 {
            if let Some(draft) = &mut room.lobbies[0].draft {
                draft.invited[0].pairings = 0;
            }
            down_and_called_again(&mut room);
            if room.lobbies[1].phase() == LobbyPhase::Idle {
                break;
            }
        }
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle, "the invited machine ended it");
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if *why == said)), "{:?}", room.events[1].last());
        assert!(room.events[0].iter().any(|event| matches!(event, LobbyEvent::Invitation(row) if row.standing == Standing::Failed && row.why.contains("its pairing was begun 3 times"))), "and its inviter is told why: {:?}", room.events[0].last());
    }

    /// A caller that ends a pairing whose code it does not want can begin the
    /// next as another invitation. The invited machine counts over its
    /// opening, and ends the opening with the count.
    #[test]
    fn an_opening_answers_three_pairings_that_are_not_finished_and_no_more() {
        let mut room = Room::new(2);
        // An invitation that is paired as far as its code, and given up: its
        // caller named no place to be called at, so nothing is kept of it.
        fn begun(room: &mut Room) -> bool {
            let asked = room.form(&[1]).is_ok();
            let answered = asked && room.lobbies[0].rows().iter().any(|row| !row.code.is_empty());
            if let Some(invited) = &mut room.lobbies[1].invited {
                invited.inviter.reach = None;
            }
            room.cut(1);
            assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle, "nothing is before the invited machine");
            let _ = room.with(0, |lobby, _, _, outs| lobby.void(WALL, "", outs));
            answered
        }
        room.with(1, |lobby, _, now, _| lobby.open(now));
        for _ in 0..PAIRINGS_MAX {
            assert!(begun(&mut room) && room.lobbies[1].is_open(room.time()));
        }
        assert!(!begun(&mut room), "the fourth is not answered");
        assert!(!room.lobbies[1].is_open(room.time()), "and the opening is over");
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why.starts_with("3 pairings were begun since this instance was opened"))), "{:?}", room.events[1].last());
        assert!(!begun(&mut room), "nor is a later one");
        // Its operator opens it again. A pairing that is finished does not count.
        room.with(1, |lobby, _, now, _| lobby.open(now));
        assert!(begun(&mut room) && begun(&mut room));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        assert_eq!((room.row(0, 1).standing, room.lobbies[1].begun_since_opened), (Standing::Proposed, 2));

        // Nor does one that this instance begins and finishes itself take
        // one off: it was not counted.
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        assert!(begun(&mut room) && begun(&mut room));
        let form = Form { name: "borealis".into(), goal: "Another.".into(), bound: 6, frame: Frame::default(), invite: vec![Invite::Machine(room_fp(2))] };
        room.with(1, |lobby, found, now, outs| lobby.form(now, found, form, outs)).unwrap();
        room.confirm_both(1, 2);
        assert!(room.lobbies[1].knows(&room_fp(2)));
        assert_eq!(room.lobbies[1].begun_since_opened, 2);
    }

    /// A charter that names an epoch this machine held before and put away
    /// is refused where it is proposed. An epoch's id is drawn by the
    /// machine that forms it, and nothing looked whether the invited
    /// machine had seen it: accepted, the charter began an epoch in the
    /// directory of the one that was put away (the second look at the
    /// swarm, 2026-12-17).
    #[test]
    fn a_charter_that_names_an_epoch_this_machine_put_away_is_refused() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        let id = room.lobbies[0].draft.as_ref().expect("an epoch is being formed").epoch.0.to_vec();
        room.lobbies[1].held_before(id);
        room.confirm_both(0, 1);
        let why = "its charter is not one this machine can take: it names an epoch this machine held before and put away";
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(said) if said == why)), "{:?}", room.events[1]);
        assert!(room.lobbies[1].charter().is_none(), "no charter is before the invited machine's soul");
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle, "and it is invited to nothing");
        let row = room.row(0, 1);
        assert_eq!(row.standing, Standing::Failed);
        assert!(row.why.ends_with(why), "its inviter is told why: {}", row.why);

        // One that is shown as an epoch it held is, by its first digits, is
        // that epoch to everybody who reads it here.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        let mut alike = room.lobbies[0].draft.as_ref().unwrap().epoch.0.to_vec();
        alike[6..].fill(0x5a);
        room.lobbies[1].held_before(alike);
        room.confirm_both(0, 1);
        assert!(room.lobbies[1].charter().is_none() && room.row(0, 1).why.ends_with(why), "{}", room.row(0, 1).why);

        // An epoch it never held is taken as before.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        let mut other = room.lobbies[0].draft.as_ref().unwrap().epoch.0.to_vec();
        other[5] ^= 1;
        room.lobbies[1].held_before(other);
        room.confirm_both(0, 1);
        assert!(room.lobbies[1].charter().is_some());

        // The machine that forms draws the id, and forms nothing under one it held.
        let drawn = room.lobbies[0].draft.as_ref().unwrap().epoch.0.to_vec();
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.lobbies[0].held_before(drawn);
        assert_eq!(room.form(&[1]).unwrap_err(), "the id drawn for the epoch is one this machine held before: nothing is formed");
        assert_eq!(room.lobbies[0].phase(), LobbyPhase::Idle);
    }

    /// A soul that refuses declines: the machine is told and is no member.
    /// A refusal cannot be sent as an acceptance, and an inviter whose own
    /// soul refuses has no epoch.
    #[test]
    fn a_machine_whose_soul_refuses_is_no_member() {
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        room.confirm_both(0, 1);
        room.confirm_both(0, 2);
        let refuse = Clearance { verdict: Verdict::Refuse as i32, rationale: "It asks for my operator's data.".into(), soul_lines: vec!["I keep what my operator tells me.".into()], ..allow() };
        assert_eq!(room.with(1, |lobby, _, _, outs| lobby.answer(true, refuse.clone(), outs)).unwrap_err(), "Aspen accepted a charter its soul did not clear");
        room.with(1, |lobby, _, _, outs| lobby.note(refuse.clone(), outs));
        assert_eq!(room.row(1, 0).clearance, Some(refuse.clone()), "the page shows the judgment before the answer is given");
        room.with(1, |lobby, _, _, outs| lobby.answer(false, refuse.clone(), outs)).unwrap();
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
        let declined = room.row(0, 1);
        assert_eq!((declined.standing, declined.clearance), (Standing::Declined, Some(refuse.clone())));

        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(2, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
        let read = Sealed::read(room.sealed[0].as_ref().unwrap(), &FakeTrust).unwrap();
        assert_eq!(read.members().collect::<Vec<_>>(), [0, 2], "the charter names three machines and two are its members");
        assert!(room.sealed[1].is_none());

        // The inviter's own soul.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.with(0, |lobby, _, _, outs| lobby.answer(false, refuse, outs)).unwrap();
        assert_eq!((room.lobbies[0].phase(), room.lobbies[1].phase()), (LobbyPhase::Idle, LobbyPhase::Idle));
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why.contains("this instance did not accept its own charter"))));
    }

    /// An invited machine takes a charter only from the machine that
    /// invited it, and only one that names it in its own place, with its
    /// own soul's seal there, and is led by its sender. Any other ends the
    /// invitation (the seal: the swarm tracker's #7).
    #[test]
    fn a_charter_that_does_not_name_this_machine_or_is_not_its_senders_is_not_taken() {
        let paired = || {
            let mut room = Room::new(3);
            for machine in [1, 2] {
                room.with(machine, |lobby, _, now, _| lobby.open(now));
            }
            room.form(&[1, 2]).unwrap();
            room.confirm_both(0, 1);
            room
        };
        let link_of = |room: &Room, machine: usize| *room.links.iter().find(|(_, ends)| **ends == (0, machine)).unwrap().0;
        let members = |names: &[usize]| -> Vec<Machine_> {
            names.iter().map(|machine| Machine_ { instance: NAMES[*machine].into(), ca_key_sha256: room_fp(*machine).0.to_vec(), ca_certificate: fake::ca(NAMES[*machine]), soul_sha256: vec![*machine as u8 + 7; 32] }).collect()
        };
        let charter = |members: Vec<Machine_>| Charter {
            epoch_id: vec![4; 16],
            name: "atlas".into(),
            goal: "A goal.".into(),
            order: (0..members.len() as u32).collect(),
            members,
            turn_bound: 12,
            frame: Some(Frame::default()),
            formed_wall_ms: WALL,
            sealed_as_a_set: true,
            build: crate::builds::TEST_BUILD.to_string(),
        };
        let another_soul = || {
            let mut members = members(&[0, 1]);
            members[1].soul_sha256 = vec![0x5a; 32];
            charter(members)
        };
        // An epoch's machines all run one build: a charter of another, or of
        // a release before builds were compared, is refused before this
        // machine's soul is asked anything.
        let other = "0.36.0-phase2 ffffffffff";
        let cases: [(Charter, u32, String); 7] = [
            (charter(members(&[0, 2])), 1, "it does not name this machine where it says it does".to_string()),
            (charter(members(&[0, 1])), 0, "it does not name this machine where it says it does".to_string()),
            (charter(members(&[2, 1])), 1, "the machine that sent it is not the one that leads it".to_string()),
            (Charter { name: "other".into(), ..charter(members(&[0, 1])) }, 1, "it is of another epoch than the invitation".to_string()),
            (another_soul(), 1, "it carries another soul's seal at this machine's place".to_string()),
            (Charter { build: other.into(), ..charter(members(&[0, 1])) }, 1, builds::not_this_build(other, builds::TEST_BUILD)),
            (Charter { build: String::new(), ..charter(members(&[0, 1])) }, 1, builds::not_this_build("", builds::TEST_BUILD)),
        ];
        for (charter, member, why) in cases {
            let why = why.as_str();
            let mut room = paired();
            let link = link_of(&room, 1);
            let mut outs = Vec::new();
            let proposal = CharterProposal { charter: charter.encode_to_vec(), member };
            room.lobbies[1].link_frame(Time(room.now), WALL, link, frame_of(link_frame::Frame::CharterProposal(proposal)), &mut outs);
            room.act(1, outs);
            assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle, "{why}");
            assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(said) if said.ends_with(why))), "{why}: {:?}", room.events[1].last());
            assert!(room.lobbies[1].charter().is_none());
            assert!(!room.events[1].iter().any(|event| matches!(event, LobbyEvent::Charter { .. })), "{why}: no soul is asked about it");
        }
        // The charter of the machine that invited it, naming it in its place, is before its soul.
        let mut room = paired();
        let link = link_of(&room, 1);
        let mut outs = Vec::new();
        let proposal = CharterProposal { charter: charter(members(&[0, 1])).encode_to_vec(), member: 1 };
        room.lobbies[1].link_frame(Time(room.now), WALL, link, frame_of(link_frame::Frame::CharterProposal(proposal)), &mut outs);
        room.act(1, outs);
        assert_eq!(room.row(1, 0).standing, Standing::Proposed);
        // A machine that is not paired yet is sent none.
        let link = link_of(&room, 2);
        let mut outs = Vec::new();
        let early = CharterProposal { charter: charter(members(&[0, 2])).encode_to_vec(), member: 1 };
        room.lobbies[2].link_frame(Time(room.now), WALL, link, frame_of(link_frame::Frame::CharterProposal(early)), &mut outs);
        assert!(room.lobbies[2].charter().is_none(), "the code was not compared yet");
    }

    /// An epoch's machines all run one build (`builds`): the list of
    /// machines heard says the build each beacon names, a machine heard on
    /// another build is named for no epoch formed here and nobody is
    /// called, a beacon whose build is no build is not taken, and a
    /// machine that does not know its own build forms nothing.
    #[test]
    fn a_machine_heard_on_another_build_is_named_for_no_epoch() {
        let mut room = Room::new(3);
        let other = "0.36.0-phase2 ffffffffff";
        room.lobbies[1].machine.build = other.to_string();
        room.now += 1_000;
        room.hear_each_other();
        assert_eq!(room.beacons[0].get(&room_fp(1)).map(|found| found.build.as_str()), Some(other), "the list says the build a beacon names");
        assert_eq!(room.beacons[0].get(&room_fp(2)).map(|found| found.build.as_str()), Some(builds::TEST_BUILD));
        let form = |invite: Vec<Invite>| Form { name: "atlas".into(), goal: "A goal.".into(), bound: 12, frame: Frame::default(), invite };
        let refused = room.with(0, |lobby, found, now, outs| lobby.form(now, found, form(vec![Invite::Machine(room_fp(2)), Invite::Machine(room_fp(1))]), outs)).unwrap_err();
        assert_eq!(refused, builds::named_of_another_build(NAMES[1], other, builds::TEST_BUILD));
        assert!(room.links.is_empty() && room.lobbies[0].phase() == LobbyPhase::Idle, "nobody is called");
        // A beacon whose build is no build is not taken.
        let mut fresh = Room::new(2);
        fresh.beacons[0] = Beacons::default();
        fresh.lobbies[1].machine.build = "b".repeat(builds::BUILD_MAX_BYTES + 1);
        fresh.hear_each_other();
        assert!(fresh.beacons[0].get(&room_fp(1)).is_none());
        fresh.lobbies[1].machine.build = "0.36.0-phase2\n0a1b2c3d4e".to_string();
        fresh.hear_each_other();
        assert!(fresh.beacons[0].get(&room_fp(1)).is_none());
        // A machine of this machine's build is named as before; one that
        // does not know its own build forms nothing.
        room.with(2, |lobby, _, now, _| lobby.open(now));
        room.with(0, |lobby, found, now, outs| lobby.form(now, found, form(vec![Invite::Machine(room_fp(2))]), outs)).expect("a machine of its build");
        room.lobbies[1].machine.build.clear();
        for invite in [Invite::Machine(room_fp(2)), Invite::Address(reach_of(2))] {
            assert_eq!(room.with(1, |lobby, found, now, outs| lobby.form(now, found, form(vec![invite.clone()]), outs)).unwrap_err(), builds::UNKNOWN, "{invite:?}: by address too");
        }
    }

    /// What can be told at the form is: nothing is called for an epoch
    /// that cannot be, and an instance is in one thing at a time.
    #[test]
    fn a_form_that_cannot_be_an_epoch_calls_nobody() {
        let mut room = Room::new(3);
        let form = |name: &str, bound: u32, invite: Vec<Invite>| Form { name: name.into(), goal: "A goal.".into(), bound, frame: Frame::default(), invite };
        let other = Invite::Machine(room_fp(1));
        let cases = [
            (form("", 12, vec![other.clone()]), "an epoch has a name and a goal"),
            (form("atlas", 0, vec![other.clone()]), "the bound is a number of swarm turns an hour, 1 or more"),
            (form("atlas", 12, Vec::new()), "an epoch is formed with 1 to 15 other machines"),
            (form("atlas", 12, vec![Invite::Machine(room_fp(0))]), "this instance leads the epoch it forms, and is not invited to it"),
            (form("atlas", 12, vec![Invite::Machine(room_fp(3))]), "a machine that was named is not heard on the network any more"),
            (form("atlas", 12, vec![other.clone(), other.clone()]), "a machine is named twice"),
            (form("atlas", 12, vec![other.clone(), Invite::Address(reach_of(1))]), "a machine is named twice"),
            (form("atlas", 12, vec![Invite::Address(link_local(2, 3)), Invite::Address(link_local(2, 4))]), "a machine is named twice"),
        ];
        for (form, why) in cases {
            assert_eq!(room.with(0, |lobby, found, now, outs| lobby.form(now, found, form, outs)).unwrap_err(), why);
        }
        assert!(room.links.is_empty() && room.lobbies[0].phase() == LobbyPhase::Idle);
        // A frame an epoch cannot have is one of them, and it is said why.
        let mut twice = form("atlas", 12, vec![other.clone()]);
        let decl = |name: &str| embra_common::proto::swarm::KindDecl { name: name.into(), max_bytes: 1024, meaning: "A kind.".into(), ..Default::default() };
        twice.frame.kinds = vec![decl("challenge"), decl("challenge")];
        assert_eq!(room.with(0, |lobby, found, now, outs| lobby.form(now, found, twice, outs)).unwrap_err(), "kind \"challenge\" is declared twice");

        // The frame's kinds are named by whoever drafts it and numbered
        // here: a draft gives no kind a number.
        room.with(1, |lobby, _, now, _| lobby.open(now));
        let mut drafted = form("atlas", 12, vec![other.clone()]);
        drafted.frame = Frame { version: 9, terms: Vec::new(), kinds: vec![decl("challenge"), decl("yield")] };
        room.with(0, |lobby, found, now, outs| lobby.form(now, found, drafted, outs)).unwrap();
        let numbered = room.lobbies[0].draft.as_ref().map(|draft| (draft.frame.version, draft.frame.kinds.iter().map(|kind| kind.ordinal).collect::<Vec<_>>()));
        assert_eq!(numbered, Some((0, vec![1, 2])), "version 0, its kinds numbered from 1");
        room.with(0, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        assert!(room.lobbies[0].phase() == LobbyPhase::Idle && room.lobbies[1].phase() == LobbyPhase::Idle, "what was formed is ended on both");

        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        assert_eq!(room.form(&[2]).unwrap_err(), "this instance forms an epoch already");
        let invited = form("other", 12, vec![Invite::Machine(room_fp(2))]);
        assert_eq!(room.with(1, |lobby, found, now, outs| lobby.form(now, found, invited, outs)).unwrap_err(), "this instance has an invitation before it: answer it first");
        // A third machine that invites one of them is told it is taken.
        room.with(0, |lobby, _, now, _| lobby.open(now));
        let third = form("third", 12, vec![Invite::Machine(room_fp(0)), Invite::Machine(room_fp(1))]);
        room.with(2, |lobby, found, now, outs| lobby.form(now, found, third, outs)).unwrap();
        let told: Vec<&str> = room.events[2]
            .iter()
            .filter_map(|event| match event {
                LobbyEvent::Invitation(row) if row.standing == Standing::Failed => Some(row.why.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(told, [
            "the other machine ended it, saying: this instance forms an epoch of its own",
            "the other machine ended it, saying: this instance has another invitation before it"
        ]);
    }

    /// A machine invited by its address alone is whoever answers there;
    /// the pairing says who it is. An address that nothing answers at is
    /// out once the window is over.
    #[test]
    fn a_machine_is_invited_by_its_address() {
        let mut room = Room::new(3);
        room.beacons[0] = Beacons::default();
        room.with(1, |lobby, _, now, _| lobby.open(now));
        let nowhere = Endpoint { ip: vec![192, 0, 2, 250], scope: 0, port: 3347 };
        let form = Form { name: "atlas".into(), goal: "A goal.".into(), bound: 12, frame: Frame::default(), invite: vec![Invite::Address(reach_of(1)), Invite::Address(nowhere)] };
        room.with(0, |lobby, found, now, outs| lobby.form(now, found, form, outs)).unwrap();
        let rows = room.lobbies[0].rows();
        assert_eq!((rows[0].name.as_str(), rows[0].standing, rows[0].peer), ("Aspen", Standing::Pairing, Some(room_fp(1))));
        assert_eq!((rows[1].standing, rows[1].peer), (Standing::Calling, None));
        room.confirm_both(0, 1);
        assert!(room.lobbies[0].charter().is_none(), "the other address may still answer");
        room.run(PAIRING_WINDOW_MS + 200);
        let rows = room.lobbies[0].rows();
        assert_eq!((rows[1].standing, rows[1].why.as_str()), (Standing::Failed, "nothing answers at that address"));
        assert_eq!(rows[0].standing, Standing::Proposed, "the epoch is formed with the machine that answered");
    }

    /// The operator ends what is being formed: the inviter's machines are
    /// told, an invited instance declines, and one that accepted takes its
    /// acceptance back.
    #[test]
    fn what_is_being_formed_is_ended_by_either_operator() {
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        room.confirm_both(0, 1);
        room.confirm_both(0, 2);
        room.with(1, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
        assert_eq!(room.row(0, 1).standing, Standing::Declined, "a void at an invited instance is its decline");
        room.with(2, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert_eq!(room.with(2, |lobby, _, _, outs| lobby.answer(false, allow(), outs)).unwrap_err(), "this instance answered the charter already", "a judgment that comes late changes no answer");
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert!(room.lobbies[0].startable());
        room.with(2, |lobby, _, _, outs| lobby.void(WALL, "not this week", outs)).unwrap();
        assert_eq!(room.lobbies[2].phase(), LobbyPhase::Idle);
        let row = room.row(0, 2);
        assert_eq!((row.standing, row.clearance.map(|clearance| clearance.rationale)), (Standing::Declined, Some("Its operator declined: not this week. Its soul had said: Within what this soul allows.".to_string())));
        assert!(!room.lobbies[0].startable(), "nobody accepted any more");

        room.with(0, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        assert_eq!(room.lobbies[0].phase(), LobbyPhase::Idle);
        assert!(room.links.is_empty() && room.kept[0].is_none(), "nothing of it is kept");
        assert!([1, 2].iter().all(|machine| room.kept[*machine].as_ref().is_some_and(|kept| kept.charter.is_empty() && kept.declined.len() == 1)), "but the declines, where they were given");
        assert_eq!(room.with(0, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap_err(), "nothing is being formed here");
    }

    /// What the inviter ends its machines are told: one that waits for its
    /// judgment, and one that accepted.
    #[test]
    fn a_machine_that_accepted_is_told_when_its_inviter_ends_it() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        assert_eq!((room.lobbies[0].phase(), room.lobbies[1].phase()), (LobbyPhase::Idle, LobbyPhase::Idle));
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why.contains("its operator ended it before it began"))));
        assert!(room.links.is_empty() && room.kept.iter().all(Option::is_none));
    }

    /// An acceptance has a way out while its inviter begins nothing. The
    /// inviter is gone for good, or it comes back: then it reads that the
    /// acceptance was taken back, and no epoch begins with it.
    #[test]
    fn an_acceptance_is_taken_back_though_its_inviter_is_away() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.cut(0);
        room.down[0] = true;
        room.run(60 * 60_000);
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Invited, "no time ends an acceptance: its leader may begin hours later");
        room.with(1, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        assert!(room.lobbies[1].phase() == LobbyPhase::Idle && room.kept[1].as_ref().is_some_and(|kept| kept.charter.is_empty() && kept.declined.len() == 1), "the decline alone is kept");
        room.down[0] = false;
        room.run(RECALL_EVERY_MS + 200);
        assert_eq!((room.row(0, 1).standing, room.lobbies[1].phase()), (Standing::Declined, LobbyPhase::Idle));
        assert!(!room.lobbies[0].startable());
    }

    /// The inviter began the epoch while the acceptance was taken back: the
    /// charter that arrives begins nothing here.
    #[test]
    fn a_charter_sealed_with_an_acceptance_that_was_taken_back_begins_nothing_here() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        let mut sealed = Vec::new();
        room.lobbies[0].start(&mut sealed).unwrap();
        room.with(1, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        room.act(0, sealed);
        assert_eq!((room.lobbies[1].phase(), room.sealed[1].is_none()), (LobbyPhase::Idle, true));
    }

    /// An address that changed hands says nothing for the machine that had
    /// it: a machine that accepted and is answered by another one calls
    /// again, and takes the epoch's charter when it comes.
    #[test]
    fn another_machine_at_the_inviters_place_ends_no_acceptance() {
        let mut room = Room::new(3);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        let place = room.lobbies[1].invited.as_ref().unwrap().inviter.reach.clone();
        room.cut(1);
        room.lobbies[1].invited.as_mut().unwrap().inviter.reach = Some(reach_of(2));
        room.run(RECALL_EVERY_MS + 200);
        assert_eq!((room.row(1, 0).standing, room.lobbies[1].phase()), (Standing::Accepted, LobbyPhase::Invited));
        room.lobbies[1].invited.as_mut().unwrap().inviter.reach = place;
        room.run(RECALL_EVERY_MS + 200);
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
        assert!(room.sealed[1].is_some(), "the epoch began there too");
    }

    /// Declines are given again each: a second invitation that was declined
    /// does not make the first one new, nor does one that was declined
    /// before its charter came.
    #[test]
    fn every_invitation_that_was_declined_stays_declined() {
        let mut room = Room::new(3);
        room.with(2, |lobby, _, now, _| lobby.open(now));
        // The first one's charter had come.
        room.form(&[2]).unwrap();
        room.confirm_both(0, 2);
        room.down[0] = true;
        room.with(2, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        // The second is declined before its code was compared.
        let fps = vec![room.lobbies[2].me()];
        let form = Form { name: "atlas".into(), goal: "Map the archives.".into(), bound: 12, frame: Frame::default(), invite: fps.into_iter().map(Invite::Machine).collect() };
        room.with(1, |lobby, found, now, outs| lobby.form(now, found, form, outs)).unwrap();
        assert_eq!(room.lobbies[2].phase(), LobbyPhase::Invited);
        room.down[1] = true;
        room.with(2, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
        for machine in [0, 1] {
            room.cut(machine);
            room.down[machine] = false;
        }
        room.run(CALL_EVERY_MS + RECALL_EVERY_MS + 200);
        assert_eq!(room.lobbies[2].phase(), LobbyPhase::Idle, "neither is an invitation anew");
        assert_eq!(room.row(0, 2).standing, Standing::Declined);
        assert!(room.events[1].iter().any(|event| matches!(event, LobbyEvent::Invitation(row) if row.standing == Standing::Failed && row.why.contains(DECLINED_EARLY))), "{:?}", room.events[1].last());
    }

    /// An epoch begins with the machines whose rows say that they accepted.
    /// One that is out was sealed in by the acceptance it had given before:
    /// a member that never came, and in an epoch of two no majority without
    /// it.
    #[test]
    fn a_machine_that_is_out_is_sealed_in_by_no_answer_it_gave_before() {
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        for machine in [1, 2] {
            room.confirm_both(0, machine);
        }
        for machine in [1, 2, 0] {
            room.with(machine, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        }
        let (first, second) = (room.lobbies[1].me(), room.lobbies[2].me());
        // The first is gone, and what answers in its name says that it is in another epoch.
        room.cut(1);
        room.down[1] = true;
        room.with(0, |lobby, _, _, outs| lobby.fail(&first, "the other machine ended it, saying: this instance is in an epoch already", outs));
        assert_eq!(room.row(0, 1).standing, Standing::Failed);
        assert_eq!(room.kept[0].as_ref().unwrap().answers.len(), 1, "nor is its answer there after a restart");
        // One that stands by its answer after all gives it again.
        room.down[1] = false;
        room.run(RECALL_EVERY_MS + 200);
        let row = room.row(0, 1);
        assert_eq!((row.standing, row.why.as_str()), (Standing::Accepted, ""));
        room.cut(1);
        room.down[1] = true;
        room.with(0, |lobby, _, _, outs| lobby.fail(&first, "it is out again", outs));
        room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
        let sealed = Sealed::read(room.sealed[0].as_ref().unwrap(), &FakeTrust).unwrap();
        assert_eq!(sealed.members().map(|member| sealed.view.fps[member]).collect::<Vec<_>>(), [room.lobbies[0].me(), second]);

        // With nobody left there is no epoch to begin.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        for machine in [1, 0] {
            room.with(machine, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        }
        room.cut(1);
        room.down[1] = true;
        room.with(0, |lobby, _, _, outs| lobby.fail(&first, "it is out", outs));
        assert_eq!(room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap_err(), "1 machine accepted; an epoch has 2 members at the least");
    }

    /// A decline that found nobody is given when that machine calls, over a
    /// restart of the service too: an operator who declined and updated the
    /// OS had the invitation back, without a code and without a charter that
    /// would follow. It carries what the soul said of the charter.
    #[test]
    fn a_decline_that_reached_nobody_outlasts_a_restart() {
        for answered_first in [true, false] {
            let mut room = Room::new(2);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            room.form(&[1]).unwrap();
            room.confirm_both(0, 1);
            room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
            if answered_first {
                room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
            }
            room.cut(0);
            room.down[0] = true;
            let restart = |room: &mut Room, start: u64| {
                let (mut lobby, bus) = Room::lobby_of(1, start);
                let kept = room.kept[1].as_ref().unwrap();
                lobby.declined_before(&kept.declined);
                lobby.resume(kept, room.time()).unwrap();
                (room.lobbies[1], room.bus[1]) = (lobby, bus);
            };
            // Restarted before it declines, and after it.
            restart(&mut room, 2);
            room.with(1, |lobby, _, _, outs| lobby.void(WALL, "Not this week.", outs)).unwrap();
            restart(&mut room, 3);
            assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
            room.down[0] = false;
            room.run(RECALL_EVERY_MS + 200);
            let row = room.row(0, 1);
            assert_eq!((row.standing, room.lobbies[1].phase()), (Standing::Declined, LobbyPhase::Idle));
            let said = row.clearance.unwrap().rationale;
            assert!(said.contains("Not this week."), "{said}");
            assert_eq!(said.contains("Within what this soul allows."), answered_first, "{said}");
        }
    }

    /// The two ends of a link between machines `a`, that called, and `b`.
    fn linked(room: &mut Room, a: usize, token: u64, b: usize, outs: &mut VecDeque<(usize, LobbyOut)>) {
        let (link, now) = (room.next_link, room.time());
        room.next_link += 1;
        room.links.insert(link, (a, b));
        let shown = |of: usize| Shown { leaf: fake::leaf(NAMES[of], 1), ca_certificate: fake::ca(NAMES[of]), exporter: vec![link as u8; EXPORT_LEN], from: reach_of(of) };
        for (end, other, dialled) in [(a, b, Some(token)), (b, a, None)] {
            let mut made = Vec::new();
            room.lobbies[end].link_up(now, WALL, link, shown(other), dialled, &mut made);
            outs.extend(made.into_iter().map(|out| (end, out)));
        }
    }

    /// Carries what the machines send each other in the order it was sent,
    /// as two links carry it at one time. The goodbyes among it.
    fn carried(room: &mut Room, mut outs: VecDeque<(usize, LobbyOut)>) -> Vec<String> {
        let mut goodbyes = Vec::new();
        while let Some((machine, out)) = outs.pop_front() {
            let mut made = Vec::new();
            match out {
                LobbyOut::LinkSend { link, frame } => {
                    let Some((a, b)) = room.links.get(&link).copied() else { continue };
                    if let Some(link_frame::Frame::Bye(said)) = &frame.frame {
                        goodbyes.push(said.reason.clone());
                    }
                    let to = if a == machine { b } else { a };
                    room.lobbies[to].link_frame(Time(room.now), WALL, link, frame, &mut made);
                    outs.extend(made.into_iter().map(|out| (to, out)));
                }
                LobbyOut::LinkClose { link, .. } => {
                    if let Some((a, b)) = room.links.remove(&link) {
                        for end in [a, b] {
                            room.lobbies[end].link_down(link);
                        }
                    }
                }
                LobbyOut::Dial { .. } => panic!("nobody is called meanwhile"),
                LobbyOut::Keep(kept) => room.kept[machine] = kept,
                LobbyOut::Event(event) => room.events[machine].push(event),
                LobbyOut::Sealed { .. } | LobbyOut::Handed { .. } => {}
            }
        }
        goodbyes
    }

    /// The token of the call a machine makes now.
    fn dialled(room: &mut Room, machine: usize) -> u64 {
        let mut outs = Vec::new();
        room.lobbies[machine].tick(Time(room.now), WALL, &mut outs);
        let tokens: Vec<u64> = outs.iter().filter_map(|out| if let LobbyOut::Dial { token, .. } = out { Some(*token) } else { None }).collect();
        assert_eq!(tokens.len(), 1, "machine {machine} calls: {outs:?}");
        tokens[0]
    }

    /// The two machines of a link that ended call each other at one moment;
    /// the goodbyes that were said. `order`, 0 to 3: which call comes about
    /// first, and whether the other's begins before anything that was said on
    /// the first is read.
    fn crossed(room: &mut Room, order: usize) -> Vec<String> {
        room.now += RECALL_EVERY_MS + 100;
        let (forming, invited) = (dialled(room, 0), dialled(room, 1));
        let calls = if order.is_multiple_of(2) { [(0, forming, 1), (1, invited, 0)] } else { [(1, invited, 0), (0, forming, 1)] };
        let (mut outs, mut goodbyes) = (VecDeque::new(), Vec::new());
        for (a, token, b) in calls {
            linked(room, a, token, b, &mut outs);
            if order >= 2 && let Some((machine, first)) = outs.pop_front() {
                // Its greeting alone arrives before the other call.
                let rest = std::mem::take(&mut outs);
                goodbyes.extend(carried(room, VecDeque::from([(machine, first)])));
                outs = rest;
            }
        }
        goodbyes.extend(carried(room, outs));
        goodbyes
    }

    /// The link between two machines goes down before their codes are
    /// compared, and the two call each other at one moment. The pairing is
    /// begun on the link that is left, and both show its code. It was begun
    /// on the one that was closed for it: neither machine called again, and
    /// no code was shown until the invitation's time ran out. The same where
    /// a machine calls again whose old link nobody saw end.
    #[test]
    fn a_pairing_is_begun_again_on_the_link_that_takes_anothers_place() {
        let one_code = |room: &Room| {
            let (at_one, at_other) = (room.row(0, 1), room.row(1, 0));
            (!at_one.code.is_empty() && at_one.code == at_other.code).then_some(at_one.code)
        };
        for order in 0..4 {
            let mut room = Room::new(2);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            room.form(&[1]).unwrap();
            let before = one_code(&room).expect("a code before the link goes down");
            room.cut(0);
            assert_eq!(crossed(&mut room, order), Vec::<String>::new(), "order {order}");
            let after = one_code(&room);
            assert!(after.as_ref().is_some_and(|code| *code != before), "order {order}: {:?} and {:?}", room.row(0, 1), room.row(1, 0));
            room.confirm_both(0, 1);
            assert!(room.charter_before(1).is_some(), "order {order}: paired, and the charter came");
        }
        // The invited machine's link ended, and the other end has not seen it.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        let link = room.links.keys().next().copied().unwrap();
        room.lobbies[1].link_down(link);
        room.now += RECALL_EVERY_MS + 100;
        let token = dialled(&mut room, 1);
        let mut outs = VecDeque::new();
        linked(&mut room, 1, token, 0, &mut outs);
        carried(&mut room, outs);
        assert!(one_code(&room).is_some(), "{:?} and {:?}", room.row(0, 1), room.row(1, 0));
    }

    /// The machine that forms an epoch and one that accepted call each other
    /// at one moment, as they do where a link between them ends at both ends
    /// together. One link is left, the forming machine's, whichever order
    /// what the two say arrives in; the acceptance stands at both. Each
    /// machine closed its own call for the other's, again and again for as
    /// long as the two called in step.
    #[test]
    fn two_calls_at_one_moment_leave_one_link_and_end_no_acceptance() {
        for order in 0..4 {
            let mut room = Room::new(2);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            room.form(&[1]).unwrap();
            room.confirm_both(0, 1);
            room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
            room.cut(0);
            let goodbyes = crossed(&mut room, order);
            assert_eq!(goodbyes, Vec::<String>::new(), "order {order}");
            assert_eq!(room.links.len(), 1, "order {order}: {:?}", room.links);
            assert_eq!((room.row(0, 1).standing, room.row(1, 0).standing), (Standing::Accepted, Standing::Accepted), "order {order}");
            let (link, ends) = room.links.iter().next().map(|(link, ends)| (*link, *ends)).unwrap();
            assert_eq!(ends, (0, 1), "order {order}: the forming machine's call stands");
            assert!(room.lobbies.iter_mut().all(|lobby| lobby.relation_of_link(link).is_some()), "order {order}: at both ends");
            // A machine that lost the link calls again, and is taken.
            room.cut(1);
            room.run(RECALL_EVERY_MS + 200);
            assert_eq!((room.row(0, 1).standing, room.links.len()), (Standing::Accepted, 1), "order {order}");
        }
    }

    /// A call that reaches another machine than the one it was for says
    /// nothing of that machine's own invitation.
    #[test]
    fn a_goodbye_on_another_link_ends_no_invitation() {
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        for machine in [1, 2] {
            room.confirm_both(0, machine);
        }
        for machine in [1, 2] {
            room.with(machine, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        }
        // The first machine has the address the second had: the call for the second reaches it.
        room.cut(2);
        room.now += RECALL_EVERY_MS + 100;
        let token = dialled(&mut room, 0);
        let mut outs = VecDeque::new();
        linked(&mut room, 0, token, 1, &mut outs);
        assert_eq!(carried(&mut room, outs), ["another machine was called"]);
        assert_eq!((room.row(1, 0).standing, room.row(0, 1).standing, room.row(0, 2).standing), (Standing::Accepted, Standing::Accepted, Standing::Accepted));
    }

    /// Two instances of one name are told apart in the charter by a number.
    /// After a restart the forming machine holds that name for the second,
    /// which greets with its own as before.
    #[test]
    fn an_instance_with_a_numbered_name_keeps_its_place_over_a_restart_of_the_forming_machine() {
        let mut room = Room::called(&["Embra", "Embra", "Cerulean"]);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        for machine in [1, 2] {
            room.confirm_both(0, machine);
        }
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.cut(0);
        let (mut lobby, bus) = Room::lobby_called(0, 2, "Embra");
        lobby.resume(room.kept[0].as_ref().unwrap(), room.time()).unwrap();
        (room.lobbies[0], room.bus[0]) = (lobby, bus);
        assert_eq!(room.row(0, 1).name, "Embra-2");
        room.run(RECALL_EVERY_MS + 200);
        let row = room.row(0, 1);
        assert_eq!((row.standing, row.why.as_str()), (Standing::Accepted, ""));
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Invited);
    }

    /// What was formed or accepted on another build is over at a start on
    /// this one, as an epoch that had begun is held apart. The machine that
    /// forms the epoch reads why when it calls.
    #[test]
    fn an_invitation_of_another_build_is_over_at_a_start_and_its_inviter_reads_why() {
        let other = "0.37.0-phase2 ffffffffff";
        let updated = |room: &mut Room, machine: usize, start: u64| {
            room.cut(machine);
            let (mut lobby, bus) = Room::lobby_of(machine, start);
            lobby.machine.build = other.to_string();
            lobby.resume(room.kept[machine].as_ref().unwrap(), room.time()).unwrap();
            (room.lobbies[machine], room.bus[machine]) = (lobby, bus);
            room.with(machine, |lobby, _, _, outs| lobby.end_what_another_build_formed(outs));
        };
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        for machine in [1, 0] {
            room.with(machine, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        }
        // A start on the same build ends nothing.
        room.with(1, |lobby, _, _, outs| lobby.end_what_another_build_formed(outs));
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Invited);
        updated(&mut room, 1, 2);
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
        assert!(room.kept[1].as_ref().is_some_and(|kept| kept.charter.is_empty() && kept.declined.len() == 1));
        room.run(RECALL_EVERY_MS + 200);
        let row = room.row(0, 1);
        assert_eq!(row.standing, Standing::Failed);
        assert!(row.why.contains(other) && !room.lobbies[0].startable(), "{}", row.why);

        // At the forming machine it is over for the ones it had invited.
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        updated(&mut room, 0, 2);
        assert_eq!(room.lobbies[0].phase(), LobbyPhase::Idle);
        assert!(room.events[0].iter().any(|event| matches!(event, LobbyEvent::Dropped(why) if why.contains(other))));
        room.run(RECALL_EVERY_MS + 200);
        assert_eq!(room.lobbies[1].phase(), LobbyPhase::Idle);
    }

    /// An answer that was given outlasts a restart of the service on
    /// either machine: what is kept is the charter and the answers, the
    /// machines call each other again, and the epoch begins.
    #[test]
    fn what_was_proposed_and_answered_outlasts_a_restart() {
        let mut room = Room::new(3);
        for machine in [1, 2] {
            room.with(machine, |lobby, _, now, _| lobby.open(now));
        }
        room.form(&[1, 2]).unwrap();
        room.confirm_both(0, 1);
        room.confirm_both(0, 2);
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert!(room.kept.iter().all(Option::is_some), "the charter is proposed: each machine keeps its place");

        // The invited machine that answered is restarted, and so is the inviter.
        for machine in [1, 0] {
            room.cut(machine);
            let (mut lobby, bus) = Room::lobby_of(machine, 2);
            lobby.resume(room.kept[machine].as_ref().unwrap(), room.time()).unwrap();
            room.lobbies[machine] = lobby;
            room.bus[machine] = bus;
        }
        assert_eq!((room.lobbies[0].phase(), room.lobbies[1].phase()), (LobbyPhase::Forming, LobbyPhase::Invited));
        assert_eq!((room.row(0, 1).standing, room.row(0, 2).standing), (Standing::Accepted, Standing::Proposed), "the inviter kept the answer it had");
        assert!(room.lobbies[1].answered());
        room.run(RECALL_EVERY_MS + 200);
        assert!(room.links.len() >= 2, "the machines called each other again");

        // The third machine answers now, to an inviter that was restarted.
        room.with(2, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert_eq!(room.row(0, 2).standing, Standing::Accepted);
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
        let sealed = room.sealed[0].clone().unwrap();
        assert_eq!((room.sealed[1].as_ref(), room.sealed[2].as_ref()), (Some(&sealed), Some(&sealed)));
        assert_eq!(Sealed::read(&sealed, &FakeTrust).unwrap().members().count(), 3);

        // What was kept is of the machine it was kept on.
        let (mut other, _) = Room::lobby_of(3, 1);
        let kept = Pending { leads: false, charter: sealed.charter.clone(), member: 1, ..Pending::default() };
        assert_eq!(other.resume(&kept, Time(0)).unwrap_err(), "what was kept is of another machine");
    }

    /// A member that misbehaves hands a machine that accepted the sealed
    /// charter with another member's answer left out. Every answer in it
    /// verifies by itself and the machine's own is there: read without
    /// its leader's set it was the charter of an epoch with fewer members,
    /// and the machine held another epoch than the others. It is not
    /// taken, and the invitation stays for the charter as its leader
    /// sealed it, whoever brings that. Sent by the inviter itself, such a
    /// charter ends the invitation, as any that does not hold.
    #[test]
    fn a_sealed_charter_with_an_answer_left_out_is_not_taken_whoever_hands_it() {
        // Every machine accepted; the third one's link went before the
        // leader started, so it is not handed the charter yet.
        let waiting = || {
            let mut room = Room::new(3);
            for machine in [1, 2] {
                room.with(machine, |lobby, _, now, _| lobby.open(now));
            }
            room.form(&[1, 2]).unwrap();
            room.confirm_both(0, 1);
            room.confirm_both(0, 2);
            for machine in [1, 2, 0] {
                room.with(machine, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
            }
            room.cut(2);
            room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
            let sealed = room.sealed[0].clone().unwrap();
            assert!(room.sealed[1].is_some() && room.sealed[2].is_none());
            (room, sealed)
        };
        let handed = |room: &mut Room, from: usize, sealed: &SealedCharter| {
            let link = 900 + room.next_link;
            room.next_link += 1;
            let shown = Shown { leaf: fake::leaf(NAMES[from], 1), ca_certificate: fake::ca(NAMES[from]), exporter: vec![9; EXPORT_LEN], from: reach_of(from) };
            let mut outs = Vec::new();
            room.lobbies[2].link_up(Time(room.now), WALL, link, shown, None, &mut outs);
            room.lobbies[2].link_frame(Time(room.now), WALL, link, frame_of(link_frame::Frame::SealedCharter(sealed.clone())), &mut outs);
            room.act(2, outs);
        };
        let member_of = |acceptance: &Acceptance| AcceptanceBody::decode(acceptance.signed.as_slice()).unwrap().member;

        let (mut room, sealed) = waiting();
        let view = CharterView::read(&sealed.charter, &FakeTrust).unwrap();
        assert!(view.charter.sealed_as_a_set && sealed.set.is_some(), "a charter formed here says it is sealed as a set, and carries its leader's");
        assert_eq!(sealed.acceptances.len(), 3);
        // The second machine hands it without its own answer, and without the leader's word at all.
        let fewer = SealedCharter { acceptances: sealed.acceptances.iter().filter(|acceptance| member_of(acceptance) != 1).cloned().collect(), ..sealed.clone() };
        assert!(fewer.acceptances.iter().all(|acceptance| read_acceptance(&view, acceptance, &FakeTrust).is_ok()) && fewer.acceptances.len() == 2);
        for wrong in [fewer.clone(), SealedCharter { set: None, ..sealed.clone() }, SealedCharter { set: None, ..fewer.clone() }] {
            handed(&mut room, 1, &wrong);
            assert!(room.sealed[2].is_none(), "it is not taken");
            assert_eq!(room.lobbies[2].phase(), LobbyPhase::Invited, "the invitation stays: the machine that sent it is not the inviter");
        }
        // The charter as its leader sealed it is taken from that same machine.
        handed(&mut room, 1, &sealed);
        assert_eq!(room.sealed[2].as_ref(), Some(&sealed));

        // The inviter's own word is another matter: what it sends holds, or the invitation is over.
        let (mut room, sealed) = waiting();
        let fewer = SealedCharter { acceptances: sealed.acceptances.iter().filter(|acceptance| member_of(acceptance) != 1).cloned().collect(), ..sealed };
        handed(&mut room, 0, &fewer);
        assert!(room.sealed[2].is_none());
        let why = format!("the sealed charter it sent does not hold: {}", crate::charter::NOT_THE_SET);
        assert!(room.events[2].iter().any(|event| matches!(event, LobbyEvent::Dropped(said) if *said == why)), "{:?}", room.events[2].last());
    }

    /// A decline that does not arrive (the link went down while the soul
    /// judged, the service started again, or the inviter was away as it was
    /// sent) is given when the inviter calls again. The invitation was
    /// dropped with the answer, so that call began another one here, whose
    /// charter was handed to nobody, and the inviter's operator read
    /// minutes later that the code was not compared in time (a review of
    /// 2026-12-27).
    #[test]
    fn a_decline_that_did_not_arrive_is_given_when_the_inviter_calls_again() {
        let refused = Clearance { verdict: Verdict::Refuse as i32, rationale: "The goal hands over what I keep.".into(), ..allow() };
        // With no link to send it on, and on one whose other end is gone.
        for cut in [true, false] {
            let mut room = Room::new(3);
            room.with(1, |lobby, _, now, _| lobby.open(now));
            room.form(&[1]).unwrap();
            room.confirm_both(0, 1);
            if cut {
                room.cut(1);
            }
            room.down[0] = true;
            room.with(1, |lobby, _, _, outs| lobby.answer(false, refused.clone(), outs)).unwrap();
            assert_eq!((room.lobbies[1].phase(), room.row(0, 1).standing), (LobbyPhase::Idle, Standing::Proposed), "the answer did not arrive");
            let told = room.events[1].len();
            room.down[0] = false;
            room.run(RECALL_EVERY_MS + 200);
            let row = room.row(0, 1);
            assert_eq!((row.standing, row.clearance), (Standing::Declined, Some(refused.clone())), "{cut}");
            assert_eq!((room.lobbies[1].phase(), room.events[1].len()), (LobbyPhase::Idle, told), "it is no invitation anew: {cut}");
            assert!(room.links.is_empty(), "{cut}");
            // Another epoch of the same machine is another invitation.
            room.with(0, |lobby, _, _, outs| lobby.void(WALL, "", outs)).unwrap();
            room.form(&[1]).unwrap();
            assert_eq!(room.lobbies[1].phase(), LobbyPhase::Invited, "{cut}");
        }
    }

    /// A machine that accepted and did not get the sealed charter (its
    /// link went as the inviter started) calls the inviter again and is
    /// handed it by whoever answers for that epoch: the lobby's part is to
    /// call, with its answer.
    #[test]
    fn a_machine_that_accepted_calls_again_with_its_answer() {
        let mut room = Room::new(2);
        room.with(1, |lobby, _, now, _| lobby.open(now));
        room.form(&[1]).unwrap();
        room.confirm_both(0, 1);
        room.cut(1);
        room.down[0] = true;
        room.with(1, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        assert_eq!(room.row(0, 1).standing, Standing::Proposed, "the answer did not arrive");
        room.down[0] = false;
        room.run(RECALL_EVERY_MS + 200);
        assert_eq!(room.row(0, 1).standing, Standing::Accepted, "it called again and gave its answer");
        room.with(0, |lobby, _, _, outs| lobby.answer(true, allow(), outs)).unwrap();
        room.with(0, |lobby, _, _, outs| lobby.start(outs)).unwrap();
        assert!(room.sealed[1].is_some());
    }
}
