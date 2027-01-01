//! The service's one loop.
//!
//! It owns the node (`embra_swarm::node`), which is the whole protocol and
//! does no I/O: this loop hands it what arrived (a tick, a datagram, a
//! link's frame, the store's word, what the brain and the operator ask)
//! and carries out what it hands back. Everything else is a task or a
//! thread that feeds this loop through one queue: the bus's sockets, each
//! link, the calls, the store, the gRPC service.
//!
//! The clock is read here and nowhere in the protocol: a monotonic one for
//! every wait, the wall clock for what is shown and for a certificate's
//! dates.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use embra_swarm::chain::{self, X509};
use embra_swarm::charter::instance_name_ok;
use embra_swarm::crypto::Entropy;
use embra_swarm::id::StartId;
use embra_swarm::lobby::{Known, LinkId, Machine, Shown};
use embra_swarm::member::BrainReport;
use embra_swarm::node::{DialTo, Do, Node, Parts, Stored, ToHand};
use embra_swarm::proto::{
    BrainDown, BrainHello, BrainState, Charter, ControlReply, ControlRequest, Delivery, Endpoint, EntryRef, Envelope, HeldLedger, LedgerAnswer, LedgerAsk, LedgerPeer, LedgerRecord,
    LedgerStatus, LedgerStream, PeerEndpoints, Pending, Phase, ReadReply, ReadRequest, SealedCharter, SendReply, SendRequest, Snapshot, ThisMachine, Waiting, WatchEvent, brain_down,
    brain_up, control_request::Control, invite_whom, ledger_ask, link_frame, watch_event,
};
use embra_swarm::time::{AWAY_AFTER_MS, PAIRING_WINDOW_MS, TICK_MS, Time};
use prost::Message as _;
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::config::Config;
use crate::epoch_log::{EpochLog, Level};
use crate::ledger;
use crate::link::{self, LinkCmd, LinkEvent};
use crate::store::{Store, StoreError};
use crate::tls::{Leaf, Peer, Tls};
use crate::{bus, trust};

/// A member's link carries a pulse every second: one that is quiet this
/// long is dead. A candidate's waits for operators.
const MEMBER_QUIET: Duration = Duration::from_secs(20);
const CALL_WITHIN: Duration = Duration::from_secs(4);
const HANDSHAKE_WITHIN: Duration = Duration::from_secs(10);
/// How many connections are in their handshake at once at most, how many of
/// one address, and how many of those places are kept for the machines this
/// one has to do with (`Node::addresses_of_ours`): anyone who reaches the
/// port holds the others by saying nothing.
const HANDSHAKES: usize = 32;
const HANDSHAKES_OF_ONE_ADDRESS: usize = 4;
const HANDSHAKES_KEPT: usize = 8;
/// How long a link to a machine that is no member lasts at most: the time
/// an invitation is open for, and a minute.
const CANDIDATE_LIFE: Duration = Duration::from_millis(PAIRING_WINDOW_MS + 60_000);
/// How many machines that are no members are linked at once by their own
/// call: four for each member an epoch can have.
const CALLERS_AT_ONCE: usize = 4 * embra_swarm::MAX_MEMBERS;
/// How many of those places are kept for the machines this one has to do
/// with: a member that hands a charter over calls so, and one that inherits
/// an invitation.
const CALLERS_KEPT: usize = embra_swarm::MAX_MEMBERS;
/// And how many of them from one address: a call, its retry, and the two
/// a machine that hands a charter over makes beside them.
pub(crate) const CALLERS_OF_ONE_ADDRESS: usize = 4;

/// Random bytes from the system.
struct SystemEntropy(SystemRandom);

impl Entropy for SystemEntropy {
    fn fill(&mut self, out: &mut [u8]) {
        // The system's source of random bytes does not fail on Linux once
        // it is seeded; a service without it makes no key.
        self.0.fill(out).unwrap_or_else(|_| panic!("the system gives no random bytes"));
    }
}

/// A TLS stream of either end.
pub type Stream = tokio_rustls::TlsStream<TcpStream>;

/// What the gRPC service asks of the loop.
pub enum Ask {
    /// The brain attached: its greeting, and where what is owed to it
    /// goes.
    Attach { id: u64, hello: BrainHello, down: mpsc::Sender<BrainDown> },
    Brain { id: u64, up: brain_up::Up },
    BrainGone { id: u64 },
    Send { request: SendRequest, reply: oneshot::Sender<SendReply> },
    Control { request: ControlRequest, reply: oneshot::Sender<ControlReply> },
    Read { request: ReadRequest, reply: oneshot::Sender<ReadReply> },
    Status { reply: oneshot::Sender<Snapshot> },
    /// The epoch's ledger: a record written, records read, where it stands.
    Ledger { ask: LedgerAsk, reply: oneshot::Sender<LedgerAnswer> },
    /// Why the store writes nothing now, when it does not.
    Store { reply: oneshot::Sender<Option<String>> },
    Watch { reply: oneshot::Sender<(Snapshot, broadcast::Receiver<WatchEvent>)> },
}

/// What arrives at the loop.
pub enum Input {
    Datagram(Endpoint, Vec<u8>),
    /// A link is up: TLS said who is at the other end. `dialled` is the
    /// call it answers, when this machine made it.
    LinkUp { stream: Box<Stream>, peer: Peer, from: Endpoint, dialled: Option<DialTo> },
    /// A call came to nothing; the first place where the connection was
    /// made and the handshake failed, when one was, and whether a
    /// handshake failed on the other end's certificate's dates.
    DialFailed(DialTo, Option<Endpoint>, bool),
    Persisted { author: usize, seq: u64 },
    /// The store could not write, and why: an entry waits, and its author's
    /// later ones behind it.
    StoreFailed(String),
    /// The store writes again: what waited is written.
    StoreWrites,
    /// The sealed charter of the epoch that began is on the disk.
    Sealed,
    /// An entry that was handed over just now is not on the disk, and why.
    Waits { author: usize, seq: u64, why: String },
    /// This start's certificate, and when it ends.
    Leaf(Arc<Leaf>, Option<i64>),
    /// What the ledger's keeper says of the databases.
    Ledger(ledger::Said),
    Ask(Ask),
}

enum StoreCmd {
    Append { author: usize, seq: u64, envelope: Envelope },
    Seal(SealedCharter),
    SealAgain { sealed: SealedCharter, from: u32 },
    Whole,
    Keep(Option<Pending>),
    Acked(EntryRef),
    Reach(Vec<PeerEndpoints>),
    Settled { term: u64, mark: u64 },
    End(Box<embra_swarm::proto::LedgerStatement>),
    Close,
}

struct Up {
    cmds: mpsc::Sender<LinkCmd>,
    /// The member at the other end, for a member's link, and whether this
    /// machine made the call.
    member: Option<usize>,
    mine: bool,
    /// The address a machine that is no member called from.
    caller: Option<Vec<u8>>,
}

struct Brain {
    id: u64,
    down: mpsc::Sender<BrainDown>,
    /// The deliveries this brain was handed on this stream and has not
    /// acknowledged: each is handed once.
    handed: Handed,
    /// How many wait here, as this brain was told last.
    told_left: Left,
    /// Deliveries wait for room in the queue: they are handed, in their
    /// order, as the brain takes what is before them.
    waits: bool,
}

/// How many places of a brain's queue are kept for what is no delivery: a
/// snapshot, a change, a word of the epoch's.
const BRAIN_QUEUE_RESERVE: usize = 128;

/// How much a brain holds of what it was handed and did not acknowledge, of
/// the messages a swarm turn is started for and of the others each: so many
/// of them, and so many bytes. The rest stays with this service, on its disk,
/// until some are taken. What another member sends, and how much of it, is
/// that member's; the brain that would hold all of it runs the instance's
/// conversation. The two are counted apart: a member's turn takes a few of
/// the others beside its work, and work that waited behind them would never
/// be handed over.
const HANDED_OF_EACH: usize = 256;
const HANDED_BYTES_OF_EACH: usize = 16 << 20;

/// What a brain was handed and did not acknowledge, by its entry.
type Handed = HashSet<(u32, u64)>;

/// How many messages wait here that a brain was not handed: ones no swarm
/// turn is started for, and the others.
type Left = [u32; 2];

/// Hands a brain the deliveries of `owed` it was not handed yet, in their
/// order, while its queue has room beside [`BRAIN_QUEUE_RESERVE`]: whether
/// some wait for room, or an error when its stream is gone. A brain that
/// attached was handed all it was owed at once, into a queue of 1024
/// places, and one that was owed more was taken for a brain that does not
/// read: it was let go, attached again and was let go again, for good (the
/// second look at the swarm, 2026-12-17). A delivery is one message of the
/// work its intelligence has not taken: an instance whose swarm turns were
/// held, or whose provider did not answer, for hours of a busy epoch is
/// owed that many. Of each of the two sorts (`owed` says which a delivery
/// is) a brain holds [`HANDED_OF_EACH`] and [`HANDED_BYTES_OF_EACH`] at most
/// that it did not acknowledge, and one at the least.
fn hand_owed<F: FnOnce() -> Delivery>(down: &mpsc::Sender<BrainDown>, handed: &mut Handed, owed: impl IntoIterator<Item = ToHand<F>>) -> Result<Left, ()> {
    if down.is_closed() {
        return Err(());
    }
    // What the brain holds is counted by the sort it is of now: what a
    // leader held as work is no work of a member's once the lead passed.
    let (here, there): (Vec<_>, Vec<_>) = owed.into_iter().partition(|one| handed.contains(&one.at));
    let (mut held, mut left) = ([(0usize, 0usize); 2], [0u32; 2]);
    for one in &here {
        let of = &mut held[usize::from(one.starts)];
        *of = (of.0 + 1, of.1 + one.size);
    }
    for one in &there {
        left[usize::from(one.starts)] += 1;
    }
    // A sort whose next delivery waits is handed no later one before it.
    let mut waits = [false; 2];
    for ToHand { at, starts, size, delivery } in there {
        let sort = usize::from(starts);
        let (count, bytes) = held[sort];
        waits[sort] |= count >= HANDED_OF_EACH || (count > 0 && bytes + size > HANDED_BYTES_OF_EACH);
        if waits[sort] {
            continue;
        }
        if down.capacity() <= BRAIN_QUEUE_RESERVE {
            break;
        }
        match down.try_send(BrainDown { down: Some(brain_down::Down::Delivery(delivery())) }) {
            Ok(()) => {
                handed.insert(at);
                held[sort] = (count + 1, bytes + size);
                left[sort] -= 1;
            }
            Err(mpsc::error::TrySendError::Full(_)) => break,
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(()),
        }
    }
    Ok(left)
}

/// How many changes a watcher may be behind before it is sent the state anew.
const WATCH_HOLDS: usize = 1024;

/// Where this start's certificate comes from.
pub enum LeafFrom {
    Trustd(trust::Link),
    /// One that is there already: a test's.
    #[cfg_attr(not(test), expect(dead_code, reason = "the tests hand the service a certificate they minted"))]
    Given(Arc<Leaf>),
}

fn wall_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

/// The place a connection came from. The links' socket takes both
/// families, and an IPv4 caller arrives there as `::ffff:a.b.c.d`: it is
/// the IPv4 place, so that one machine is one place whichever way it
/// called.
pub(crate) fn endpoint_of(from: SocketAddr) -> Endpoint {
    match from {
        SocketAddr::V4(v4) => Endpoint { ip: v4.ip().octets().to_vec(), scope: 0, port: u32::from(v4.port()) },
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => Endpoint { ip: v4.octets().to_vec(), scope: 0, port: u32::from(v6.port()) },
            None => Endpoint { ip: v6.ip().octets().to_vec(), scope: v6.scope_id(), port: u32::from(v6.port()) },
        },
    }
}

/// The addresses a place is called at, in their order, each with the place
/// as it is reached there. A link-local place holds only with a card of
/// this machine: it is called on the card it was reached through last (its
/// scope) first, then on every other card the bus is on over IPv6, and is
/// said with the card it was reached through. Any other place is called as
/// it is.
fn candidates(place: &Endpoint, cards: &[u32]) -> Vec<(SocketAddr, Endpoint)> {
    match address_of(place) {
        Some(SocketAddr::V6(v6)) if v6.ip().is_unicast_link_local() => {
            let first = (place.scope != 0).then_some(place.scope);
            first
                .into_iter()
                .chain(cards.iter().copied().filter(|card| *card != place.scope))
                .map(|card| (SocketAddr::V6(SocketAddrV6::new(*v6.ip(), v6.port(), 0, card)), Endpoint { scope: card, ..place.clone() }))
                .collect()
        }
        Some(address) => vec![(address, place.clone())],
        None => Vec::new(),
    }
}

/// Whether a link is taken on the address a connection arrived at: on any
/// IPv4 address, and over IPv6 on the link's own address alone, its
/// link-local one. Another IPv6 address of this machine is one a network
/// that hands such addresses out reaches from beyond the link: a
/// connection there is closed at once. A socket bound to one address by
/// its flag takes what arrives there.
fn taken_at(local: SocketAddr, bind: IpAddr) -> bool {
    match local {
        SocketAddr::V4(_) => true,
        SocketAddr::V6(v6) => !bind.is_unspecified() || v6.ip().to_ipv4_mapped().is_some() || v6.ip().is_unicast_link_local(),
    }
}

fn address_of(reach: &Endpoint) -> Option<SocketAddr> {
    let port = u16::try_from(reach.port).ok().filter(|port| *port != 0)?;
    match reach.ip.len() {
        4 => Some(SocketAddr::from((Ipv4Addr::new(reach.ip[0], reach.ip[1], reach.ip[2], reach.ip[3]), port))),
        16 => {
            let octets: [u8; 16] = reach.ip.as_slice().try_into().ok()?;
            Some(SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(octets), port, 0, reach.scope)))
        }
        _ => None,
    }
}

/// Starts the store's thread. `written` is sent once the thread has
/// written every command it was handed and can be handed no more: every
/// sender is gone, which the driver's end makes so. The service's end waits
/// for it (`main::wind_down`), so that a write handed over before a stop is
/// on the disk when the service ends.
fn spawn_store(store: Store, cmds: std::sync::mpsc::Receiver<StoreCmd>, inputs: mpsc::Sender<Input>, written: oneshot::Sender<()>) -> std::io::Result<()> {
    std::thread::Builder::new().name("swarm-store".to_string()).spawn(move || {
        store_thread(store, cmds, inputs, STORE_TRIES_AGAIN);
        let _ = written.send(());
    })?;
    Ok(())
}

/// How long after an entry could not be written the store tries it again
/// when no other command comes.
const STORE_TRIES_AGAIN: Duration = Duration::from_secs(1);
/// What the store says while DATA is under its reserve
/// ([`crate::store::FREE_RESERVE`]).
const DATA_IS_FULL: &str = "DATA has less than 256 MiB free, and no entry is stored until it has more";

