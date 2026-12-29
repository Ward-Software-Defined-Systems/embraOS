//! The epoch's ledger, as far as the protocol decides of it.
//!
//! The ledger is no part of this crate. Each member keeps it in a database
//! of its own beside its swarm service, and the databases carry its records
//! to each other themselves (the vendored database's replication). A record
//! is one change of one member's **stream**: numbered, chained to the one
//! before by its hash, and signed with the stream's key. None of that
//! travels through the swarm's logs.
//!
//! What the members have to agree on is where the ledger **ends**, and that
//! is the leader's to write, as everything is that every member agrees on
//! (`state`). The close is pause, gather, seal:
//!
//! - The leader pauses the epoch. A member that applies the pause freezes
//!   its ledger under a label the pause entry gives ([`pause_label`]): it
//!   writes no record from then on, and tells the other members' databases
//!   as held what it held then, and nothing it takes from them later.
//! - The leader's database goes on reading the members'. Once a majority of
//!   the members is frozen under that label and none of them tells a head
//!   the leader's own database does not hold ([`gathered`]), the leader
//!   writes `declare` with its own heads.
//! - A member that applies the `declare` seals its ledger at exactly those
//!   heads. What it holds past them it sets aside.
//!
//! Why nothing that counted is lost. A record counts as settled when a
//! majority of the members tell it as held. A member tells a head while it
//! is not frozen, and then holds it when it freezes later, or while it is
//! frozen, and then the head is in what it froze with. So every member of
//! that majority has the record in what it tells under the close's label.
//! The leader waited for a majority under that label; two majorities share
//! a member; that member tells the record; the leader does not write
//! `declare` before it holds it. A record that reaches a frozen member
//! later is told as held by nobody, and can settle nowhere.
//!
//! A `declare` is applied like every state entry of a leader's: once a
//! majority holds it, or a later claim fenced it in. One that only its
//! author held is in effect nowhere, and seals nothing.
//!
//! The argument rests on one thing a member must never do: tell more than
//! it froze with while a close under that freeze can still be written. So
//! a frozen ledger is opened, or frozen anew, only by a state that reached
//! the entry it was frozen by ([`pause_of`]): a service that starts again
//! knows less than it knew, for a moment, and changes nothing until it
//! knows as much. A ledger frozen for good (the epoch was voided or ended,
//! the machine removed) keeps what it froze with, and a seal that was
//! asked for is given up for no other stand.
//!
//! And what a database cannot take back waits for a state that is final
//! (`Member::state_is_final`). A member applies what lies inside a claim's
//! fence when it takes the claim, and a claim that no majority took can be
//! passed by: the epoch then goes on from the term before, as if those
//! entries had not been applied. A state says so of itself again; a
//! ledger that was opened or sealed on them does not. So a ledger is
//! opened, sealed and frozen for good once its machine's term is one a
//! majority took, and until then a pause freezes it and nothing else is
//! done to it.
//!
//! The members that count are the members in effect when the `declare` is
//! applied: a record that a majority held and whose holders were removed
//! since may be set aside by the close.

use prost::Message as _;

use crate::chain::{self, Trust};
use crate::charter::Sealed;
use crate::crypto::{self, BusKey};
use crate::frame;
use crate::log::Entry;
use crate::proto::{Declare, Envelope, LedgerBinding, LedgerHead, LedgerStatement, Outcome};
use crate::state::View;
use crate::wire::{CTX_ENTRY, CTX_LEDGER_STREAM};

/// The length of a stream's name and of a change's hash.
pub const NAME_LEN: usize = 32;

/// A stream of the ledger as far as a machine holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Head {
    /// The stream's name: the key its changes are signed with.
    pub origin: [u8; NAME_LEN],
    /// The number of its last change that is held.
    pub oseq: u64,
    /// That change's hash.
    pub hash: [u8; NAME_LEN],
}

impl Head {
    /// A head as the wire carries it; `None` for one that does not read.
    pub fn from_wire(wire: &LedgerHead) -> Option<Head> {
        Some(Head { origin: wire.origin.as_slice().try_into().ok()?, oseq: wire.oseq, hash: wire.hash.as_slice().try_into().ok()? })
    }