/// The store's thread: every write is synced before its answer, and
/// nothing of that waits on the loop.
///
/// The entries are written in the order they were handed over, and an
/// entry that cannot be written (DATA under its reserve, a write that
/// failed) holds every entry after it: it is tried again when the next
/// command comes and every `again` meanwhile. Skipped, it left a hole: the
/// author's next entry was written in its place, the service said it held
/// both, and every later start read the log only as far as the hole. What
/// waits is the epoch's, and ends with it.
///
/// Every other write is tried again in the same way ([`Unwritten`]): the
/// node hands it over once and takes it for kept, and how an epoch ended
/// is said by nobody a second time.
///
/// Of every entry it says once what became of it at first: that it is on
/// the disk, or why it waits. Whoever wrote it is answered then.
fn store_thread(mut store: Store, cmds: std::sync::mpsc::Receiver<StoreCmd>, inputs: mpsc::Sender<Input>, again: Duration) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut unwritten = Unwritten::default();
    loop {
        let mut entry = None;
        let mut take = |cmd: StoreCmd, unwritten: &mut Unwritten| {
            if let StoreCmd::Append { author, seq, .. } = &cmd {
                entry = Some((*author, *seq));
            }
            unwritten.take(cmd);
        };
        if unwritten.is_empty() {
            let Ok(cmd) = cmds.recv() else { return };
            take(cmd, &mut unwritten);
        } else {
            match cmds.recv_timeout(again) {
                Ok(cmd) => take(cmd, &mut unwritten),
                Err(RecvTimeoutError::Timeout) => {}
                // The service ends: what waits is tried once more and not
                // waited for. No entry of it was ever said to be held.
                Err(RecvTimeoutError::Disconnected) => {
                    unwritten.write(&mut store, &inputs, true);
                    return;
                }
            }
        }
        unwritten.write(&mut store, &inputs, false);
        let is_it = |waits: &Waits| matches!(waits, Waits::Entry { author, seq, .. } if Some((*author, *seq)) == entry);
        if let Some((author, seq)) = entry
            && unwritten.entries.iter().any(is_it)
        {
            let _ = inputs.blocking_send(Input::Waits { author, seq, why: unwritten.said.clone().unwrap_or_default() });
        }
    }
}

/// How long whoever had an entry written waits for the store's word of it:
/// less than the brain waits for its answer (`swarm/link.rs`).
const STORE_ANSWERS_WITHIN: Duration = if cfg!(test) { Duration::from_millis(500) } else { Duration::from_secs(10) };
const STORE_IS_SLOW: &str = "the disk has not taken it yet, and is slow";

/// Who waits to hear what became of an entry it had written: the answer is
/// not "sent" for one that is on no disk.
enum Asker {
    Sent(oneshot::Sender<SendReply>, EntryRef),
    /// The operator's sentence, and the entry it is of, when it names one.
    Did(oneshot::Sender<ControlReply>, String, Option<EntryRef>),
}

impl Asker {
    fn answer(self, waits: String) {
        match self {
            Asker::Sent(reply, at) => drop(reply.send(SendReply { at: Some(at), refused: String::new(), waits })),
            Asker::Did(reply, message, at) => drop(reply.send(ControlReply { ok: true, message, at, waits })),
        }
    }
}

/// What the store was handed and is not on the disk yet.
#[derive(Default)]
struct Unwritten {
    /// The writes that are no entries, in their order. Of a file that is
    /// written whole the last is kept alone.
    files: std::collections::VecDeque<StoreCmd>,
    /// The entries, and between them which of the others' the brain took: an
    /// answer that waits is not on the disk, and the work it answers is not
    /// done before it is.
    entries: std::collections::VecDeque<Waits>,
    /// Why something waits, as it was last said.
    said: Option<String>,
}

/// What waits in the order it was handed over.
enum Waits {
    Entry { author: usize, seq: u64, envelope: Envelope },
    Acked(EntryRef),
}

impl StoreCmd {
    /// Whether this is where an epoch's files begin or end: what waits of
    /// the one before it has no place any more, and nothing of this one is
    /// written before it.
    fn is_an_epochs_edge(&self) -> bool {
        matches!(self, StoreCmd::Seal(_) | StoreCmd::SealAgain { .. } | StoreCmd::Close)
    }

    fn run(&self, store: &mut Store) -> Result<(), StoreError> {
        match self {
            StoreCmd::Append { author, seq, envelope } => store.append(*author, *seq, envelope),
            StoreCmd::Seal(sealed) => store.seal(sealed),
            StoreCmd::SealAgain { sealed, from } => store.seal_again(sealed, *from),
            StoreCmd::Whole => store.whole(),
            StoreCmd::Keep(pending) => store.keep(pending.as_ref()),
            StoreCmd::Acked(at) => store.acked(*at),
            StoreCmd::Reach(reach) => store.reach(reach),
            StoreCmd::Settled { term, mark } => store.settled(*term, *mark),
            StoreCmd::End(statement) => store.end(statement),
            StoreCmd::Close => store.close(),
        }
    }
}

impl Unwritten {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.entries.is_empty()
    }

    fn take(&mut self, cmd: StoreCmd) {
        if cmd.is_an_epochs_edge() {
            self.entries.clear();
            // What is kept of an epoch that is being formed is no epoch's.
            self.files.retain(|file| matches!(file, StoreCmd::Keep(_)));
        }
        match cmd {
            StoreCmd::Append { author, seq, envelope } => self.entries.push_back(Waits::Entry { author, seq, envelope }),
            StoreCmd::Acked(at) => self.entries.push_back(Waits::Acked(at)),
            _ => {
                let kind = std::mem::discriminant(&cmd);
                self.files.retain(|file| std::mem::discriminant(file) != kind);
                self.files.push_back(cmd);
            }
        }
    }

    /// Writes what waits, as far as it can be written, and says each entry
    /// that is on the disk. The first entry that cannot be written stays at
    /// the front with every entry behind it. Why something waits is said
    /// once; `StoreWrites` follows when nothing waits any more. At the
    /// service's end (`last`) what waits for the reserve alone is written
    /// into it: it would be lost.
    fn write(&mut self, store: &mut Store, inputs: &mpsc::Sender<Input>, last: bool) {
        let mut fault = None;
        let mut edge_waits = false;
        for cmd in std::mem::take(&mut self.files) {
            if edge_waits {
                self.files.push_back(cmd);
                continue;
            }
            match cmd.run(store) {
                Ok(()) if matches!(cmd, StoreCmd::Seal(_)) => {
                    let _ = inputs.blocking_send(Input::Sealed);
                }
                Ok(()) => {}
                Err(StoreError::Io(e)) => {
                    fault.get_or_insert(StoreError::Io(e).to_string());
                    edge_waits = cmd.is_an_epochs_edge();
                    self.files.push_back(cmd);
                }
                // No later try changes this one.
                Err(e) => self.say(e.to_string(), inputs),
            }
        }
        while let Some(first) = self.entries.front().filter(|_| !edge_waits) {
            let refused = match first {
                Waits::Entry { .. } if !last && !store.has_room() => Some(DATA_IS_FULL.to_string()),
                Waits::Entry { author, seq, envelope } => store.append(*author, *seq, envelope).err().map(|e| e.to_string()),
                Waits::Acked(at) => store.acked(*at).err().map(|e| e.to_string()),
            };
            if let Some(why) = refused {
                fault = Some(why);
                break;
            }
            if let Waits::Entry { author, seq, .. } = first {
                let _ = inputs.blocking_send(Input::Persisted { author: *author, seq: *seq });
            }
            self.entries.pop_front();
        }
        match fault {
            Some(why) => self.say(why, inputs),
            None if self.is_empty() && self.said.take().is_some() => {
                let _ = inputs.blocking_send(Input::StoreWrites);
            }
            None => {}
        }
    }

    fn say(&mut self, why: String, inputs: &mpsc::Sender<Input>) {
        if self.said.as_deref() != Some(why.as_str()) {
            let _ = inputs.blocking_send(Input::StoreFailed(why.clone()));
            self.said = Some(why);
        }
    }
}

struct Driver {
    config: Config,
    started: Instant,
    inputs: mpsc::Sender<Input>,
    link_events: mpsc::Sender<LinkEvent>,
    store: std::sync::mpsc::Sender<StoreCmd>,
    stored: Option<Stored>,
    listener: Option<TcpListener>,
    leaf: Option<Arc<Leaf>>,
    /// This start's certificate as each tick looks at it.
    leaf_watch: LeafWatch,
    tls: Option<Arc<Tls>>,
    hello: Option<BrainHello>,
    node: Option<Node>,
    links: HashMap<LinkId, Up>,
    /// The addresses of the machines this one has to do with, as the last
    /// tick found them: the port's listener goes by them.
    ours: Arc<std::sync::RwLock<BTreeSet<Vec<u8>>>>,
    next_link: LinkId,
    calling: HashSet<(bool, u64)>,
    bus: mpsc::Sender<Vec<u8>>,
    /// The cards the bus is on over IPv6, by index.
    bus_v6: watch::Receiver<Vec<u32>>,
    watch: broadcast::Sender<WatchEvent>,
    brain: Option<Brain>,
    brain_report: BrainReport,
    brain_gone: Option<Instant>,
    /// Why the store writes nothing now, when it does not: the service's
    /// health says it, and the node tells its watchers.
    store_fault: Option<String>,
    /// The entries the store was handed since the last ask began.
    handed: Vec<EntryRef>,
    /// Whoever had an entry written that the store has not spoken of yet,
    /// and since when.
    askers: Vec<(EntryRef, Instant, Asker)>,
    random: SystemRandom,
    /// What the log said of the epoch so far.
    epoch_log: EpochLog,
    /// The ledger's keeper, where a ledger database runs beside this
    /// service, and what it was last told of the epoch: its id, its
    /// members and where they are reached.
    ledger: Option<mpsc::UnboundedSender<ledger::Cmd>>,
    /// `None` until the keeper was told once: also that this machine
    /// holds no epoch.
    #[expect(clippy::type_complexity, reason = "the epoch's id, its members and their places, as they were last told")]
    ledger_told: Option<Option<(Vec<u8>, u32, Vec<Vec<Endpoint>>)>>,
    ledger_looked: Instant,
    /// Entries of this machine's own log that the ledger records once they
    /// are settled ([`Driver::mirror_what_is_settled`]).
    unsettled: Vec<ledger::Mirrored>,
    /// How far this machine's own log was read back, and not written in
    /// this service's life.
    read_back_to: u64,
    /// None where no epoch that began is on its way to the disk.
    behind_the_seal: Option<BehindTheSeal>,
    /// Why sealed ledgers' statements were refused: each reason is said once.
    ledger_refused: Vec<String>,
    /// Non-blocking `STRATUM_COLLECTIVE` delta streamer to `embra-qnmd` (`127.0.0.1:50004`).
    qnm: Option<crate::qnm::QnmSender>,
}

/// What waits until the epoch that began is on this machine's own disk. It is
/// there before another machine is handed the sealed charter: with the power
/// gone between the two every member was in the epoch, and the machine that had
/// begun it in none. So until its seal is written a sealed charter waits, and
/// whatever goes to the same link behind it.
///
/// So does a call to a member that is to be handed it. The node makes one
/// every few seconds, and each that was answered was one more copy of the
/// charter here, for as long as the disk took no write.
#[derive(Default)]
struct BehindTheSeal(Vec<Do>);

impl BehindTheSeal {
    fn link_of(done: &Do) -> Option<u64> {
        match done {
            Do::LinkSend { link, .. } | Do::LinkClose { link, .. } => Some(*link),
            _ => None,
        }
    }

    /// `done` where it may be done at once; kept here where it waits.
    fn lets_through(&mut self, done: Do) -> Option<Do> {
        let waits = match &done {
            Do::LinkSend { frame, .. } => matches!(frame.frame, Some(link_frame::Frame::SealedCharter(_))),
            Do::Dial { to, .. } => matches!(to, DialTo::Candidate(_)),
            _ => false,
        };
        if waits || Self::link_of(&done).is_some_and(|to| self.0.iter().any(|held| Self::link_of(held) == Some(to))) {
            self.0.push(done);
            return None;
        }
        Some(done)
    }

    fn link_is_down(&mut self, link: u64) {
        self.0.retain(|held| Self::link_of(held) != Some(link));
    }
}

/// How often the ledger's keeper is told the epoch anew when it changed.
const LEDGER_TOLD_EVERY: Duration = Duration::from_secs(1);

/// Whether one more machine that is no member is linked by its own call
/// from `caller`, beside the `callers` that are: fewer than
/// [`CALLERS_AT_ONCE`] in all, the last [`CALLERS_KEPT`] for a machine this
/// one has to do with (`ours`), and fewer than [`CALLERS_OF_ONE_ADDRESS`]
/// from that address.
fn room_for_a_caller<'a>(callers: impl Iterator<Item = &'a [u8]>, caller: &[u8], ours: bool) -> bool {
    let (all, here) = callers.fold((0, 0), |(all, here), other| (all + 1, here + usize::from(other == caller)));
    all < CALLERS_AT_ONCE - if ours { 0 } else { CALLERS_KEPT } && here < CALLERS_OF_ONE_ADDRESS
}

/// Whether one more connection is taken into its handshake while `free` of
/// the [`HANDSHAKES`] places are, and `here` of its address are in theirs:
/// the last [`HANDSHAKES_KEPT`] are for a machine this one has to do with.
fn room_for_a_handshake(free: usize, here: usize, ours: bool) -> bool {
    here < HANDSHAKES_OF_ONE_ADDRESS && free > if ours { 0 } else { HANDSHAKES_KEPT }
}

/// The connections that are in their handshake, by address.
type Shaking = Arc<std::sync::Mutex<HashMap<Vec<u8>, usize>>>;

/// One of them: it is counted until this goes.
struct Shakes {
    of: Shaking,
    ip: Vec<u8>,
}

impl Shakes {
    fn hands(of: &Shaking, ip: Vec<u8>) -> Self {
        if let Ok(mut held) = of.lock() {
            *held.entry(ip.clone()).or_default() += 1;
        }
        Self { of: of.clone(), ip }
    }
}

impl Drop for Shakes {
    fn drop(&mut self) {
        if let Ok(mut held) = self.of.lock()
            && let Some(count) = held.get_mut(&self.ip)
        {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.ip);
            }
        }
    }
}

fn call_key(to: DialTo) -> (bool, u64) {
    match to {
        DialTo::Member(member) => (true, member as u64),
        DialTo::Candidate(token) => (false, token),
    }
}

const IDLE: BrainReport = BrainReport { state: BrainState::Idle, paused: false, turns_this_hour: 0, forming_since_ms: 0 };

impl Driver {
    fn now(&self) -> Time {
        Time(self.started.elapsed().as_millis() as u64)
    }

    /// The node is made once this start has its certificate and the
    /// instance is known: by the brain's greeting, or by the charter of
    /// the epoch the store holds, so that a member is back in its epoch
    /// before its brain is.
    fn make_the_node_when_it_can_be(&mut self) {
        if self.node.is_some() {
            return;
        }
        let (Some(leaf), Some(stored)) = (&self.leaf, &self.stored) else { return };
        let mine = chain::key_fp(leaf.ca_certificate()).ok();
        let of_the_charter = stored.sealed.as_ref().and_then(|sealed| Charter::decode(sealed.charter.as_slice()).ok()).and_then(|charter| {
            charter.members.into_iter().find(|machine| mine.is_some_and(|fp| machine.ca_key_sha256 == fp.0))
        });
        let release = self.hello.as_ref().map(|hello| hello.release.clone()).filter(|release| !release.is_empty()).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        let (instance, soul_sha256) = match (&self.hello, of_the_charter) {
            (_, Some(machine)) => (machine.instance, machine.soul_sha256),
            (Some(hello), None) => (hello.instance.clone(), hello.soul_sha256.clone()),
            (None, None) => return,
        };
        if !instance_name_ok(&instance) || soul_sha256.len() != 32 {
            tracing::warn!(%instance, "the brain names this instance in a way the swarm cannot: a letter or a digit, then letters, digits, _ or -, 32 bytes at most, and its soul's seal");
            self.hello = None;
            return;
        }
        let machine = Machine { instance, ca_certificate: leaf.ca_certificate().to_vec(), soul_sha256, release, build: self.config.build.clone(), link_port: self.config.link_port };
        let mut start = [0u8; 8];
        let mut seed = [0u8; 32];
        if self.random.fill(&mut start).is_err() || self.random.fill(&mut seed).is_err() {
            tracing::error!("the system gives no random bytes: no start of the swarm");
            return;
        }
        let keeps_a_ledger = self.ledger.is_some();
        let parts = || Parts { trust: Arc::new(X509), leaf: leaf.clone(), entropy: Box::new(|| Box::new(SystemEntropy(SystemRandom::new()))), ledger: keeps_a_ledger };
        let Some(stored) = self.stored.take() else { return };
        let had_an_epoch = stored.sealed.is_some();
        // The own log of an epoch that is being taken back is read back from
        // the members, however much of it is here.
        let held: Vec<u64> = stored.logs.iter().map(|log| if stored.taking_back.is_some() { u64::MAX } else { log.len() as u64 }).collect();
        let (now, wall) = (self.now(), wall_ms());
        // An epoch the store holds that is not this machine's any more (its
        // CA key is another one) is left where it is: the instance is in
        // none, and still holds it and the epochs put away
        // (`Node::new_or_in_none`).
        let made = Node::new_or_in_none(machine, StartId(u64::from_le_bytes(start)), seed, parts, stored, now, wall).map(|made| {
            if let Some(why) = &made.not_taken_up {
                tracing::error!(%why, had_an_epoch, "the stored epoch cannot be taken up; the instance is in no epoch");
            }
            (made.node, made.outs)
        });
        seed.fill(0);
        match made {
            Ok((mut node, outs)) => {
                node.hand_back_after(self.config.handed_back_after_ms);
                if let Some(hello) = &self.hello {
                    // Of a stored epoch the node is what its charter says,
                    // until that is put away.
                    if let Some((instance, soul)) = who_the_brain_is(hello) {
                        node.brain_is(instance, soul);
                    }
                    node.known(hello.known.iter().map(|known| Known { name: known.name.clone(), ca_certificate: known.ca_certificate.clone() }).collect());
                }
                self.read_back_to = node.member().and_then(|member| held.get(member.me()).copied()).unwrap_or(0);
                self.node = Some(node);
                // Whoever watched before there was a node holds the state of
                // a service that starts. It is sent the whole state anew.
                self.watch = broadcast::channel(WATCH_HOLDS).0;
                tracing::info!("the swarm's node is up");
                self.act(outs);
                if self.brain.is_some() {
                    let named = self.hello.as_ref().map(|hello| hello.epoch_open.clone()).unwrap_or_default();
                    self.with_node(|node, now, wall, outs| {
                        node.brain(Some(IDLE), now, wall, outs);
                        node.brain_names(&named, now, wall, outs);
                    });
                    self.greet_the_brain();
                }
            }
            Err(why) => tracing::error!(%why, "no node for the swarm"),
        }
    }

    fn store_says(&mut self, fault: Option<String>) {
        self.store_fault = fault.clone();
        self.with_node(|node, now, wall, outs| node.store_says(fault, now, wall, outs));
    }

    fn with_node<R>(&mut self, call: impl FnOnce(&mut Node, Time, u64, &mut Vec<Do>) -> R) -> Option<R> {
        let (now, wall) = (self.now(), wall_ms());
        let node = self.node.as_mut()?;
        let mut outs = Vec::new();
        let result = call(node, now, wall, &mut outs);
        self.act(outs);
        Some(result)
    }

    fn snapshot(&self) -> Snapshot {
        match &self.node {
            Some(node) => node.snapshot(self.now(), wall_ms()),
            // No certificate yet, or no brain: the service is starting.
            None => Snapshot {
                phase: Phase::Starting as i32,
                now_ms: wall_ms(),
                this: Some(ThisMachine { link_port: u32::from(self.config.link_port), release: env!("CARGO_PKG_VERSION").to_string(), build: self.config.build.clone(), ..ThisMachine::default() }),
                note: if self.leaf.is_none() { "waiting for its certificate" } else { "waiting for the brain" }.to_string(),
                ..Snapshot::default()
            },
        }
    }

    fn hand_the_brain(&mut self, down: brain_down::Down) {
        if let Some(brain) = &self.brain
            && brain.down.try_send(BrainDown { down: Some(down) }).is_err()
        {
            // A brain that does not read is away: what is owed is handed
            // over again when it attaches.
            self.brain = None;
            self.brain_gone = Some(Instant::now());
        }
    }

    /// What a brain that attached is told first: the whole state, and what
    /// it was handed and did not acknowledge, as far as its queue has room
    /// ([`hand_owed`]); the rest follows as it takes them.
    fn greet_the_brain(&mut self) {
        let snapshot = self.snapshot();
        self.hand_the_brain(brain_down::Down::Snapshot(snapshot));
        // With a snapshot the brain counts anew.
        if let Some(brain) = &mut self.brain {
            brain.told_left = [0; 2];
        }
        self.hand_what_is_owed();
    }

    /// Hands the brain what it is owed and was not handed yet.
    fn hand_what_is_owed(&mut self) {
        let (Some(node), Some(brain)) = (&self.node, &mut self.brain) else { return };
        match hand_owed(&brain.down, &mut brain.handed, node.owed()) {
            // It is told of what it was not handed: with a full lot of it at
            // hand it would hear nothing of what came after.
            Ok(left) => {
                let told = left == brain.told_left || brain.down.try_send(BrainDown { down: Some(brain_down::Down::Waiting(Waiting { others: left[0], work: left[1] })) }).is_ok();
                if told {
                    brain.told_left = left;
                }
                brain.waits = !told || left != [0; 2];
            }
            Err(()) => {
                self.brain = None;
                self.brain_gone = Some(Instant::now());
            }
        }
    }
    /// An epoch begins here, or was put away: what the brain was handed is
    /// of the one before, and so is what was said of it. A message is known
    /// by its author and its place in that member's log, and the next
    /// epoch's logs begin anew: one at such a place was taken for one the
    /// brain had, and was never handed over.
    fn another_epoch(&mut self) {
        self.ledger_refused.clear();
        self.unsettled.clear();
        self.read_back_to = 0;
        if let Some(brain) = &mut self.brain {
            brain.handed.clear();
            brain.told_left = [0; 2];
            brain.waits = false;
        }
    }

    /// Carries out what the node asked for.
    fn act(&mut self, outs: Vec<Do>) {
        if outs.iter().any(|done| matches!(done, Do::Seal(_))) {
            self.behind_the_seal.get_or_insert_default();
        }
        for done in outs {
            let done = match &mut self.behind_the_seal {
                Some(seal) => seal.lets_through(done),
                None => Some(done),
            };
            let Some(done) = done else { continue };
            match done {
                Do::Datagram(bytes) => {
                    let _ = self.bus.try_send(bytes);
                }
                Do::Dial { to, reach } => self.call(to, reach),
                Do::LinkSend { link, frame } => {
                    // A link whose other end does not read is closed: the loop waits for none.
                    if self.links.get(&link).is_some_and(|up| up.cmds.try_send(LinkCmd::Send(frame)).is_err()) {
                        self.links.remove(&link);
                    }
                }
                Do::LinkClose { link, reason } => {
                    if let Some(up) = self.links.get(&link) {
                        tracing::debug!(link, %reason, "a link is closed");
                        let _ = up.cmds.try_send(LinkCmd::Close);
                    }
                }
                Do::Persist { author, seq, envelope } => {
                    self.handed.push(EntryRef { author: author as u32, seq });
                    self.store(StoreCmd::Append { author, seq, envelope });
                }
                Do::Seal(sealed) => {
                    self.another_epoch();
                    self.store(StoreCmd::Seal(sealed));
                }
                Do::SealAgain { sealed, from } => {
                    self.another_epoch();
                    self.read_back_to = u64::MAX;
                    self.store(StoreCmd::SealAgain { sealed, from });
                }
                Do::Whole => {
                    self.read_back_to = self.node.as_ref().and_then(Node::member).map_or(0, |member| member.heads()[member.me()]);
                    self.store(StoreCmd::Whole);
                }
                Do::Keep(pending) => self.store(StoreCmd::Keep(pending)),
                Do::Acked(at) => self.store(StoreCmd::Acked(at)),
                Do::Reach(reach) => self.store(StoreCmd::Reach(reach)),
                Do::Settled { term, mark } => self.store(StoreCmd::Settled { term, mark }),
                Do::KeepEnd(statement) => self.store(StoreCmd::End(Box::new(statement))),
                Do::Closed => {
                    if let Some(qnm) = &self.qnm
                        && let Some(ep) = self
                            .node
                            .as_ref()
                            .and_then(Node::ledger_epoch)
                            .map(|e| crate::store::hex(&e.id))
                    {
                        qnm.observe_epoch_closed(&ep);
                    }
                    self.another_epoch();
                    // It never was on the disk: nobody is handed it.
                    let closes = self.behind_the_seal.take().into_iter().flat_map(|waits| waits.0).filter(|held| matches!(held, Do::LinkClose { .. })).collect();
                    self.act(closes);
                    self.store(StoreCmd::Close);
                }
                // It is among what the node says is owed.
                Do::Deliver(_) => self.hand_what_is_owed(),
                Do::Withdrawn(at) => {
                    if let Some(brain) = &mut self.brain {
                        brain.handed.remove(&(at.author, at.seq));
                    }
                    self.hand_the_brain(brain_down::Down::Withdrawn(at));
                }
                Do::Ledger(stand) => {
                    // What is settled by now was in effect before what the
                    // stand follows from: a pause behind it freezes the ledger.
                    self.mirror_what_is_settled();
                    self.tell_the_ledger(ledger::Cmd::Make(stand));
                }
                Do::Watch(event) => {
                    let event = *event;
                    self.mirror(&event);
                    if let Some(qnm) = &self.qnm {
                        let ep = self
                            .node
                            .as_ref()
                            .and_then(Node::ledger_epoch)
                            .map(|e| crate::store::hex(&e.id));
                        qnm.observe_watch(ep.as_deref(), &event);
                    }
                    if let Some(view) = self.node.as_ref().and_then(Node::member).map(|member| &member.sealed().view) {
                        self.epoch_log.know((0..view.len()).map(|member| (member as u32, view.name(member).to_string())));
                    }
                    for (level, line) in self.epoch_log.lines(&event) {
                        match level {
                            Level::Info => tracing::info!("{line}"),
                            Level::Warn => tracing::warn!("{line}"),
                        }
                    }
                    let _ = self.watch.send(event.clone());
                    self.hand_the_brain(brain_down::Down::Event(event));
                }
                Do::Trust => {
                    if let (Some(tls), Some(node)) = (&self.tls, &self.node) {
                        tls.set_members(&node.pins());
                    }
                }
            }
        }
        self.mirror_what_is_settled();
    }

    fn store(&mut self, cmd: StoreCmd) {
        if self.store.send(cmd).is_err() {
            tracing::error!("the swarm's store is gone");
        }
    }

    // ----- the epoch's ledger

    fn tell_the_ledger(&mut self, cmd: ledger::Cmd) {
        if let Some(keeper) = &self.ledger
            && keeper.send(cmd).is_err()
        {
            tracing::error!("the ledger's keeper is gone");
            self.ledger = None;
        }
    }

    /// The ledger's keeper is told the epoch this machine holds when its
    /// members or the places they are reached at changed, and that it
    /// holds none when it put its epoch away.
    fn tell_the_ledger_its_epoch(&mut self) {
        if self.ledger.is_none() || self.ledger_looked.elapsed() < LEDGER_TOLD_EVERY {
            return;
        }
        self.tell_the_ledger_its_epoch_now();
    }

    fn tell_the_ledger_its_epoch_now(&mut self) {
        self.ledger_looked = Instant::now();
        let epoch = self.node.as_ref().and_then(Node::ledger_epoch);
        let now = epoch.as_ref().map(|epoch| (epoch.id.clone(), epoch.members, epoch.machines.iter().map(|machine| machine.reach.clone()).collect::<Vec<_>>()));
        if Some(&now) != self.ledger_told.as_ref() {
            self.ledger_told = Some(now);
            self.tell_the_ledger(ledger::Cmd::Epoch(epoch.map(Box::new)));
        }
    }

    /// An entry of this machine's own log that took effect and changed the
    /// epoch (a version of the frame, a removal, a term) is a record of
    /// the ledger too, once it is settled: a leader that is cut off reads
    /// its own entry in effect, and where the lead passes meanwhile it
    /// never was.
    fn mirror(&mut self, event: &WatchEvent) {
        if self.ledger.is_none() {
            return;
        }
        let Some(watch_event::Change::Entry(row)) = &event.change else { return };
        let Some(me) = self.node.as_ref().and_then(Node::member).map(|member| member.me()) else { return };
        let mine = row.at.as_ref().is_some_and(|at| at.author as usize == me);
        if mine && !row.work && row.refused.is_empty() && [embra_swarm::frame::RATIFY, embra_swarm::frame::REMOVE, embra_swarm::frame::CLAIM].contains(&row.kind.as_str()) {
            let seq = row.at.as_ref().map_or(0, |at| at.seq);
            let entry = ledger::Mirrored { seq, read_back: seq <= self.read_back_to, kind: row.kind.clone(), term: row.term, at_ms: row.at_ms, said: String::from_utf8_lossy(&row.preview).into_owned() };
            self.unsettled.retain(|held| held.seq != entry.seq);
            self.unsettled.push(entry);
        }
    }

    /// Hands the ledger what is settled by now, in the log's order. What a
    /// majority never held stays out of it, and goes with the epoch.
    fn mirror_what_is_settled(&mut self) {
        let Some(member) = self.node.as_ref().and_then(Node::member).filter(|_| !self.unsettled.is_empty()) else { return };
        let epoch = member.sealed().view.epoch.0.to_vec();
        let (settled, waits): (Vec<_>, Vec<_>) = std::mem::take(&mut self.unsettled).into_iter().partition(|entry| member.is_settled(member.me(), entry.seq));
        self.unsettled = waits;
        if !settled.is_empty() {
            self.tell_the_ledger(ledger::Cmd::Mirror { epoch, entries: settled });
        }
    }

    fn ledger_said(&mut self, said: ledger::Said) {
        match said {
            ledger::Said::Seen(seen) => {
                if let Some(node) = &mut self.node {
                    node.ledger_seen(seen);
                }
            }
            ledger::Said::Unbound(origin) => {
                if let Some(binding) = self.node.as_ref().and_then(|node| node.ledger_binding(&origin)) {
                    self.tell_the_ledger(ledger::Cmd::Bound(binding));
                }
            }
            // A machine that was away while the epoch ended, and whose
            // members put the epoch away since: the seal says the end.
            ledger::Said::Sealed(statement) => self.ledger_sealed(statement),
            ledger::Said::Counted(counts) => {
                let _ = self.with_node(|node, now, wall, outs| node.ledger_counted(counts.records, counts.settled, counts.digest.clone(), now, wall, outs));
            }
        }
    }