    pub fn to_wire(&self) -> LedgerHead {
        LedgerHead { origin: self.origin.to_vec(), oseq: self.oseq, hash: self.hash.to_vec() }
    }
}

/// What a ledger database tells another of an epoch's ledger: the label it
/// is frozen under, and each stream's head it tells as held.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Told {
    pub frozen: Option<String>,
    pub heads: Vec<Head>,
}

/// This machine's own ledger database, as its service last saw it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Own {
    /// The label it is frozen under.
    pub frozen: Option<String>,
    /// Each stream's head that is on its disk.
    pub heads: Vec<Head>,
    /// The heads of the seal that was asked of it, taken or still waited
    /// for.
    pub seal: Option<Vec<Head>>,
    /// Whose some stream of `heads` is, is not known yet: it may be no
    /// member's, and no part of the epoch's end.
    pub unsure: bool,
}

/// What this machine's service saw of the ledgers when it last looked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// This machine's own database; `None` while the service has not seen
    /// it since it started, and while it does not answer.
    pub own: Option<Own>,
    /// Each member's by its number, as that member's database told this
    /// machine's when it last answered. `None` for a member whose database
    /// does not answer now, and at this machine's own number.
    pub members: Vec<Option<Told>>,
}

/// Where the ledger stands by the epoch's state: what a member's service
/// makes its database be.
#[derive(Clone, Debug, PartialEq)]
pub enum Stand {
    /// It takes this machine's records.
    Open,
    /// It takes no record of this machine, under this label: the epoch is
    /// paused, was voided, or this machine is no member any more.
    Frozen(String),
    /// It ends at these heads, and says so with this statement.
    Sealed { heads: Vec<Head>, statement: LedgerStatement },
}

/// The label a ledger is frozen under for the pause the leader of `term`
/// wrote at `seq` of its log: the same at every member.
pub fn pause_label(term: u64, seq: u64) -> String {
    format!("pause {term}.{seq}")
}

/// The pause a label names: the term, and the place in that term's
/// leader's log. `None` for every other label.
pub fn pause_of(label: &str) -> Option<(u64, u64)> {
    let (term, seq) = label.strip_prefix("pause ")?.split_once('.')?;
    let plain = |digits: &str| !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit()) && (digits == "0" || !digits.starts_with('0'));
    if !plain(term) || !plain(seq) {
        return None;
    }
    Some((term.parse().ok()?, seq.parse().ok()?))
}

/// The label of a ledger whose epoch an operator voided: it is not closed.
pub const VOIDED: &str = "void";
/// The label of the ledger of a machine that is no member any more.
pub const REMOVED: &str = "removed";
/// The label of a ledger whose epoch ended by a `declare` that names no
/// end of it (its leader kept none): it is not closed.
pub const ENDED: &str = "ended";

/// What a member's state says of its ledger: where the ledger stands by
/// it, the pause in effect by it, and whether it is final (no later claim
/// undoes it: `Member::state_is_final`).
#[derive(Clone, Debug, PartialEq)]
pub struct ByState {
    pub stand: Stand,
    pub paused: Option<(u64, u64)>,
    pub is_final: bool,
}