    /// The node is shown what a seal of the epoch's ledger says of the
    /// end. What it refuses is said once in the log.
    fn ledger_sealed(&mut self, statement: embra_swarm::proto::LedgerStatement) {
        match self.with_node(|node, now, wall, outs| node.ledger_sealed(&statement, now, wall, outs)) {
            Some(Ok(true)) => tracing::info!("the epoch's end is taken from its sealed ledger: no log of this machine said it"),
            Some(Err(why)) if self.ledger_refused.len() < embra_swarm::MAX_MEMBERS && !self.ledger_refused.contains(&why) => {
                tracing::warn!("a sealed ledger's statement of the epoch's end is not taken: {why}");
                self.ledger_refused.push(why);
            }
            _ => {}
        }
    }

    /// What the brain asks of the ledger. A record is written where the
    /// epoch's state says the ledger is open; the database refuses it
    /// where it is not, and this says why in the epoch's words.
    fn ask_the_ledger(&mut self, ask: LedgerAsk, reply: oneshot::Sender<LedgerAnswer>) {
        let not = |why: &str| LedgerAnswer { ok: false, said: why.to_string(), ..LedgerAnswer::default() };
        let Some(keeper) = self.ledger.clone() else {
            let _ = reply.send(match ask.ask {
                Some(ledger_ask::Ask::Status(_)) => LedgerAnswer { ok: true, status: Some(LedgerStatus::default()), ..LedgerAnswer::default() },
                _ => not("this instance's swarm service keeps no ledger"),
            });
            return;
        };
        // The keeper knows the epoch this machine is in before it is asked
        // of it: an epoch that began a moment ago too.
        self.tell_the_ledger_its_epoch_now();
        let gone = "the ledger's keeper is gone";
        match ask.ask {
            Some(ledger_ask::Ask::Append(record)) => {
                let stand = self.node.as_ref().and_then(Node::member).map(|member| member.ledger_stand());
                let why_not = match stand {
                    None => Some("this instance is in no epoch"),
                    Some(embra_swarm::ledger::Stand::Open) => None,
                    Some(embra_swarm::ledger::Stand::Frozen(label)) if embra_swarm::ledger::pause_of(&label).is_some() => Some("the epoch is paused: its ledger takes no record until it is resumed"),
                    Some(embra_swarm::ledger::Stand::Frozen(_)) => Some("the epoch is over for this instance: its ledger takes no record"),
                    Some(embra_swarm::ledger::Stand::Sealed { .. }) => Some("the epoch has ended and its ledger is sealed: it takes no record"),
                };
                if let Some(why) = why_not {
                    let _ = reply.send(not(why));
                    return;
                }
                let (answer, answered) = oneshot::channel();
                let record = ledger::Record { kind: record.kind, title: record.title, body: record.body, refs: record.refs };
                if keeper.send(ledger::Cmd::Ask(ledger::Ask::Append { record, reply: answer })).is_err() {
                    let _ = reply.send(not(gone));
                    return;
                }
                tokio::spawn(async move {
                    let _ = reply.send(match answered.await {
                        Ok(Ok(found)) => LedgerAnswer { ok: true, record: Some(record_of(found)), ..LedgerAnswer::default() },
                        Ok(Err(why)) => LedgerAnswer { ok: false, said: why, ..LedgerAnswer::default() },
                        Err(_) => LedgerAnswer { ok: false, said: gone.to_string(), ..LedgerAnswer::default() },
                    });
                });
            }
            Some(ledger_ask::Ask::Query(query)) => {
                let (answer, answered) = oneshot::channel();
                let query = ledger::Query {
                    epoch: query.epoch_id,
                    kind: query.kind,
                    id: query.id,
                    with_the_services_own: query.with_the_services_own,
                    limit: u64::from(query.limit),
                    after: query.after,
                };
                if keeper.send(ledger::Cmd::Ask(ledger::Ask::Query { query, reply: answer })).is_err() {
                    let _ = reply.send(not(gone));
                    return;
                }
                tokio::spawn(async move {
                    let _ = reply.send(match answered.await {
                        Ok(Ok(page)) => LedgerAnswer { ok: true, records: page.records.into_iter().map(record_of).collect(), next: page.next, status: page.held.map(status_of), ..LedgerAnswer::default() },
                        Ok(Err(why)) => LedgerAnswer { ok: false, said: why, ..LedgerAnswer::default() },
                        Err(_) => LedgerAnswer { ok: false, said: gone.to_string(), ..LedgerAnswer::default() },
                    });
                });
            }
            Some(ledger_ask::Ask::Status(_)) => {
                let (answer, answered) = oneshot::channel();
                if keeper.send(ledger::Cmd::Ask(ledger::Ask::Status { reply: answer })).is_err() {
                    let _ = reply.send(not(gone));
                    return;
                }
                tokio::spawn(async move {
                    let _ = reply.send(match answered.await {
                        Ok(status) => LedgerAnswer { ok: true, status: Some(status_of(status)), ..LedgerAnswer::default() },
                        Err(_) => LedgerAnswer { ok: false, said: gone.to_string(), ..LedgerAnswer::default() },
                    });
                });
            }
            Some(ledger_ask::Ask::Grant(share)) | Some(ledger_ask::Ask::Fetch(share)) if share.epoch_id.len() != 16 => {
                let _ = reply.send(not("an epoch is named by its id"));
                drop(share);
            }
            Some(asked @ (ledger_ask::Ask::Grant(_) | ledger_ask::Ask::Fetch(_))) => {
                let (granted, share) = match asked {
                    ledger_ask::Ask::Grant(share) => (true, share),
                    ledger_ask::Ask::Fetch(share) => (false, share),
                    _ => return,
                };
                // The other machine is one this machine was paired with.
                let machine = match self.node.as_ref().map(|node| node.paired(&share.machine, share.at.clone())) {
                    Some(Ok(machine)) => machine,
                    Some(Err(why)) => {
                        let _ = reply.send(not(&why));
                        return;
                    }
                    None => {
                        let _ = reply.send(not("the swarm service has not started yet"));
                        return;
                    }
                };
                let (answer, answered) = oneshot::channel();
                let ask = if granted { ledger::Ask::Grant { epoch: share.epoch_id, machine, reply: answer } } else { ledger::Ask::Fetch { epoch: share.epoch_id, machine, reply: answer } };
                if keeper.send(ledger::Cmd::Ask(ask)).is_err() {
                    let _ = reply.send(not(gone));
                    return;
                }
                tokio::spawn(async move {
                    let _ = reply.send(match answered.await {
                        Ok(Ok(said)) => LedgerAnswer { ok: true, said, ..LedgerAnswer::default() },
                        Ok(Err(why)) => LedgerAnswer { ok: false, said: why, ..LedgerAnswer::default() },
                        Err(_) => LedgerAnswer { ok: false, said: gone.to_string(), ..LedgerAnswer::default() },
                    });
                });
            }
            None => {
                let _ = reply.send(not("nothing was asked of the ledger"));
            }
        }
    }

    /// Calls a machine, at each place it was reached until one answers:
    /// a link-local place on each card it may be on, until a connection is
    /// made there. The place a link came of, and the one that answered and
    /// refused, are said with the card they were reached through.
    fn call(&mut self, to: DialTo, reach: Vec<Endpoint>) {
        let Some(tls) = self.tls.clone() else { return };
        if !self.calling.insert(call_key(to)) {
            return;
        }
        let inputs = self.inputs.clone();
        let cards = self.bus_v6.borrow().clone();
        tokio::spawn(async move {
            let (mut answered, mut dates) = (None, false);
            'places: for place in reach {
                for (address, through) in candidates(&place, &cards) {
                    let Ok(Ok(tcp)) = tokio::time::timeout(CALL_WITHIN, TcpStream::connect(address)).await else { continue };
                    let _ = tcp.set_nodelay(true);
                    let now_secs = wall_ms() / 1000;
                    let made = tokio::time::timeout(HANDSHAKE_WITHIN, async {
                        match to {
                            DialTo::Member(member) => tls.connect_member(tcp, member, address.ip(), now_secs).await.map(|(stream, peer)| (Stream::from(stream), peer)),
                            DialTo::Candidate(_) => tls.connect_candidate(tcp, address.ip(), now_secs).await.map(|(stream, peer)| (Stream::from(stream), peer)),
                        }
                    });
                    match made.await {
                        Ok(Ok((stream, peer))) => {
                            let _ = inputs.send(Input::LinkUp { stream: Box::new(stream), peer, from: through, dialled: Some(to) }).await;
                            return;
                        }
                        Ok(Err(e)) => {
                            tracing::debug!(%address, error = %format!("{e:#}"), "a call was answered and no link came of it");
                            dates |= crate::tls::refused_for_dates(&e);
                            answered.get_or_insert(through);
                        }
                        Err(_) => tracing::debug!(%address, "a call's handshake took too long"),
                    }
                    // The place answered: another card reaches the same machine.
                    continue 'places;
                }
            }
            let _ = inputs.send(Input::DialFailed(to, answered, dates)).await;
        });
    }

    /// Takes calls, once this start has its certificate.
    fn take_calls(&mut self) {
        let (Some(listener), Some(tls)) = (self.listener.take(), self.tls.clone()) else { return };
        let inputs = self.inputs.clone();
        let bind = self.config.link_bind;
        let ours = self.ours.clone();
        let shaking = Shaking::default();
        tokio::spawn(async move {
            let handshakes = Arc::new(tokio::sync::Semaphore::new(HANDSHAKES));
            loop {
                let Ok((tcp, from)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                if tcp.local_addr().is_ok_and(|local| !taken_at(local, bind)) {
                    tracing::debug!(%from, "a caller on an IPv6 address that is not the link's own is closed");
                    continue;
                }
                // More callers than this at once are not waited for. No other
                // task takes a place, so one that is free now stays free.
                let ip = endpoint_of(from).ip;
                let is_ours = ours.read().is_ok_and(|ours| ours.contains(&ip));
                let here = shaking.lock().map_or(0, |held| held.get(&ip).copied().unwrap_or(0));
                if !room_for_a_handshake(handshakes.available_permits(), here, is_ours) {
                    continue;
                }
                let Ok(permit) = handshakes.clone().try_acquire_owned() else { continue };
                let shakes = Shakes::hands(&shaking, ip);
                let (tls, inputs) = (tls.clone(), inputs.clone());
                tokio::spawn(async move {
                    let _held = (permit, shakes);
                    let _ = tcp.set_nodelay(true);
                    match tokio::time::timeout(HANDSHAKE_WITHIN, tls.accept(tcp, wall_ms() / 1000)).await {
                        Ok(Ok((stream, peer))) => {
                            let _ = inputs.send(Input::LinkUp { stream: Box::new(Stream::from(stream)), peer, from: endpoint_of(from), dialled: None }).await;
                        }
                        Ok(Err(e)) => tracing::debug!(%from, error = %format!("{e:#}"), "a caller was refused"),
                        Err(_) => tracing::debug!(%from, "a caller's handshake took too long"),
                    }
                });
            }
        });
    }

    fn link_up(&mut self, stream: Stream, peer: Peer, from: Endpoint, dialled: Option<DialTo>) {
        if let Some(to) = dialled {
            self.calling.remove(&call_key(to));
        }
        let Some(node) = &self.node else { return };
        let link = self.next_link;
        self.next_link += 1;
        let (cmds, rx) = mpsc::channel(link::QUEUE);
        let member = match &peer {
            Peer::Member(member) => Some(*member),
            Peer::Candidate { .. } => None,
        };
        let mine = dialled.is_some();
        // Between two members one link stays: the one the member with the
        // lower number called. Both ends decide the same.
        if let (Some(member), Some(me)) = (member, node.member().map(|own| own.me())) {
            let caller = |mine: bool| if mine { me } else { member };
            let stays = me.min(member);
            let other: Option<LinkId> = self.links.iter().find(|(_, up)| up.member == Some(member)).map(|(id, _)| *id);
            if let Some(other) = other {
                let others = self.links[&other].mine;
                if caller(mine) == stays && caller(others) != stays {
                    let _ = self.links[&other].cmds.try_send(LinkCmd::Close);
                } else {
                    return;
                }
            }
        }
        // A machine that is no member shows a certificate that is checked
        // against nothing but itself: anyone who reaches the port makes one.
        // Such callers are taken a few at a time, in all and from one
        // address, and each is closed when it says no frame of the protocol
        // or when its time is over (`link::Rules::candidate`). Without it a
        // caller held every descriptor of the service for good.
        let caller = (member.is_none() && !mine).then(|| from.ip.clone());
        if let Some(caller) = &caller
            && !room_for_a_caller(self.links.values().filter_map(|up| up.caller.as_deref()), caller, self.ours.read().is_ok_and(|ours| ours.contains(caller)))
        {
            tracing::debug!("a caller that is no member is not taken: too many are here");
            return;
        }
        self.links.insert(link, Up { cmds, member, mine, caller });
        let rules = match (member, mine) {
            (Some(_), _) => link::Rules::member(MEMBER_QUIET),
            (None, true) => link::Rules::candidate(CANDIDATE_LIFE, None),
            (None, false) => link::Rules::candidate(CANDIDATE_LIFE, Some(HANDSHAKE_WITHIN)),
        };
        match peer {
            Peer::Member(member) => self.with_node(|node, now, wall, outs| node.member_link_up(now, wall, link, member, &from, outs)),
            Peer::Candidate { leaf, ca_certificate, exporter } => {
                let token = match dialled {
                    Some(DialTo::Candidate(token)) => Some(token),
                    _ => None,
                };
                let shown = Shown { leaf, ca_certificate, exporter, from };
                self.with_node(|node, now, wall, outs| node.candidate_link_up(now, wall, link, shown, token, outs))
            }
        };
        // The link reads from here on: what the node sent it already waits in its queue.
        tokio::spawn(link::run(stream, link, rules, rx, self.link_events.clone()));
    }

    fn ask(&mut self, ask: Ask) {
        match ask {
            Ask::Attach { id, hello, down } => {
                self.brain = Some(Brain { id, down, handed: Handed::new(), told_left: [0; 2], waits: false });
                self.brain_gone = None;
                self.brain_report = IDLE;
                let known: Vec<Known> = hello.known.iter().map(|known| Known { name: known.name.clone(), ca_certificate: known.ca_certificate.clone() }).collect();
                let named = hello.epoch_open.clone();
                let who = who_the_brain_is(&hello);
                self.hello = Some(hello);
                if self.node.is_some() {
                    self.with_node(|node, now, wall, outs| {
                        if let Some((instance, soul)) = who {
                            node.brain_is(instance, soul);
                        }
                        node.known(known);
                        node.brain(Some(IDLE), now, wall, outs);
                        node.brain_names(&named, now, wall, outs);
                    });
                    self.greet_the_brain();
                } else {
                    self.make_the_node_when_it_can_be();
                    if self.node.is_none() {
                        self.greet_the_brain();
                    }
                }
            }
            Ask::Brain { id, up } => {
                if self.brain.as_ref().is_none_or(|brain| brain.id != id) {
                    return;
                }
                match up {
                    brain_up::Up::Hello(hello) => {
                        let known: Vec<Known> = hello.known.iter().map(|known| Known { name: known.name.clone(), ca_certificate: known.ca_certificate.clone() }).collect();
                        let named = hello.epoch_open.clone();
                        let who = who_the_brain_is(&hello);
                        self.hello = Some(hello);
                        self.with_node(|node, now, wall, outs| {
                            if let Some((instance, soul)) = who {
                                node.brain_is(instance, soul);
                            }
                            node.known(known);
                            node.brain_names(&named, now, wall, outs);
                        });
                    }
                    brain_up::Up::Report(report) => {
                        let state = reported_state(report.state);
                        self.brain_report = BrainReport { state, paused: report.paused, turns_this_hour: report.turns_this_hour, forming_since_ms: report.forming_since_ms };
                        let report = self.brain_report;
                        self.with_node(|node, now, wall, outs| node.brain(Some(report), now, wall, outs));
                    }
                    brain_up::Up::Ack(at) => {
                        self.with_node(|node, _, _, outs| node.ack(at, outs));
                        // What it took makes room for what waits.
                        let waits = self.brain.as_mut().is_some_and(|brain| {
                            brain.handed.remove(&(at.author, at.seq));
                            brain.waits
                        });
                        if waits {
                            self.hand_what_is_owed();
                        }
                    }
                }
            }
            Ask::BrainGone { id } => {
                if self.brain.as_ref().is_some_and(|brain| brain.id == id) {
                    self.brain = None;
                    self.brain_gone = Some(Instant::now());
                }
            }
            Ask::Send { request, reply } => {
                self.handed.clear();
                let sent = self.with_node(|node, now, wall, outs| node.send(now, wall, request, outs)).unwrap_or_else(|| Err("the swarm service is starting".to_string()));
                match sent {
                    Ok(at) => self.answer_once_stored(Asker::Sent(reply, at)),
                    Err(refused) => drop(reply.send(SendReply { at: None, refused, waits: String::new() })),
                }
            }
            Ask::Control { request, reply } if names_a_machine_under_local(&request) => self.ask_for_names(request, reply),
            Ask::Control { request, reply } => {
                self.handed.clear();
                let done = self.with_node(|node, now, wall, outs| node.control(now, wall, request, outs)).unwrap_or_else(|| Err("the swarm service is starting".to_string()));
                match done {
                    Ok((message, at)) => self.answer_once_stored(Asker::Did(reply, message, at)),
                    Err(message) => drop(reply.send(ControlReply { ok: false, message, at: None, waits: String::new() })),
                }
            }
            Ask::Read { request, reply } => {
                let read = self.node.as_ref().map(|node| node.read(request.author as usize, request.from_seq, request.to_seq, request.max_bytes as usize)).unwrap_or_default();
                let _ = reply.send(read);
            }
            Ask::Status { reply } => {
                let _ = reply.send(self.snapshot());
            }
            Ask::Ledger { ask, reply } => self.ask_the_ledger(ask, reply),
            Ask::Store { reply } => {
                let _ = reply.send(self.store_fault.clone());
            }
            Ask::Watch { reply } => {
                // The snapshot and the changes after it, with none between.
                let _ = reply.send((self.snapshot(), self.watch.subscribe()));
            }
        }
    }

    /// Whoever had something written is answered when the store says what
    /// became of the last entry it was handed for it, and at once where it
    /// was handed none. That is the entry the answer names, or one the act
    /// took with it: a leader's end begins with the pause of the work.
    fn answer_once_stored(&mut self, asker: Asker) {
        match self.handed.pop() {
            Some(last) => self.askers.push((last, Instant::now(), asker)),
            None => asker.answer(String::new()),
        }
    }

    fn became(&mut self, author: usize, seq: u64, waits: &str) {
        let at = EntryRef { author: author as u32, seq };
        while let Some(asks) = self.askers.iter().position(|(of, _, _)| *of == at) {
            self.askers.swap_remove(asks).2.answer(waits.to_string());
        }
    }

    /// A disk that hangs holds nobody up: the brain gives its question up
    /// after a while, and the message would be sent a second time.
    fn answer_who_waits_long(&mut self) {
        let (long, askers) = std::mem::take(&mut self.askers).into_iter().partition(|(_, since, _)| since.elapsed() >= STORE_ANSWERS_WITHIN);
        self.askers = askers;
        let long: Vec<(EntryRef, Instant, Asker)> = long;
        for (_, _, asker) in long {
            asker.answer(STORE_IS_SLOW.to_string());
        }
    }

    /// A form that names machines under `.local`: each name is asked for on
    /// every card the bus would be on, away from the loop, and the form
    /// comes back to it by address. A name nobody answers to refuses the
    /// form, and nothing is formed.
    fn ask_for_names(&mut self, request: ControlRequest, reply: oneshot::Sender<ControlReply>) {
        let inputs = self.inputs.clone();
        let which = self.config.bus.clone();
        let port = self.config.mdns.as_ref().map_or(embra_boot::mdns::PORT, |mdns| mdns.port);
        let mut id = [0u8; 2];
        let _ = self.random.fill(&mut id);
        let id = u16::from_le_bytes(id);
        tokio::spawn(async move {
            let asked = by_address(request, |name| {
                let which = which.clone();
                async move { crate::mdns::sockets::ask(&name, &which, port, NAME_ASKED_WITHIN, id).await }
            });
            match asked.await {
                Ok(request) => {
                    let _ = inputs.send(Input::Ask(Ask::Control { request, reply })).await;
                }
                Err(message) => {
                    let _ = reply.send(ControlReply { ok: false, message, at: None, waits: String::new() });
                }
            }
        });
    }

    fn handle(&mut self, input: Input) {
        match input {
            Input::Datagram(from, bytes) => {
                self.with_node(|node, now, wall, outs| node.datagram(now, wall, &from, &bytes, outs));
            }
            Input::LinkUp { stream, peer, from, dialled } => self.link_up(*stream, peer, from, dialled),
            Input::DialFailed(to, answered, dates) => {
                self.calling.remove(&call_key(to));
                self.with_node(|node, _, _, _| node.dial_failed(to, answered, dates));
            }
            Input::Persisted { author, seq } => {
                self.with_node(|node, now, wall, outs| node.persisted(now, wall, author, seq, outs));
                self.became(author, seq, "");
            }
            Input::Waits { author, seq, why } => self.became(author, seq, &why),
            Input::StoreFailed(why) => {
                tracing::error!(%why, "the swarm's store");
                self.store_says(Some(why));
            }
            Input::StoreWrites => {
                tracing::info!("the swarm's store writes again: what waited is on the disk");
                self.store_says(None);
            }
            Input::Sealed => {
                if let Some(waits) = self.behind_the_seal.take() {
                    self.act(waits.0);
                }
            }
            Input::Leaf(leaf, ends) => {
                self.tls = Some(Arc::new(Tls::new(leaf.clone())));
                self.leaf = Some(leaf);
                self.leaf_watch = LeafWatch { ends, seen: None };
                self.take_calls();
                self.make_the_node_when_it_can_be();
            }
            Input::Ledger(said) => self.ledger_said(said),
            Input::Ask(ask) => self.ask(ask),
        }
    }

    fn link_event(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Frame(link, frame) => {
                if self.links.contains_key(&link) {
                    self.with_node(|node, now, wall, outs| node.link_frame(now, wall, link, frame, outs));
                }
            }
            LinkEvent::Down(link) => {
                self.links.remove(&link);
                if let Some(waits) = &mut self.behind_the_seal {
                    waits.link_is_down(link);
                }
                self.with_node(|node, now, wall, outs| node.link_down(now, wall, link, outs));
            }
        }
    }

    /// Whether the service goes on: it stops, to be started with a new
    /// certificate, when this start's ends within the month, or is not
    /// good at the time a clock that was set shows ([`stops_for`]).
    fn tick(&mut self) -> bool {
        self.with_node(|node, now, wall, outs| node.tick(now, wall, outs));
        let ours = self.node.as_ref().map(Node::addresses_of_ours).unwrap_or_default();
        if let Ok(mut held) = self.ours.write()
            && *held != ours
        {
            *held = ours;
        }
        self.tell_the_ledger_its_epoch();
        self.answer_who_waits_long();
        if self.brain_gone.is_some_and(|since| since.elapsed() >= Duration::from_millis(AWAY_AFTER_MS)) {
            self.brain_gone = None;
            self.with_node(|node, now, wall, outs| node.brain(None, now, wall, outs));
        }
        if self.brain.as_ref().is_some_and(|brain| brain.waits) {
            self.hand_what_is_owed();
        }
        let Some(leaf) = &self.leaf else { return true };
        let why = self.leaf_watch.look((wall_ms() / 1000) as i64, Instant::now(), |at| good_at(leaf, at));
        if let Some(why) = why {
            tracing::info!("{why}: the service stops, and is started with a new one");
        }
        why.is_none()
    }
}