/// What a member's service is to make of its ledger database now, given
/// what the member's state says (`by`), what the database is (`own`), and
/// whether the state reached a place of a leader's log (`reached`).
/// `None`: nothing, or nothing yet.
///
/// What a database cannot take back is done on a final state alone: on
/// one that is not, a pause freezes an open ledger and nothing else is
/// done. An operator's void is this machine's own and waits for nothing.
pub fn instruction(by: &ByState, own: &Own, reached: impl Fn(u64, u64) -> bool) -> Option<Stand> {
    let voided = matches!(&by.stand, Stand::Frozen(label) if label == VOIDED);
    let paused_only;
    let want = if by.is_final || voided {
        &by.stand
    } else {
        let (term, seq) = by.paused?;
        paused_only = Stand::Frozen(pause_label(term, seq));
        &paused_only
    };
    let sealed_so = |heads: &[Head]| matches!(want, Stand::Sealed { heads: wanted, .. } if wanted.as_slice() == heads);
    // A seal that was asked for is given up for nothing but another seal.
    if let Some(heads) = &own.seal {
        return (matches!(want, Stand::Sealed { .. }) && !sealed_so(heads)).then(|| want.clone());
    }
    match (want, own.frozen.as_deref()) {
        (Stand::Sealed { .. }, _) => Some(want.clone()),
        (Stand::Open, None) => None,
        (Stand::Frozen(_), None) => Some(want.clone()),
        (Stand::Frozen(label), Some(under)) if label == under => None,
        (Stand::Open | Stand::Frozen(_), Some(under)) => {
            // Frozen by a pause: opened, or frozen by a later pause, once
            // a final state reached that pause and knows what came after
            // it. Frozen for good, it keeps what it froze with.
            let (term, seq) = pause_of(under)?;
            let again = match want {
                Stand::Open => true,
                Stand::Frozen(label) => pause_of(label).is_some(),
                Stand::Sealed { .. } => false,
            };
            (again && by.is_final && reached(term, seq)).then(|| want.clone())
        }
    }
}

/// Whether a machine that holds `own` holds every stream at least as far as
/// `theirs` tells it. Two machines that hold a stream equally far hold the
/// same change there.
pub fn covers(own: &[Head], theirs: &[Head]) -> bool {
    theirs.iter().all(|their| own.iter().any(|mine| mine.origin == their.origin && (mine.oseq > their.oseq || (mine.oseq == their.oseq && mine.hash == their.hash))))
}

/// What the leader makes of the ledgers while it closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gathered {
    /// The ledger ends at these heads, this machine's own.
    Ready(Vec<Head>),
    /// Not yet: the members that are waited for.
    Waits(Vec<usize>),
}

/// The close's rule. This machine's ledger is frozen under `label`, and
/// whose each of its streams is, is known; a
/// member counts when its database tells that it is frozen under `label`
/// too and tells no head this machine's does not hold; every member the
/// leader hears (`hears`: the swarm's own pulses) counts, and those that
/// count are a majority of the members in effect. A member that is not
/// heard and does not count is not waited for.
pub fn gathered(view: &View, me: usize, label: &str, seen: &Seen, hears: impl Fn(usize) -> bool) -> Gathered {
    let Some(own) = seen.own.as_ref().filter(|own| own.frozen.as_deref() == Some(label) && own.seal.is_none() && !own.unsure) else {
        return Gathered::Waits(vec![me]);
    };
    let (mut waits, mut unheard, mut with) = (Vec::new(), Vec::new(), 1);
    for member in (0..crate::MAX_MEMBERS).filter(|member| *member != me && view.is_member(*member)) {
        let counts = seen.members.get(member).and_then(Option::as_ref).is_some_and(|told| told.frozen.as_deref() == Some(label) && covers(&own.heads, &told.heads));
        if counts {
            with += 1;
        } else if hears(member) {
            waits.push(member);
        } else {
            unheard.push(member);
        }
    }
    if !waits.is_empty() {
        return Gathered::Waits(waits);
    }
    if with < view.majority() {
        return Gathered::Waits(unheard);
    }
    let mut heads = own.heads.clone();
    heads.sort();
    Gathered::Ready(heads)
}

/// The `declare` of an epoch with a ledger.
pub fn declare_with(outcome: Outcome, note: &str, heads: &[Head]) -> Declare {
    Declare { outcome: outcome as i32, note: note.to_string(), ledger: heads.iter().map(Head::to_wire).collect(), ledger_sealed: true }
}

/// The heads a `declare` ends the ledger at; `None` for one that ends
/// none (a leader without a ledger, a `void`), and for one whose heads do
/// not read.
pub fn heads_of(declare: &Declare) -> Option<Vec<Head>> {
    if !declare.ledger_sealed {
        return None;
    }
    declare.ledger.iter().map(Head::from_wire).collect()
}

/// How an epoch ended, as a sealed ledger's statement says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed {
    pub outcome: Outcome,
    pub note: String,
    /// The machine that wrote the `declare`, the term it wrote it in and
    /// its place in that machine's log.
    pub author: usize,
    pub term: u64,
    pub seq: u64,
    /// The entry's hash.
    pub hash: [u8; NAME_LEN],
    /// Its clock when it wrote it, ms since 1970.
    pub wall_ms: u64,
    pub heads: Vec<Head>,
}

/// The machine, the start and the key a key entry vouches for. The machine
/// joined the epoch: one the charter names that declined, or did not answer,
/// has no word in its ledger.
fn key_of(sealed: &Sealed, trust: &dyn Trust, key: &Envelope) -> Result<(usize, u64, Vec<u8>), String> {
    let entry = Entry::read(key.clone()).map_err(|_| "its key entry does not read".to_string())?;
    if entry.body.kind != frame::KEY {
        return Err("its key entry is no start's key".to_string());
    }
    let public = chain::start_key(sealed, trust, &entry).ok_or("its key entry is not vouched for by a certificate of a machine of this epoch")?;
    let author = entry.body.author as usize;
    if !sealed.is_member(author) {
        return Err("its author did not join this epoch".to_string());
    }
    Ok((author, entry.body.start_id, public))
}

/// Reads a sealed ledger's statement with the charter alone: the `declare`
/// is of this epoch, signed with the key a start of its author's was
/// vouched for by that machine's certificate, and its author is the one
/// machine that can lead the term it names. A machine that holds the
/// epoch's logs knows more, whether that term was claimed and the entry is
/// in effect, and reads the logs; this is for a machine that was away
/// while the epoch ended and has only a member's sealed ledger to read.
pub fn read_statement(sealed: &Sealed, trust: &dyn Trust, statement: &LedgerStatement) -> Result<Closed, String> {
    if statement.epoch_id != sealed.view.epoch.0 {
        return Err("it is of another epoch".to_string());
    }
    let (Some(declare), Some(key)) = (&statement.declare, &statement.key) else {
        return Err("it carries no declare, or no key entry".to_string());
    };
    let (author, start, public) = key_of(sealed, trust, key)?;
    let entry = Entry::read(declare.clone()).map_err(|_| "its declare does not read".to_string())?;
    if entry.body.epoch_id != sealed.view.epoch.0 || entry.body.kind != frame::DECLARE {
        return Err("its declare is no declare of this epoch".to_string());
    }
    if entry.body.author as usize != author || entry.body.start_id != start {
        return Err("its key entry is of another start than its declare".to_string());
    }
    if sealed.view.leader_of(entry.body.term) != author {
        return Err(format!("its declare was written by a machine that cannot lead term {}", entry.body.term));
    }
    if !crypto::verify(&public, CTX_ENTRY, &entry.envelope.body, &entry.envelope.signature) {
        return Err("its declare is not signed with its author's key".to_string());
    }
    let said = Declare::decode(entry.body.payload.as_slice()).map_err(|_| "its declare does not read".to_string())?;
    let outcome = match Outcome::try_from(said.outcome) {
        Ok(outcome @ (Outcome::Satisfied | Outcome::Broken)) => outcome,
        _ => return Err("its declare says neither satisfied nor broken".to_string()),
    };
    let Some(mut heads) = heads_of(&said) else {
        return Err("its declare names no end of the ledger".to_string());
    };
    heads.sort();
    Ok(Closed { outcome, note: said.note, author, term: entry.body.term, seq: entry.body.seq, hash: entry.hash, wall_ms: entry.body.wall_ms, heads })
}

/// What a member signs when it says that a stream is its own.
fn binding_message(epoch: &[u8], member: u32, origin: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(epoch.len() + 4 + origin.len());
    message.extend_from_slice(epoch);
    message.extend_from_slice(&member.to_be_bytes());
    message.extend_from_slice(origin);
    message
}