/// A record of the ledger as the brain is answered it.
fn record_of(found: ledger::Found) -> LedgerRecord {
    LedgerRecord {
        id: found.id,
        kind: found.kind,
        title: found.title,
        body: found.body,
        refs: found.refs,
        bound: found.member.is_some(),
        member: found.member.or(found.said_member).unwrap_or_default() as u32,
        at_ms: found.at_ms,
        origin: found.origin.to_vec(),
        oseq: found.oseq,
        held_by: found.held_by as u32,
        settled: found.settled,
    }
}

/// The ledger's status as the brain is answered it.
/// The state the brain reports, as the node is told it: an attached brain
/// that says it is away does not answer (its model calls failed) and is
/// told so; a state this service does not know is idle.
fn reported_state(state: i32) -> BrainState {
    BrainState::try_from(state).unwrap_or(BrainState::Idle)
}

fn status_of(status: ledger::Status) -> LedgerStatus {
    LedgerStatus {
        kept: true,
        database: status.database,
        no_room: status.no_room,
        epoch_id: status.epoch,
        collection: status.collection,
        frozen: status.frozen.unwrap_or_default(),
        seal_digest: status.seal.as_ref().map(|(digest, _)| digest.clone()).unwrap_or_default(),
        sealed: status.seal.is_some_and(|(_, taken)| taken),
        set_aside: status.set_aside,
        streams: status
            .streams
            .into_iter()
            .map(|stream| LedgerStream { origin: stream.origin.to_vec(), bound: stream.member.is_some(), member: stream.member.unwrap_or_default() as u32, held: stream.held, settled: stream.settled })
            .collect(),
        peers: status
            .peers
            .into_iter()
            .map(|peer| LedgerPeer { member: peer.member as u32, answers: peer.answers, error: peer.error, frozen: peer.frozen.unwrap_or_default(), behind: peer.behind })
            .collect(),
        held: status.held,
        held_ledgers: status
            .held_stands
            .into_iter()
            .map(|held| HeldLedger {
                epoch_id: held.epoch,
                database: held.database,
                frozen: held.frozen.unwrap_or_default(),
                seal_digest: held.seal.as_ref().map(|(digest, _)| digest.clone()).unwrap_or_default(),
                sealed: held.seal.is_some_and(|(_, taken)| taken),
            })
            .collect(),
    }
}

/// This start's certificate as the ticks look at it: its end as trustd
/// said it, and the wall clock at the last look with the steady one then,
/// which is where a clock that was set shows. Nothing is seen until the
/// certificate was looked at once.
#[derive(Default)]
struct LeafWatch {
    ends: Option<i64>,
    seen: Option<(i64, Instant)>,
}

impl LeafWatch {
    /// One look, at the wall clock `wall` and the steady clock `now`:
    /// why the service stops, if it does ([`stops_for`]).
    fn look(&mut self, wall: i64, now: Instant, good_at: impl FnOnce(i64) -> bool) -> Option<&'static str> {
        let expected = self.seen.map(|(seen, at)| seen.saturating_add(now.saturating_duration_since(at).as_secs() as i64));
        self.seen = Some((wall, now));
        stops_for(self.ends, wall, expected, good_at)
    }
}

/// Who a brain's greeting says this instance is, when it says it in a way
/// the swarm can take: its name and its soul's seal. The node takes them
/// once it is in no epoch (`Node::brain_is`); one that was made from a
/// stored epoch's charter ran under that charter's name and seal for its
/// whole run, whatever a later greeting said.
fn who_the_brain_is(hello: &BrainHello) -> Option<(String, Vec<u8>)> {
    (instance_name_ok(&hello.instance) && hello.soul_sha256.len() == 32).then(|| (hello.instance.clone(), hello.soul_sha256.clone()))
}

/// How far the wall clock may move against the steady one between two
/// ticks before it counts as set: a slew is far below it, a step that
/// matters to a certificate's dates far above (the web console's figure).
const CLOCK_SET_BEYOND_SECS: i64 = 60;

/// Why the service stops to be started with a new certificate, if it does.
/// This start's ends within thirty days; or the clock was set since the
/// last look (or the certificate has not been looked at yet) and the
/// certificate is not good at the time the clock shows now. trustd dates a
/// certificate from an hour before it makes it: a clock that is set back
/// further than that (a hardware clock that ran ahead, and the time
/// servers' answer once the service runs) leaves a certificate that has
/// not begun, which every link refuses for its dates, at both ends, until
/// the clock reaches it. `ends` is trustd's word: a certificate the
/// service was given at its start is the same at the next one, and nothing
/// is asked of it.
fn stops_for(ends: Option<i64>, wall: i64, expected: Option<i64>, good_at: impl FnOnce(i64) -> bool) -> Option<&'static str> {
    let ends = ends?;
    if ends - wall <= trust::RENEW_BEFORE_SECS {
        return Some("this start's certificate ends within thirty days");
    }
    let set = expected.is_none_or(|expected| (wall - expected).abs() > CLOCK_SET_BEYOND_SECS);
    (set && !good_at(wall)).then_some("this start's certificate is not good at the time this machine's clock shows, which was set")
}

/// Whether a certificate is good at `wall`, by the verifier the links ask
/// and under its own CA: only its dates are asked about here.
fn good_at(leaf: &Leaf, wall: i64) -> bool {
    use embra_swarm::chain::LeafKey as _;
    let Ok(pin) = chain::Pin::of(leaf.ca_certificate()) else { return true };
    !matches!(chain::verify(leaf.certificate(), &[], &[pin], wall.max(0) as u64), Err(chain::ChainError::Dates(_)))
}

/// What the service is run with: its flags, the socket it takes calls on,
/// where its certificate comes from, and the queue the gRPC service asks
/// through.
pub struct Sources {
    pub config: Config,
    pub links: TcpListener,
    pub leaf: LeafFrom,
    pub inputs: (mpsc::Sender<Input>, mpsc::Receiver<Input>),
    /// Sent once the store has written all it was handed, after the
    /// service's work ended or was dropped ([`spawn_store`]).
    pub written: oneshot::Sender<()>,
    /// The ledger's keeper, where a ledger database runs beside this
    /// service ([`ledger::spawn`]).
    pub ledger: Option<mpsc::UnboundedSender<ledger::Cmd>>,
}

/// Runs the service until it is to be started again.
pub async fn run(sources: Sources) -> anyhow::Result<()> {
    let Sources { config, links, leaf, inputs: (inputs, mut arriving), written, ledger } = sources;
    let (store, stored) = Store::open(&config.data_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    let (store_cmds, store_rx) = std::sync::mpsc::channel();
    spawn_store(store, store_rx, inputs.clone(), written)?;

    let (bus_send, bus_rx) = mpsc::channel(256);
    let (heard, mut hearing) = mpsc::channel::<(Endpoint, Vec<u8>)>(1024);
    let groups = bus::Groups { v4: config.bus_group, v6: config.bus_group_v6, port: config.bus_port, hops: 1 };
    let (on_v6, bus_v6) = watch::channel(Vec::new());
    tokio::spawn(bus::run(config.bus.clone(), groups, bus_rx, heard, on_v6));
    let (link_events, mut link_arriving) = mpsc::channel(1024);
    let (watch, _) = broadcast::channel(WATCH_HOLDS);

    let qnm = match (&leaf, config.qnm_addr) {
        (LeafFrom::Trustd(link), Some(addr)) => Some(crate::qnm::spawn(link.clone(), addr, std::path::PathBuf::from(embra_boot::qnm::STATUS_PATH))),
        _ => None,
    };

    match leaf {
        LeafFrom::Given(leaf) => {
            let _ = inputs.send(Input::Leaf(leaf, None)).await;
        }
        LeafFrom::Trustd(link) => {
            let inputs = inputs.clone();
            tokio::spawn(async move {
                let (leaf, ends) = trust::ask_until_answered(&link).await;
                let _ = inputs.send(Input::Leaf(Arc::new(leaf), ends)).await;
            });
        }
    }

    let mut driver = Driver {
        config,
        started: Instant::now(),
        inputs,
        link_events,
        store: store_cmds,
        stored: Some(stored),
        listener: Some(links),
        leaf: None,
        leaf_watch: LeafWatch::default(),
        tls: None,
        hello: None,
        node: None,
        links: HashMap::new(),
        ours: Arc::default(),
        next_link: 1,
        calling: HashSet::new(),
        bus: bus_send,
        bus_v6,
        watch,
        brain: None,
        brain_report: IDLE,
        brain_gone: None,
        store_fault: None,
        handed: Vec::new(),
        askers: Vec::new(),
        random: SystemRandom::new(),
        epoch_log: EpochLog::default(),
        ledger,
        ledger_told: None,
        unsettled: Vec::new(),
        read_back_to: 0,
        behind_the_seal: None,
        ledger_looked: Instant::now(),
        ledger_refused: Vec::new(),
        qnm,
    };
    let mut tick = tokio::time::interval(Duration::from_millis(TICK_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if !driver.tick() {
                    return Ok(());
                }
            }
            Some(input) = arriving.recv() => driver.handle(input),
            Some(event) = link_arriving.recv() => driver.link_event(event),
            Some((from, bytes)) = hearing.recv() => driver.handle(Input::Datagram(from, bytes)),
        }
    }
}

/// How long a name's question waits for its answers.
const NAME_ASKED_WITHIN: Duration = Duration::from_millis(1500);

/// Whether a form names a machine under `.local`, which is asked for
/// before the form goes on.
fn names_a_machine_under_local(request: &ControlRequest) -> bool {
    matches!(&request.control, Some(Control::Form(form)) if form.invite.iter().any(|whom| matches!(whom.whom, Some(invite_whom::Whom::Local(_)))))
}