/// A member's word that the stream `origin` of the epoch's ledger is its
/// own, signed with the key of the start whose `key` entry this is.
pub fn bind(key_entry: &Entry, bus: &BusKey, origin: &[u8; NAME_LEN]) -> LedgerBinding {
    let (epoch, member) = (key_entry.body.epoch_id.clone(), key_entry.body.author);
    let signature = bus.sign(CTX_LEDGER_STREAM, &binding_message(&epoch, member, origin));
    LedgerBinding { epoch_id: epoch, member, origin: origin.to_vec(), key: Some(key_entry.envelope.clone()), signature }
}

/// Reads the binding that was found in the stream `within`, with the charter
/// alone: the member that stream is of. The member's key signed the stream's
/// name, and the stream's own key wrote the record it stands in: a member's
/// word that another's stream is its own is written in its own stream, and
/// says nothing.
pub fn read_binding(sealed: &Sealed, trust: &dyn Trust, binding: &LedgerBinding, within: &[u8; NAME_LEN]) -> Result<usize, String> {
    if binding.epoch_id != sealed.view.epoch.0 {
        return Err("it is of another epoch".to_string());
    }
    let Some(key) = &binding.key else {
        return Err("it carries no key entry".to_string());
    };
    let (author, _, public) = key_of(sealed, trust, key)?;
    let origin: [u8; NAME_LEN] = binding.origin.as_slice().try_into().map_err(|_| "it names no stream".to_string())?;
    if origin != *within {
        return Err("it names another stream than the one it stands in".to_string());
    }
    if binding.member as usize != author {
        return Err("it names another member than its key entry's author".to_string());
    }
    if !crypto::verify(&public, CTX_LEDGER_STREAM, &binding_message(&binding.epoch_id, binding.member, &origin), &binding.signature) {
        return Err("it is not signed with its member's key".to_string());
    }
    Ok(author)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(origin: u8, oseq: u64) -> Head {
        // A change's hash is of its stream and its number here: two
        // machines that hold a stream equally far hold the same change.
        Head { origin: [origin; NAME_LEN], oseq, hash: [origin ^ (oseq as u8); NAME_LEN] }
    }

    fn told(label: Option<&str>, heads: &[Head]) -> Option<Told> {
        Some(Told { frozen: label.map(str::to_string), heads: heads.to_vec() })
    }

    fn view(members: u32) -> View {
        View { members, frame: 0, paused: true }
    }

    /// A machine covers another when it holds every stream at least as far,
    /// and at the same number the same change.
    #[test]
    fn a_machine_covers_what_another_tells_when_it_holds_every_stream_as_far() {
        let own = [head(1, 5), head(2, 3)];
        assert!(covers(&own, &[]));
        assert!(covers(&own, &[head(1, 5)]));
        assert!(covers(&own, &[head(2, 2), head(1, 4)]));
        assert!(!covers(&own, &[head(1, 6)]), "a change it does not hold");
        assert!(!covers(&own, &[head(3, 1)]), "a stream it does not hold");
        let mut other = head(1, 5);
        other.hash = [9; NAME_LEN];
        assert!(!covers(&own, &[other]), "another change at the same number");
        assert!(covers(&own, &[Head { hash: [9; NAME_LEN], ..head(1, 4) }]), "below its own head the hash is the chain's to hold");
    }

    /// The close waits for every member the leader hears to be frozen
    /// under the pause's label and to tell nothing the leader lacks, and
    /// for those to be a majority; a member that is not heard is not
    /// waited for while they are.
    #[test]
    fn the_ledger_is_gathered_when_every_member_heard_is_frozen_under_the_label_and_they_are_a_majority() {
        let label = pause_label(2, 9);
        assert_eq!(label, "pause 2.9");
        let held = [head(1, 5), head(2, 3), head(3, 1)];
        let own = |frozen: Option<&str>| Some(Own { frozen: frozen.map(str::to_string), heads: held.to_vec(), ..Own::default() });
        let seen = |own_label: Option<&str>, members: Vec<Option<Told>>| Seen { own: own(own_label), members };
        let nobody = |_: usize| false;
        let everybody = |_: usize| true;
        // Five members, this machine the first: three are a majority.
        let five = view(0b11111);
        let ready = seen(Some(&label), vec![None, told(Some(&label), &[head(2, 3)]), told(Some(&label), &[head(1, 4), head(3, 1)]), None, None]);
        assert_eq!(gathered(&five, 0, &label, &ready, nobody), Gathered::Ready(held.to_vec()));
        // A member that is heard is waited for: one whose database does
        // not answer too.
        assert_eq!(gathered(&five, 0, &label, &ready, |member| member == 4), Gathered::Waits(vec![4]));
        assert_eq!(gathered(&five, 0, &label, &ready, everybody), Gathered::Waits(vec![3, 4]));
        // One that is not frozen yet, is frozen under another pause's
        // label, or tells a head this machine does not hold does not
        // count: heard, it is waited for; unheard, the others are no
        // majority without it.
        for late in [told(None, &[head(2, 3)]), told(Some("pause 1.4"), &[head(2, 3)]), told(Some(&label), &[head(2, 4)])] {
            let short = seen(Some(&label), vec![None, late, told(Some(&label), &[]), None, None]);
            assert_eq!(gathered(&five, 0, &label, &short, |member| member == 1), Gathered::Waits(vec![1]));
            assert_eq!(gathered(&five, 0, &label, &short, nobody), Gathered::Waits(vec![1, 3, 4]));
        }
        // This machine's own database is frozen first, is seen, and has no
        // seal asked of it.
        let others = vec![None, told(Some(&label), &[]), told(Some(&label), &[]), None, None];
        assert_eq!(gathered(&five, 0, &label, &seen(None, others.clone()), nobody), Gathered::Waits(vec![0]));
        assert_eq!(gathered(&five, 0, &label, &seen(Some("pause 2.8"), others.clone()), nobody), Gathered::Waits(vec![0]));
        assert_eq!(gathered(&five, 0, &label, &Seen { own: None, members: others.clone() }, nobody), Gathered::Waits(vec![0]));
        let sealing = Seen { own: Some(Own { frozen: Some(label.clone()), heads: held.to_vec(), seal: Some(Vec::new()), unsure: false }), members: others.clone() };
        assert_eq!(gathered(&five, 0, &label, &sealing, nobody), Gathered::Waits(vec![0]));
        // Nor does it close while whose a stream is, is not known.
        let mut unsure = seen(Some(&label), others);
        assert_eq!(gathered(&five, 0, &label, &unsure, nobody), Gathered::Ready(held.to_vec()));
        unsure.own.as_mut().unwrap().unsure = true;
        assert_eq!(gathered(&five, 0, &label, &unsure, nobody), Gathered::Waits(vec![0]));
        // A machine that was removed is not counted and not waited for.
        let three = view(0b01011);
        let removed = seen(Some(&label), vec![None, told(Some(&label), &[]), told(None, &[head(9, 9)]), None, None]);
        assert_eq!(gathered(&three, 0, &label, &removed, everybody), Gathered::Waits(vec![3]));
        assert_eq!(gathered(&three, 0, &label, &removed, |member| member == 2), Gathered::Ready(held.to_vec()));
        // Two members: both.
        let two = view(0b11);
        assert_eq!(gathered(&two, 0, &label, &seen(Some(&label), vec![None, None]), nobody), Gathered::Waits(vec![1]));
        assert_eq!(gathered(&two, 1, &label, &seen(Some(&label), vec![told(Some(&label), &held), None]), everybody), Gathered::Ready(held.to_vec()));
        // The heads are said in the streams' order.
        let unordered = Seen { own: Some(Own { frozen: Some(label.clone()), heads: vec![head(3, 1), head(1, 5)], ..Own::default() }), members: vec![told(Some(&label), &[]), None] };
        assert_eq!(gathered(&two, 1, &label, &unordered, nobody), Gathered::Ready(vec![head(1, 5), head(3, 1)]));
    }

    #[test]
    fn a_pauses_label_is_read_back_and_no_other_label_is_one() {
        assert_eq!(pause_of(&pause_label(7, 123)), Some((7, 123)));
        assert_eq!(pause_of(&pause_label(u64::MAX, u64::MAX)), Some((u64::MAX, u64::MAX)));
        let others = [VOIDED, REMOVED, ENDED, "", "pause", "pause 7", "pause 7.", "pause .3", "pause 7.3.1", "pause 07.3", "pause 7.03", "pause +7.3", "pause 7.3 ", " pause 7.3"];
        for other in others.into_iter().chain(["pause 7.99999999999999999999999", "stop 7.3", "paused 7.3", "by hand 7.3", "pause  7.3", "pause7.3"]) {
            assert_eq!(pause_of(other), None, "{other:?}");
        }
    }

    /// What a service makes of its database: it freezes and seals at once,
    /// and opens or freezes anew only what a pause froze, once its state
    /// reached that pause.
    #[test]
    fn a_frozen_ledger_is_opened_only_by_a_state_that_reached_the_pause_it_was_frozen_by() {
        let statement = LedgerStatement::default();
        let sealed = |heads: &[Head]| Stand::Sealed { heads: heads.to_vec(), statement: statement.clone() };
        let frozen = |label: &str| Stand::Frozen(label.to_string());
        let own = |label: Option<&str>, seal: Option<&[Head]>| Own { frozen: label.map(str::to_string), seal: seal.map(<[Head]>::to_vec), ..Own::default() };
        let by = |stand: &Stand| ByState { stand: stand.clone(), paused: None, is_final: true };
        let at = |term: u64, seq: u64| move |t: u64, s: u64| (t, s) == (term, seq);
        let never = |_: u64, _: u64| false;
        let always = |_: u64, _: u64| true;
        // An open ledger is frozen and sealed as the state says.
        assert_eq!(instruction(&by(&Stand::Open), &own(None, None), never), None);
        for want in [frozen("pause 1.4"), frozen(VOIDED), frozen(REMOVED), frozen(ENDED), sealed(&[head(1, 2)])] {
            assert_eq!(instruction(&by(&want), &own(None, None), never), Some(want.clone()));
        }
        // Frozen as the state says: nothing.
        assert_eq!(instruction(&by(&frozen("pause 1.4")), &own(Some("pause 1.4"), None), always), None);
        // Frozen by a pause the state has not reached: nothing is opened
        // and nothing is frozen anew. Once it reached it, both are.
        for want in [Stand::Open, frozen("pause 1.9"), frozen("pause 2.1")] {
            assert_eq!(instruction(&by(&want), &own(Some("pause 1.4"), None), never), None);
            assert_eq!(instruction(&by(&want), &own(Some("pause 1.4"), None), at(1, 5)), None, "another place");
            assert_eq!(instruction(&by(&want), &own(Some("pause 1.4"), None), at(1, 4)), Some(want.clone()));
        }
        // An epoch that was voided or ended, a machine that was removed:
        // the ledger keeps what the pause froze it with.
        for want in [frozen(VOIDED), frozen(REMOVED), frozen(ENDED)] {
            assert_eq!(instruction(&by(&want), &own(Some("pause 1.4"), None), always), None);
        }
        // Frozen for good, or under a label that is none of the swarm's:
        // it stays so, whatever the state says.
        for under in [VOIDED, REMOVED, ENDED, "by hand"] {
            for want in [Stand::Open, frozen("pause 1.4"), frozen(VOIDED), frozen(ENDED)] {
                assert_eq!(instruction(&by(&want), &own(Some(under), None), always), None, "{under} {want:?}");
            }
        }
        // The seal is asked of it however it is frozen.
        for under in [None, Some("pause 1.4"), Some(VOIDED), Some("by hand")] {
            assert_eq!(instruction(&by(&sealed(&[head(1, 2)])), &own(under, None), never), Some(sealed(&[head(1, 2)])));
        }
        // A seal that was asked for is given up for no other stand, and is
        // asked again only as another seal.
        let asked = [head(1, 2)];
        for want in [Stand::Open, frozen("pause 1.4"), frozen(VOIDED), sealed(&asked)] {
            assert_eq!(instruction(&by(&want), &own(Some("pause 1.4"), Some(&asked)), always), None, "{want:?}");
        }
        assert_eq!(instruction(&by(&sealed(&[head(1, 3)])), &own(Some("pause 1.4"), Some(&asked)), never), Some(sealed(&[head(1, 3)])));
    }

    /// On a state that a later claim may still undo, nothing is done that
    /// a database cannot take back: no ledger is opened, sealed, frozen
    /// for good or frozen anew. A pause the state names freezes an open
    /// ledger, and an operator's void is done at once.
    #[test]
    fn nothing_a_database_cannot_take_back_is_done_on_a_state_that_may_be_undone() {
        let sealed = Stand::Sealed { heads: vec![head(1, 2)], statement: LedgerStatement::default() };
        let frozen = |label: &str| Stand::Frozen(label.to_string());
        let own = |label: Option<&str>| Own { frozen: label.map(str::to_string), ..Own::default() };
        let not_final = |stand: &Stand, paused: Option<(u64, u64)>| ByState { stand: stand.clone(), paused, is_final: false };
        let always = |_: u64, _: u64| true;
        // The state says the epoch ended, runs, or that this machine is
        // removed; the pause in effect by it is the first term's fourth
        // entry, or none.
        for stand in [sealed.clone(), Stand::Open, frozen(REMOVED), frozen(ENDED), frozen("pause 1.4")] {
            // With no pause in effect by it, nothing is done.
            for under in [None, Some("pause 1.4"), Some("pause 1.2")] {
                assert_eq!(instruction(&not_final(&stand, None), &own(under), always), None, "{stand:?} {under:?}");
            }
            // With one, an open ledger is frozen under it; a ledger that
            // an earlier pause froze keeps what it froze with.
            assert_eq!(instruction(&not_final(&stand, Some((1, 4))), &own(None), always), Some(frozen("pause 1.4")), "{stand:?}");
            assert_eq!(instruction(&not_final(&stand, Some((1, 4))), &own(Some("pause 1.4")), always), None);
            assert_eq!(instruction(&not_final(&stand, Some((1, 4))), &own(Some("pause 1.2")), always), None, "{stand:?}: not frozen anew");
        }
        // The same states, final: each is done.
        let is_final = |stand: &Stand| ByState { stand: stand.clone(), paused: Some((1, 4)), is_final: true };
        assert_eq!(instruction(&is_final(&sealed), &own(Some("pause 1.4")), always), Some(sealed.clone()));
        assert_eq!(instruction(&is_final(&Stand::Open), &own(Some("pause 1.2")), always), Some(Stand::Open));
        assert_eq!(instruction(&is_final(&frozen(REMOVED)), &own(None), always), Some(frozen(REMOVED)));
        assert_eq!(instruction(&is_final(&frozen("pause 1.4")), &own(Some("pause 1.2")), always), Some(frozen("pause 1.4")));
        // An operator's void waits for no claim.
        assert_eq!(instruction(&not_final(&frozen(VOIDED), None), &own(None), always), Some(frozen(VOIDED)));
        assert_eq!(instruction(&not_final(&frozen(VOIDED), Some((1, 4))), &own(None), always), Some(frozen(VOIDED)));
        assert_eq!(instruction(&not_final(&frozen(VOIDED), None), &own(Some("pause 1.2")), always), None, "it keeps what the pause froze it with");
    }

    #[test]
    fn a_declare_names_the_ledgers_end_only_when_it_says_so() {
        let heads = [head(2, 3), head(1, 5)];
        let with = declare_with(Outcome::Satisfied, "done", &heads);
        assert_eq!(heads_of(&with), Some(heads.to_vec()));
        assert_eq!(heads_of(&Declare { ledger_sealed: false, ..with.clone() }), None);
        assert_eq!(heads_of(&Declare { outcome: Outcome::Broken as i32, note: String::new(), ledger: Vec::new(), ledger_sealed: true }), Some(Vec::new()), "a ledger that holds nothing ends at nothing");
        let mut short = with.clone();
        short.ledger[0].origin.pop();
        assert_eq!(heads_of(&short), None, "a head that does not read");
        // An earlier release reads the entry as it always did.
        let earlier = crate::proto::Declare::decode(with.encode_to_vec().as_slice()).unwrap();
        assert_eq!((earlier.outcome, earlier.note.as_str()), (Outcome::Satisfied as i32, "done"));
    }
}