/// A form whose machines named under `.local` were asked for: each name
/// in its place becomes the place that answered for it
/// (`mdns::resolver::place_of`), at the links' port. The error is the
/// sentence the form is refused with.
async fn by_address<F, Fut>(mut request: ControlRequest, mut ask: F) -> Result<ControlRequest, String>
where
    F: FnMut(crate::mdns::wire::Name) -> Fut,
    Fut: std::future::Future<Output = crate::mdns::sockets::Heard>,
{
    let Some(Control::Form(form)) = &mut request.control else { return Ok(request) };
    for whom in &mut form.invite {
        let Some(invite_whom::Whom::Local(name)) = &whom.whom else { continue };
        let name = name.to_ascii_lowercase();
        let Some(asked_for) = Some(&name).filter(|name| embra_boot::names::local_name_ok(name)).and_then(|name| crate::mdns::wire::Name::dotted(name)) else {
            return Err(format!("{} is no name under .local", name.chars().take(64).collect::<String>()));
        };
        let heard = ask(asked_for).await;
        let Some(place) = crate::mdns::resolver::place_of(&heard.addresses, embra_boot::swarm::LINK_PORT) else {
            return Err(match heard.asked.as_slice() {
                [] => format!("no card of this machine is on a network to ask for {name} on"),
                [one] => format!("no machine answered to {name}, asked for on {one}; a machine answers to its name while its mDNS is on (/network mdns on there)"),
                [rest @ .., last] => format!("no machine answered to {name}, asked for on {} and {last}; a machine answers to its name while its mDNS is on (/network mdns on there)", rest.join(", ")),
            });
        };
        whom.whom = Some(invite_whom::Whom::Address(place));
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use crate::mdns::sockets::Heard;
    use embra_swarm::proto::{FormEpoch, InviteWhom};
    use invite_whom::Whom;

    /// The store's thread says it is done once every command it was handed
    /// is written and its senders are gone: the last of many writes queued
    /// before a stop is on the disk when the service's end hears of it.
    #[tokio::test]
    async fn the_stores_thread_says_it_is_done_only_once_its_queue_is_written() {
        let dir = std::env::temp_dir().join(format!("embra-swarmd-store-written-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _) = Store::open(&dir).expect("a store in a new directory");
        let pending = |n: u8| Pending { leads: true, charter: vec![n; 64], member: 0, ..Pending::default() };
        let (cmds, queue) = std::sync::mpsc::channel();
        for n in 0..200 {
            cmds.send(StoreCmd::Keep(Some(pending(n)))).unwrap();
        }
        drop(cmds);
        let (inputs, _arriving) = mpsc::channel(8);
        let (written, store_written) = oneshot::channel();
        spawn_store(store, queue, inputs, written).unwrap();
        tokio::time::timeout(Duration::from_secs(60), store_written).await.expect("the thread ends").expect("and says so");
        let (_, stored) = Store::open(&dir).expect("the store opens again");
        assert_eq!(stored.pending, Some(pending(199)), "the last write handed over is on the disk");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The sentence names the reserve the store holds to.
    #[test]
    fn the_word_of_a_full_disk_names_the_reserve() {
        assert!(DATA_IS_FULL.starts_with(&format!("DATA has less than {} MiB free", crate::store::FREE_RESERVE >> 20)));
    }

    /// An entry that cannot be written holds the entries after it, and all
    /// of them are written in their order once it can be. While DATA was
    /// under its reserve the store dropped an entry and wrote the author's
    /// next one in its place: the service said it held both, pulses named a
    /// head that was not on the disk, and every later start read that log
    /// only as far as the hole (the second look at the swarm, 2026-12-17).
    /// Why nothing is written is said once, and that it writes again once.
    #[tokio::test]
    async fn an_entry_that_cannot_be_written_holds_the_ones_after_it_until_it_is() {
        use embra_swarm::proto::{Charter, Member};
        let dir = std::env::temp_dir().join(format!("embra-swarmd-store-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _) = Store::open(&dir).expect("a store in a new directory");
        let full = crate::store::full_by_a_test(&dir);
        std::fs::write(&full, "").unwrap();
        let members = (0..2).map(|n| Member { instance: format!("m{n}"), ..Member::default() }).collect();
        let charter = Charter { epoch_id: vec![9; 16], name: "atlas".into(), members, ..Charter::default() };
        let entry = |n: u8| Envelope { body: vec![n; 40], signature: vec![n; 64] };
        let (cmds, queue) = std::sync::mpsc::channel();
        let (inputs, mut arriving) = mpsc::channel(64);
        let thread = std::thread::spawn(move || store_thread(store, queue, inputs, Duration::from_millis(5)));
        cmds.send(StoreCmd::Seal(SealedCharter { charter: charter.encode_to_vec(), acceptances: Vec::new(), set: None })).unwrap();
        for (author, seq, n) in [(0, 1, 1u8), (0, 2, 2), (1, 1, 3)] {
            cmds.send(StoreCmd::Append { author, seq, envelope: entry(n) }).unwrap();
        }
        let mut next = async || tokio::time::timeout(Duration::from_secs(60), arriving.recv()).await.expect("the store says it").expect("the thread runs");
        assert!(matches!(next().await, Input::Sealed), "an epoch's beginning is no entry, and asks for no room");
        assert!(matches!(next().await, Input::StoreFailed(why) if why == DATA_IS_FULL));
        // Each of them waits, and is said to.
        for of in [(0, 1), (0, 2), (1, 1)] {
            assert!(matches!(next().await, Input::Waits { author, seq, why } if (author, seq) == of && why == DATA_IS_FULL));
        }
        // The store tries again every few milliseconds: nothing is written,
        // and nothing more is said.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(dir.join("09".repeat(16)).join("log").read_dir().unwrap().next().is_none(), "no entry is on the disk");

        std::fs::remove_file(&full).unwrap();
        assert!(matches!(next().await, Input::Persisted { author: 0, seq: 1 }));
        assert!(matches!(next().await, Input::Persisted { author: 0, seq: 2 }));
        assert!(matches!(next().await, Input::Persisted { author: 1, seq: 1 }));
        assert!(matches!(next().await, Input::StoreWrites));
        drop(cmds);
        thread.join().unwrap();
        let (_, stored) = Store::open(&dir).expect("the store opens again");
        assert_eq!(stored.logs, [vec![entry(1), entry(2)], vec![entry(3)]], "each log whole and in its order");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What waits for the reserve alone is written into it at the service's
    /// end: an answer was lost there, and the work it answers was on record
    /// as done. Until then that record waits behind the answer.
    #[tokio::test]
    async fn what_waits_is_written_at_the_services_end_an_acknowledgement_behind_its_answer() {
        use embra_swarm::proto::{Charter, Member};
        let dir = std::env::temp_dir().join(format!("embra-swarmd-store-ends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _) = Store::open(&dir).expect("a store in a new directory");
        let full = crate::store::full_by_a_test(&dir);
        std::fs::write(&full, "").unwrap();
        let members = (0..2).map(|n| Member { instance: format!("m{n}"), ..Member::default() }).collect();
        let charter = Charter { epoch_id: vec![9; 16], name: "atlas".into(), members, ..Charter::default() };
        let (cmds, queue) = std::sync::mpsc::sync_channel(0);
        let (inputs, mut arriving) = mpsc::channel(64);
        let thread = std::thread::spawn(move || store_thread(store, queue, inputs, Duration::from_millis(5)));
        let answer = Envelope { body: vec![1; 40], signature: vec![1; 64] };
        let work = EntryRef { author: 1, seq: 1 };
        cmds.send(StoreCmd::Seal(SealedCharter { charter: charter.encode_to_vec(), acceptances: Vec::new(), set: None })).unwrap();
        cmds.send(StoreCmd::Append { author: 0, seq: 1, envelope: answer.clone() }).unwrap();
        cmds.send(StoreCmd::Acked(work)).unwrap();
        cmds.send(StoreCmd::Settled { term: 1, mark: 1 }).unwrap();
        let mut next = async || tokio::time::timeout(Duration::from_secs(60), arriving.recv()).await.expect("the store says it").expect("the thread runs");
        assert!(matches!(next().await, Input::Sealed), "an epoch's beginning is no entry, and asks for no room");
        assert!(matches!(next().await, Input::StoreFailed(why) if why == DATA_IS_FULL));
        assert!(matches!(next().await, Input::Waits { author: 0, seq: 1, .. }));
        let inbox = dir.join("09".repeat(16)).join("inbox");
        assert!(!inbox.exists(), "the work is not done before its answer is on the disk");
        drop(cmds);
        assert!(matches!(next().await, Input::Persisted { author: 0, seq: 1 }));
        thread.join().unwrap();
        let (_, stored) = Store::open(&dir).expect("the store opens again");
        assert_eq!((&stored.logs[0], stored.acked.contains(&work)), (&vec![answer], true));
        std::fs::remove_file(&full).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every write is tried again until it is on the disk, a whole file by
    /// what it was last to hold: the node hands it over once. An epoch that
    /// was over ran again at the next start where DATA was full at its end.
    /// And what is said of the store is over once nothing waits.
    #[tokio::test]
    async fn a_file_that_cannot_be_written_is_written_once_it_can_be() {
        use embra_swarm::proto::{Charter, Member};
        let dir = std::env::temp_dir().join(format!("embra-swarmd-store-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (store, _) = Store::open(&dir).expect("a store in a new directory");
        let members = (0..2).map(|n| Member { instance: format!("m{n}"), ..Member::default() }).collect();
        let charter = Charter { epoch_id: vec![9; 16], name: "atlas".into(), members, ..Charter::default() };
        let epoch = dir.join("09".repeat(16));
        // Where a directory is to be stands a file: nothing can be written there.
        std::fs::write(&epoch, "").unwrap();
        // A command is taken before the next is handed over, so that what waits
        // here is what the store has seen, however slow its thread is.
        let (cmds, queue) = std::sync::mpsc::sync_channel(0);
        let (inputs, mut arriving) = mpsc::channel(64);
        let thread = std::thread::spawn(move || store_thread(store, queue, inputs, Duration::from_millis(5)));
        let entry = Envelope { body: vec![1; 40], signature: vec![1; 64] };
        cmds.send(StoreCmd::Seal(SealedCharter { charter: charter.encode_to_vec(), acceptances: Vec::new(), set: None })).unwrap();
        cmds.send(StoreCmd::Append { author: 0, seq: 1, envelope: entry.clone() }).unwrap();
        cmds.send(StoreCmd::Settled { term: 1, mark: 1 }).unwrap();
        let mut next = async || tokio::time::timeout(Duration::from_secs(60), arriving.recv()).await.expect("the store says it").expect("the thread runs");
        assert!(matches!(next().await, Input::StoreFailed(_)), "the epoch has no directory");
        assert!(matches!(next().await, Input::Waits { author: 0, seq: 1, .. }), "an entry behind it waits");
        std::fs::remove_file(&epoch).unwrap();
        assert!(matches!(next().await, Input::Sealed));
        assert!(matches!(next().await, Input::Persisted { author: 0, seq: 1 }), "the epoch first, then its entries");
        assert!(matches!(next().await, Input::StoreWrites));

        // Now a file of the epoch's: twice, and the last stands.
        std::fs::remove_file(epoch.join("settled")).unwrap();
        std::fs::create_dir_all(epoch.join("settled").join("in-the-way")).unwrap();
        cmds.send(StoreCmd::Settled { term: 1, mark: 5 }).unwrap();
        assert!(matches!(next().await, Input::StoreFailed(_)));
        cmds.send(StoreCmd::Settled { term: 1, mark: 7 }).unwrap();
        cmds.send(StoreCmd::Acked(EntryRef { author: 0, seq: 1 })).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        std::fs::remove_dir_all(epoch.join("settled")).unwrap();
        assert!(matches!(next().await, Input::StoreWrites), "said once, and once more when nothing waits");
        drop(cmds);
        thread.join().unwrap();
        let (_, stored) = Store::open(&dir).expect("the store opens again");
        assert_eq!((stored.settled, stored.acked, stored.logs), (Some((1, 7)), vec![EntryRef { author: 0, seq: 1 }], vec![vec![entry], vec![]]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Callers that are no members are bounded twice: so many from one
    /// address, and so many in all, whatever addresses they call from (a
    /// machine on the segment has as many link-local addresses as it
    /// likes).
    /// A record is answered with the member its stream is bound to, or as
    /// bound to none; the ledger's status with what the keeper saw.
    #[test]
    fn a_record_and_the_ledgers_status_are_answered_as_the_keeper_found_them() {
        let found = ledger::Found { id: "aa.r1".into(), kind: "decision".into(), title: "t".into(), body: "b".into(), refs: vec!["aa.r0".into()], member: Some(2), said_member: Some(1), at_ms: 7, origin: [9; 32], oseq: 4, held_by: 3, settled: true };
        let bound = record_of(found.clone());
        assert_eq!((bound.id.as_str(), bound.kind.as_str(), bound.title.as_str(), bound.body.as_str(), bound.refs.as_slice()), ("aa.r1", "decision", "t", "b", &["aa.r0".to_string()][..]));
        assert_eq!((bound.bound, bound.member, bound.at_ms, bound.origin.as_slice(), bound.oseq, bound.held_by, bound.settled), (true, 2, 7, &[9u8; 32][..], 4, 3, true));
        let unbound = record_of(ledger::Found { member: None, settled: false, ..found.clone() });
        assert!(!unbound.bound && unbound.member == 1 && !unbound.settled, "a stream no member's binding names: the member the record says, and bound to none");
        assert_eq!(record_of(ledger::Found { member: None, said_member: None, ..found }).member, 0);

        let status = status_of(ledger::Status {
            database: String::new(),
            no_room: "DATA is nearly full".into(),
            epoch: vec![1; 16],
            collection: "epoch_01".into(),
            frozen: Some("pause 1.4".into()),
            seal: Some(("d1".into(), false)),
            set_aside: 2,
            streams: vec![ledger::StreamSaid { origin: [9; 32], member: None, held: 5, settled: 3 }],
            peers: vec![ledger::PeerSaid { member: 1, answers: false, error: "refused".into(), frozen: None, behind: 4 }],
            held: vec![vec![1; 16], vec![2; 16], vec![3; 16]],
            held_stands: vec![
                ledger::HeldSaid { epoch: vec![2; 16], database: String::new(), frozen: Some("pause 0.8".into()), seal: Some(("d2".into(), true)) },
                ledger::HeldSaid { epoch: vec![3; 16], database: "refused".into(), ..ledger::HeldSaid::default() },
            ],
        });
        assert!(status.kept && status.frozen == "pause 1.4" && status.seal_digest == "d1" && !status.sealed && status.set_aside == 2);
        assert_eq!((status.database.as_str(), status.no_room.as_str()), ("", "DATA is nearly full"));
        assert_eq!(
            status.held_ledgers.iter().map(|held| (held.epoch_id.clone(), held.database.as_str(), held.frozen.as_str(), held.seal_digest.as_str(), held.sealed)).collect::<Vec<_>>(),
            [(vec![2; 16], "", "pause 0.8", "d2", true), (vec![3; 16], "refused", "", "", false)],
            "each held ledger's stand, as the keeper found it"
        );
        assert_eq!(status.streams.iter().map(|stream| (stream.bound, stream.held, stream.settled)).collect::<Vec<_>>(), [(false, 5, 3)]);
        assert_eq!(status.peers.iter().map(|peer| (peer.member, peer.answers, peer.error.as_str(), peer.frozen.as_str(), peer.behind)).collect::<Vec<_>>(), [(1, false, "refused", "", 4)]);
        assert!(status_of(ledger::Status { seal: Some(("d1".into(), true)), ..ledger::Status::default() }).sealed);
    }

    /// An attached brain that says it is away is told to the node as away:
    /// it does not answer, and the members find it unable (the swarm
    /// tracker's #60: the service made it idle).
    #[test]
    fn a_brain_that_says_it_is_away_is_told_to_the_node_as_away() {
        assert_eq!(reported_state(BrainState::Away as i32), BrainState::Away, "attached, and it does not answer");
        assert_eq!(reported_state(BrainState::Turn as i32), BrainState::Turn);
        assert_eq!(reported_state(BrainState::Idle as i32), BrainState::Idle);
        assert_eq!(reported_state(99), BrainState::Idle, "a state this service does not know");
    }

    #[test]
    fn callers_that_are_no_members_are_bounded_from_one_address_and_in_all() {
        let address = |n: usize| vec![192, 0, 2, n as u8];
        let from = |addresses: &[usize]| addresses.iter().map(|n| address(*n)).collect::<Vec<_>>();
        let room = |linked: &[Vec<u8>], caller: usize| room_for_a_caller(linked.iter().map(Vec::as_slice), &address(caller), true);
        let strangers = |linked: &[Vec<u8>], caller: usize| room_for_a_caller(linked.iter().map(Vec::as_slice), &address(caller), false);
        assert!(room(&[], 1));
        let of_one = from(&[1; CALLERS_OF_ONE_ADDRESS - 1]);
        assert!(room(&of_one, 1), "one fewer than an address may have");
        let of_one = from(&[1; CALLERS_OF_ONE_ADDRESS]);
        assert!(!room(&of_one, 1), "as many as an address may have");
        assert!(room(&of_one, 2), "another address has room");
        // Every address with one caller fewer than it may have, up to the bound in all.
        let spread: Vec<usize> = (0..CALLERS_AT_ONCE).map(|n| 10 + n / (CALLERS_OF_ONE_ADDRESS - 1)).collect();
        assert!(room(&from(&spread[..CALLERS_AT_ONCE - 1]), 200), "one fewer than there may be in all");
        assert!(!room(&from(&spread), 200), "as many as there may be in all, and a new address");
        // The last of them are for a machine this one has to do with.
        let taken = from(&spread[..CALLERS_AT_ONCE - CALLERS_KEPT]);
        assert!(strangers(&taken[1..], 200) && !strangers(&taken, 200) && room(&taken, 200));
        assert!(!strangers(&from(&[1; CALLERS_OF_ONE_ADDRESS]), 1) && strangers(&[], 1));
    }

    /// While an epoch's seal is on its way to the disk a sealed charter waits,
    /// one a link, with what goes to that link behind it. The link's end takes
    /// both away, and no member is called for a further one.
    #[test]
    fn what_waits_behind_the_seal_is_one_charter_a_link_and_no_further_call() {
        use embra_swarm::proto::{LinkFrame, PairHello};
        let send = |link, frame| Do::LinkSend { link, frame: LinkFrame { frame: Some(frame) } };
        let charter = |link| send(link, link_frame::Frame::SealedCharter(SealedCharter::default()));
        let hello = |link| send(link, link_frame::Frame::PairHello(PairHello::default()));
        let close = |link| Do::LinkClose { link, reason: String::new() };
        let call = |to| Do::Dial { to, reach: Vec::new() };
        let mut seal = BehindTheSeal::default();
        let mut waits = |done| seal.lets_through(done).is_none();
        assert!(!waits(hello(1)) && waits(charter(1)) && waits(close(1)), "the charter, and the close behind it");
        assert!(!waits(hello(2)) && !waits(close(2)) && !waits(call(DialTo::Member(1))), "what has nothing to do with a charter");
        assert!(waits(charter(3)) && waits(call(DialTo::Candidate(4))));
        seal.link_is_down(3);
        let left: Vec<&str> = seal.0.iter().map(|held| match held {
            Do::LinkSend { link: 1, .. } => "the charter",
            Do::LinkClose { link: 1, .. } => "its close",
            Do::Dial { to: DialTo::Candidate(4), .. } => "the call",
            _ => "another",
        }).collect();
        assert_eq!(left, ["the charter", "its close", "the call"], "in their order, once the epoch is on the disk");
    }

    /// Silent callers hold no more places of the handshakes than the ones
    /// that are not kept for the machines this one calls.
    #[test]
    fn the_last_handshakes_are_kept_for_the_machines_this_one_has_to_do_with() {
        assert!(room_for_a_handshake(HANDSHAKES, 0, false) && room_for_a_handshake(HANDSHAKES_KEPT + 1, 0, false));
        assert!(!room_for_a_handshake(HANDSHAKES_KEPT, 0, false) && room_for_a_handshake(HANDSHAKES_KEPT, 0, true));
        assert!(room_for_a_handshake(1, 0, true) && !room_for_a_handshake(0, 0, true));
        const { assert!(HANDSHAKES_KEPT < HANDSHAKES && CALLERS_KEPT < CALLERS_AT_ONCE) };
        // One address holds a few of them, whosever it is.
        for ours in [true, false] {
            assert!(room_for_a_handshake(HANDSHAKES, HANDSHAKES_OF_ONE_ADDRESS - 1, ours) && !room_for_a_handshake(HANDSHAKES, HANDSHAKES_OF_ONE_ADDRESS, ours));
        }
        // It is counted for as long as its handshake runs.
        let shaking = Shaking::default();
        let count = |ip: &[u8]| shaking.lock().unwrap().get(ip).copied();
        let (one, two) = (Shakes::hands(&shaking, vec![1; 4]), Shakes::hands(&shaking, vec![1; 4]));
        assert_eq!((count(&[1; 4]), count(&[2; 4])), (Some(2), None));
        drop(one);
        assert_eq!(count(&[1; 4]), Some(1));
        drop(two);
        assert!(shaking.lock().unwrap().is_empty());
    }

    fn form_of(invite: Vec<Whom>) -> ControlRequest {
        let invite = invite.into_iter().map(|whom| InviteWhom { whom: Some(whom) }).collect();
        ControlRequest { control: Some(Control::Form(FormEpoch { name: "atlas".into(), goal: "Map the archives.".into(), bound: 6, frame: None, invite })) }
    }

    fn invited(request: ControlRequest) -> Vec<Whom> {
        let Some(Control::Form(form)) = request.control else { panic!("a form") };
        form.invite.into_iter().map(|whom| whom.whom.unwrap()).collect()
    }

    /// A form that names a machine under `.local` asks for the name once,
    /// on every card (`mdns::sockets::destinations`), and goes on with the
    /// place that answered in the name's place; the machines named
    /// otherwise are as they were, and a form without a name asks nothing.
    #[tokio::test]
    async fn a_name_is_asked_once_on_every_card_and_becomes_an_invitation_by_address() {
        let elsewhere = Endpoint { ip: vec![192, 0, 2, 20], scope: 0, port: 3447 };
        let request = form_of(vec![Whom::Machine(vec![7; 32]), Whom::Local("Orrery.local".into()), Whom::Address(elsewhere.clone())]);
        assert!(names_a_machine_under_local(&request));
        let mut asked = Vec::new();
        let heard = Heard { addresses: vec![(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5307)), 3), (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 17)), 3)], asked: vec!["eth1 over IPv4".into()] };
        let done = by_address(request, |name| {
            asked.push(name.text());
            let heard = heard.clone();
            async move { heard }
        })
        .await
        .unwrap();
        assert_eq!(asked, ["orrery.local"], "asked once, by the name in one case");
        assert_eq!(invited(done), [Whom::Machine(vec![7; 32]), Whom::Address(Endpoint { ip: vec![192, 0, 2, 17], scope: 0, port: 3347 }), Whom::Address(elsewhere.clone())]);

        let plain = form_of(vec![Whom::Address(elsewhere.clone())]);
        assert!(!names_a_machine_under_local(&plain));
        let done = by_address(plain, |_| async { panic!("nothing is asked") }).await.unwrap();
        assert_eq!(invited(done), [Whom::Address(elsewhere)]);
    }

    /// A name nobody answers to refuses the form with the cards it was
    /// asked on, and one that is no name under `.local` is asked nowhere.
    #[tokio::test]
    async fn a_name_nobody_answers_to_forms_nothing_and_names_the_cards_asked() {
        let asked_on = |cards: &[&str]| Heard { addresses: Vec::new(), asked: cards.iter().map(|card| card.to_string()).collect() };
        let refused = |heard: Heard| by_address(form_of(vec![Whom::Local("orrery.local".into())]), move |_| {
            let heard = heard.clone();
            async move { heard }
        });
        assert_eq!(
            refused(asked_on(&["eth1 over IPv4", "eth1 over IPv6", "eth2 over IPv6"])).await.unwrap_err(),
            "no machine answered to orrery.local, asked for on eth1 over IPv4, eth1 over IPv6 and eth2 over IPv6; a machine answers to its name while its mDNS is on (/network mdns on there)"
        );
        assert_eq!(
            refused(asked_on(&["eth1 over IPv6"])).await.unwrap_err(),
            "no machine answered to orrery.local, asked for on eth1 over IPv6; a machine answers to its name while its mDNS is on (/network mdns on there)"
        );
        assert_eq!(refused(asked_on(&[])).await.unwrap_err(), "no card of this machine is on a network to ask for orrery.local on");
        let not_a_name = by_address(form_of(vec![Whom::Local("two words.local".into())]), |_| async { panic!("nothing is asked") }).await;
        assert_eq!(not_a_name.unwrap_err(), "two words.local is no name under .local");
    }
    use super::*;

    /// The service stops, to be started with a new certificate, when this
    /// start's ends within thirty days, and when the clock was set to a
    /// time its certificate is not good at. Only the end was looked at: a
    /// certificate made while the clock ran ahead had not begun once the
    /// clock was set right, and every link refused it for its dates until
    /// the clock reached it (the second look at the swarm, 2026-12-17). A
    /// clock that is set to a time inside its dates stops nothing, a clock
    /// that was not set is not asked about, and a certificate the service
    /// was given at its start is left alone.
    #[test]
    fn the_service_stops_for_a_certificate_that_is_not_good_once_the_clock_was_set() {
        use crate::tls::test_support::Ca;
        const DAY: i64 = 86_400;
        let ca = Ca::new("orrery");
        // Good from 2027-01-01 to 2028-01-01: made by a clock that ran ahead.
        let leaf = ca.peer_dated((2027, 1, 1), (2028, 1, 1));
        let (begins, ends) = (1_798_761_600, 1_830_297_600);
        assert!(good_at(&leaf, begins) && good_at(&leaf, ends - 1) && !good_at(&leaf, begins - 1) && !good_at(&leaf, ends + 1));
        let at = |wall: i64, expected: Option<i64>| stops_for(Some(ends), wall, expected, |at| good_at(&leaf, at));
        let not_good = Some("this start's certificate is not good at the time this machine's clock shows, which was set");

        let inside = begins + 100 * DAY;
        assert_eq!(at(inside, Some(inside)), None, "the clock runs, and the certificate is good");
        assert_eq!(at(inside, Some(inside + 3 * 3_600)), None, "set back, to a time inside its dates");
        assert_eq!(at(begins - 3 * 3_600, Some(inside)), not_good, "set back to before it begins");
        assert_eq!(at(begins - 3 * 3_600, None), not_good, "looked at for the first time: the clock was set before it came");
        assert_eq!(at(begins - 30, Some(begins - 30 + CLOCK_SET_BEYOND_SECS + 1)), not_good, "a step of a minute and a second is one");
        assert_eq!(at(ends - 20 * DAY, Some(ends - 20 * DAY)), Some("this start's certificate ends within thirty days"));
        assert_eq!(at(ends + DAY, Some(inside)), Some("this start's certificate ends within thirty days"), "set past its end");
        // A clock that was not set is not asked about, whatever the certificate.
        assert_eq!(stops_for(Some(ends), inside, Some(inside + CLOCK_SET_BEYOND_SECS), |_| panic!("not asked")), None);
        // A certificate the service was given is the same at the next start.
        assert_eq!(stops_for(None, begins - DAY, None, |_| panic!("not asked")), None);
        // Another reason a verifier has (no usage of a swarm's) is not its dates.
        let servers = ca.leaf(&[rcgen::ExtendedKeyUsagePurpose::ServerAuth]);
        assert!(good_at(&servers, crate::tls::test_support::now_secs() as i64));

        // The ticks' looks: the first asks, a clock that runs is not asked
        // about, and a step shows against the steady clock at the next look.
        let good = |at: i64| good_at(&leaf, at);
        let start = Instant::now();
        let after = |secs: u64| start + Duration::from_secs(secs);
        let mut watch = LeafWatch { ends: Some(ends), seen: None };
        assert_eq!(watch.look(begins - DAY, after(0), good), not_good, "the first look asks");
        let mut watch = LeafWatch { ends: Some(ends), seen: None };
        assert_eq!(watch.look(inside, after(0), good), None);
        assert_eq!(watch.look(inside + 10, after(10), |_| panic!("the clock ran: not asked")), None);
        assert_eq!(watch.look(inside + 3_600, after(3_610), |_| panic!("an hour, as the steady clock says: not asked")), None);
        assert_eq!(watch.look(begins - 7_200, after(3_611), good), not_good, "set back to before it begins, at the next look");
        assert_eq!(watch.look(begins - 7_199, after(3_612), |_| panic!("the step was seen once")), None);
        // A certificate that arrives is looked at anew, and one that was given is never asked about.
        assert!(LeafWatch::default().look(begins - DAY, after(0), |_| panic!("not asked")).is_none());
        let source = include_str!("driver.rs");
        assert!(source.contains("self.leaf_watch = LeafWatch { ends, seen: None };"), "a certificate that arrives has not been looked at");
        assert!(source.contains("self.leaf_watch.look((wall_ms() / 1000) as i64, Instant::now(), |at| good_at(leaf, at));"), "and every tick looks");
    }

    /// What a brain holds of what it did not take is bounded, in how many and
    /// in how many bytes, of the work and of the rest each: another member
    /// writes it, and the brain that held all of it is the process that runs
    /// the instance's conversation. The work is not held back by what is not
    /// work: a turn takes that only a few at a time.
    #[test]
    fn what_a_brain_holds_unread_is_bounded_and_work_is_not_held_back_by_the_rest() {
        let of = |seq: u64, size: usize, starts: bool| ToHand { at: (2, seq), starts, size, delivery: move || Delivery { at: Some(EntryRef { author: 2, seq }), ..Delivery::default() } };
        let (down, _taken) = mpsc::channel(4096);
        let mut handed = Handed::new();
        // A thousand findings, then a task: the task is handed over.
        let owed = || (1..=1_000).map(|seq| of(seq, 10, false)).chain([of(1_001, 10, true)]);
        assert_eq!(hands(&down, &mut handed, owed()), Ok(true), "findings wait");
        assert_eq!(handed.iter().filter(|(_, seq)| *seq <= 1_000).count(), HANDED_OF_EACH);
        assert!(handed.contains(&(2, 1_001)) && !handed.contains(&(2, HANDED_OF_EACH as u64 + 1)));
        // Taken ones make room for the next, in their order.
        for seq in 1..=12 {
            handed.remove(&(2, seq));
        }
        assert_eq!(hands(&down, &mut handed, owed().skip(12)), Ok(true));
        assert!(handed.contains(&(2, HANDED_OF_EACH as u64 + 12)) && !handed.contains(&(2, HANDED_OF_EACH as u64 + 13)));

        // By their bytes: large ones a few at a time, one at the least, and
        // none before an earlier one of its sort that waits.
        let mut handed = Handed::new();
        let large = HANDED_BYTES_OF_EACH / 3;
        let owed = [of(1, large, true), of(2, large, true), of(3, large + 3, true), of(4, 10, true), of(5, 10, false)];
        assert_eq!(hands(&down, &mut handed, owed), Ok(true));
        let mut held: Vec<u64> = handed.iter().map(|(_, seq)| *seq).collect();
        held.sort_unstable();
        assert_eq!(held, [1, 2, 5]);
        let mut handed = Handed::new();
        assert_eq!(hands(&down, &mut handed, [of(1, HANDED_BYTES_OF_EACH + 1, true)]), Ok(false), "one is handed whatever its size");
    }

    /// What a brain holds is counted as what it is now. At a leader every
    /// message is work; once the lead passed the same ones start no turn,
    /// and a task of the new leader's is handed over beside them.
    #[test]
    fn what_a_leader_held_is_in_the_way_of_no_task_once_the_lead_passed() {
        let of = |seq: u64, starts: bool| ToHand { at: (2, seq), starts, size: 10, delivery: move || Delivery { at: Some(EntryRef { author: 2, seq }), ..Delivery::default() } };
        let (down, _taken) = mpsc::channel(4096);
        let mut handed = Handed::new();
        assert_eq!(hands(&down, &mut handed, (1..=300).map(|seq| of(seq, true))), Ok(true));
        assert_eq!(handed.len(), HANDED_OF_EACH);
        let as_a_member = (1..=300).map(|seq| of(seq, false)).chain([of(301, true)]);
        assert_eq!(hands(&down, &mut handed, as_a_member), Ok(true));
        assert!(handed.contains(&(2, 301)) && handed.len() == HANDED_OF_EACH + 1);
    }

    /// What is left at the service is counted by its sort, whether something
    /// was handed over or not: a brain that holds all it may is told of what
    /// comes after.
    #[test]
    fn what_a_brain_is_not_handed_is_counted_by_its_sort() {
        let of = |seq: u64, starts: bool| ToHand { at: (2, seq), starts, size: 10, delivery: move || Delivery { at: Some(EntryRef { author: 2, seq }), ..Delivery::default() } };
        let (down, _taken) = mpsc::channel(4096);
        let mut handed = Handed::new();
        let held = HANDED_OF_EACH as u32;
        let findings = |upto: u64| (1..=upto).map(|seq| of(seq, false));
        assert_eq!(hand_owed(&down, &mut handed, findings(256)), Ok([0, 0]));
        // One by one after that: none is handed over, and each is counted.
        assert_eq!(hand_owed(&down, &mut handed, findings(257)), Ok([1, 0]));
        assert_eq!(hand_owed(&down, &mut handed, findings(700)), Ok([700 - held, 0]));
        assert_eq!(handed.len(), HANDED_OF_EACH);
        let tasks = (1_001..=1_300).map(|seq| of(seq, true));
        assert_eq!(hand_owed(&down, &mut handed, findings(700).chain(tasks)), Ok([700 - held, 300 - held]));
    }

    /// Whether some wait here once the brain was handed what it has room for.
    fn hands<F: FnOnce() -> Delivery>(down: &mpsc::Sender<BrainDown>, handed: &mut Handed, owed: impl IntoIterator<Item = ToHand<F>>) -> Result<bool, ()> {
        hand_owed(down, handed, owed).map(|left| left != [0, 0])
    }

    /// A brain is handed what it is owed as its queue has room, in its
    /// order, each delivery once, with places kept for what is no delivery;
    /// a brain whose stream is gone is told from one that has not read yet.
    #[test]
    fn a_brain_that_is_owed_more_than_its_queue_holds_is_handed_it_as_it_reads() {
        let delivery = |seq: u64| Delivery { at: Some(EntryRef { author: 2, seq }), ..Delivery::default() };
        let one = |seq: u64| ToHand { at: (2, seq), starts: true, size: 10, delivery: move || delivery(seq) };
        let owed = |from: u64| (from..=3_000).map(one);
        let seq_of = |down: BrainDown| match down.down {
            Some(brain_down::Down::Delivery(delivery)) => delivery.at.map(|at| at.seq),
            _ => None,
        };
        {
            // A queue that is nearly full: what fits beside the reserve.
            let (down, _taken) = mpsc::channel(BRAIN_QUEUE_RESERVE + 10);
            let mut handed = Handed::new();
            assert_eq!(hands(&down, &mut handed, owed(1)), Ok(true));
            assert_eq!(handed.len(), 10);
        }
        let (down, mut taken) = mpsc::channel(1024);
        let mut handed = Handed::new();
        // The first lot: what a brain holds unread, and the rest waits.
        assert_eq!(hands(&down, &mut handed, owed(1)), Ok(true));
        assert_eq!(handed.len(), HANDED_OF_EACH);
        // A snapshot still fits.
        assert!(down.try_send(BrainDown { down: Some(brain_down::Down::Snapshot(Snapshot::default())) }).is_ok());
        // Nothing is read: nothing more is handed, and nothing twice.
        assert_eq!(hands(&down, &mut handed, owed(1)), Ok(true));
        assert_eq!(handed.len(), HANDED_OF_EACH);
        {
            // With room to spare as well: what was handed and is not
            // acknowledged is still owed, and is handed no second time.
            let (down, mut taken) = mpsc::channel(1024);
            let mut handed = Handed::new();
            let few = || (1..=10).map(one);
            assert_eq!(hands(&down, &mut handed, few()), Ok(false));
            assert_eq!(hands(&down, &mut handed, few()), Ok(false));
            assert_eq!(hands(&down, &mut handed, (1..=12).map(one)), Ok(false));
            let mut read = Vec::new();
            while let Ok(next) = taken.try_recv() {
                read.extend(seq_of(next));
            }
            assert_eq!(read, (1..=12).collect::<Vec<u64>>());
        }
        // The brain reads, acknowledges, and is handed on, until it has all of it in its order.
        let mut read = Vec::new();
        let mut acked = 0;
        for _ in 0..40 {
            while let Ok(next) = taken.try_recv() {
                if let Some(seq) = seq_of(next) {
                    read.push(seq);
                }
            }
            // It acknowledges what it read: the node owes it the rest.
            for seq in &read[acked..] {
                handed.remove(&(2, *seq));
            }
            acked = read.len();
            let waits = hands(&down, &mut handed, owed(acked as u64 + 1)).unwrap();
            if !waits && taken.is_empty() {
                break;
            }
        }
        while let Ok(next) = taken.try_recv() {
            if let Some(seq) = seq_of(next) {
                read.push(seq);
            }
        }
        assert_eq!(read, (1..=3_000).collect::<Vec<u64>>(), "all of it, once, in its order");
        // A stream that is gone is an error: its queue is empty again, and the next delivery finds it shut.
        let (down, taken) = mpsc::channel(1024);
        let mut handed = Handed::new();
        assert_eq!(hands(&down, &mut handed, owed(1)), Ok(true));
        drop(taken);
        assert_eq!(hands(&down, &mut handed, owed(1)), Err(()));
        let (down, taken) = mpsc::channel(1024);
        drop(taken);
        assert_eq!(hands(&down, &mut Handed::new(), owed(1)), Err(()));
        // Nothing owed: nothing waits.
        let (down, _taken) = mpsc::channel(1024);
        assert_eq!(hands(&down, &mut Handed::new(), owed(3_001)), Ok(false));
        // Every place a delivery is handed goes through it.
        let source = include_str!("driver.rs");
        let direct = ["hand_the_brain(brain_down::Down::", "Delivery("].concat();
        assert!(!source.contains(&direct), "no delivery is handed past the queue's rule");
    }

    /// A greeting says who the instance is when its name is one the swarm
    /// takes and its seal is a seal; and each greeting is told to the node.
    #[test]
    fn a_greeting_that_names_the_instance_is_told_to_the_node() {
        let hello = |instance: &str, soul: usize| BrainHello { instance: instance.into(), soul_sha256: vec![7; soul], ..BrainHello::default() };
        assert_eq!(who_the_brain_is(&hello("orrery", 32)), Some(("orrery".to_string(), vec![7; 32])));
        assert_eq!(who_the_brain_is(&hello("two words", 32)), None);
        assert_eq!(who_the_brain_is(&hello("orrery", 31)), None);
        assert_eq!(who_the_brain_is(&hello("", 32)), None);
        let source = include_str!("driver.rs");
        let told = ["node.brain_is", "(instance, soul);"].concat();
        assert_eq!(source.matches(&told).count(), 3, "at a brain's attach, at a greeting that follows it, and by the node's start, which can come after both");
    }

    fn link_local(last: u16, card: u32) -> Endpoint {
        let ip = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5300 + last);
        Endpoint { ip: ip.octets().to_vec(), scope: card, port: 3347 }
    }

    /// The links' socket takes both families, and an IPv4 caller arrives
    /// on it as an IPv4 address mapped into IPv6: it is the IPv4 place,
    /// the one an IPv4 socket would have said.
    #[test]
    fn a_caller_over_ipv4_on_the_listener_is_an_ipv4_place() {
        let mapped: SocketAddr = "[::ffff:192.0.2.7]:40000".parse().unwrap();
        let plain: SocketAddr = "192.0.2.7:40000".parse().unwrap();
        assert_eq!(endpoint_of(mapped), Endpoint { ip: vec![192, 0, 2, 7], scope: 0, port: 40_000 });
        assert_eq!(endpoint_of(mapped), endpoint_of(plain));
        let v6 = SocketAddr::V6(SocketAddrV6::new("fe80::200:5eff:fe00:5301".parse().unwrap(), 40_000, 0, 3));
        assert_eq!(endpoint_of(v6), Endpoint { scope: 3, port: 40_000, ..link_local(1, 0) }, "an IPv6 caller keeps its address and the card it came through");
    }

    /// A link-local place is called on the card it was reached through
    /// last, then on each other card the bus is on over IPv6, and is said
    /// with the card it is reached through; without a card of its own, on
    /// every card the bus is on.
    #[test]
    fn a_link_local_place_is_called_on_the_card_it_was_reached_on_first_and_then_on_every_card_the_bus_is_on() {
        let at = |card: u32| (SocketAddr::V6(SocketAddrV6::new("fe80::200:5eff:fe00:5301".parse().unwrap(), 3347, 0, card)), link_local(1, card));
        assert_eq!(candidates(&link_local(1, 4), &[2, 4, 7]), [at(4), at(2), at(7)]);
        assert_eq!(candidates(&link_local(1, 9), &[2, 4]), [at(9), at(2), at(4)], "a card that is gone is tried first all the same");
        assert_eq!(candidates(&link_local(1, 0), &[2, 4]), [at(2), at(4)], "a place a member told has no card");
        assert_eq!(candidates(&link_local(1, 0), &[]), [], "with the bus on no card over IPv6, nowhere");
    }

    /// Any other place is called as it is, once: an IPv4 address, an IPv6
    /// one that is not link-local. A place that is no address is not
    /// called.
    #[test]
    fn a_place_that_is_not_link_local_is_called_as_it_is() {
        let v4 = Endpoint { ip: vec![192, 0, 2, 7], scope: 0, port: 3347 };
        assert_eq!(candidates(&v4, &[2, 4]), [("192.0.2.7:3347".parse().unwrap(), v4.clone())]);
        let v6 = Endpoint { ip: "2001:db8::7".parse::<Ipv6Addr>().unwrap().octets().to_vec(), scope: 0, port: 3347 };
        assert_eq!(candidates(&v6, &[2, 4]), [("[2001:db8::7]:3347".parse().unwrap(), v6.clone())]);
        assert_eq!(candidates(&Endpoint { ip: vec![192, 0, 2], scope: 0, port: 3347 }, &[2]), []);
        assert_eq!(candidates(&Endpoint { port: 0, ..v4 }, &[2]), []);
    }

    /// Over IPv6 a link is taken on the link's own address alone: a caller
    /// that reached another IPv6 address of this machine (one a network
    /// that hands such addresses out reaches from beyond the link, or its
    /// loopback) is closed. Over IPv4 any address takes it, and a socket
    /// bound to one address by its flag takes what arrives there.
    #[test]
    fn over_ipv6_a_link_is_taken_on_the_links_own_address_alone() {
        let any: IpAddr = Ipv6Addr::UNSPECIFIED.into();
        for (local, taken) in [
            ("192.0.2.5:3347", true),
            ("[::ffff:192.0.2.5]:3347", true),
            ("[fe80::200:5eff:fe00:5305%3]:3347", true),
            ("[2001:db8::5]:3347", false),
            ("[fd00::5]:3347", false),
            ("[::1]:3347", false),
        ] {
            assert_eq!(taken_at(local.parse().unwrap(), any), taken, "{local}");
        }
        assert!(taken_at("[2001:db8::5]:3347".parse().unwrap(), "2001:db8::5".parse().unwrap()), "bound there by the flag");
    }
}
