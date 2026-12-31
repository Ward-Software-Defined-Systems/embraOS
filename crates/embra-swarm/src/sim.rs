//! A simulated network: real [`Member`]s, each with a disk in memory, on a
//! bus and links that lose, delay, repeat and cut what they carry, by a
//! seed. Time is the world's own and moves from one event to the next, so
//! a run of minutes takes milliseconds and the same seed gives the same
//! run.
//!
//! What is checked here is what the members agree on in the end, whatever
//! the network did on the way: one history of terms, the same state, the
//! same verdict on every entry, and nothing a leader settled lost.

use std::collections::{BTreeMap, HashMap};

use prost::Message as _;

use crate::chain::fake::{self, FakeTrust};
use crate::chain::voucher_message;
use crate::charter::test_support::{answer_of, charter_of};
use crate::charter::{CharterView, Sealed};
use crate::crypto::{BusKey, Entropy};
use crate::id::StartId;
use crate::ledger::{self, Head, Own, Seen, Stand, Told};
use crate::log::Entry;
use crate::member::{BrainReport, Event, Identity, LinkId, Member, Out};
use crate::proto::{BrainState, EntryRef, Envelope, Fence, KeyRecord, LinkFrame, SealedCharter, Verdict as Clearance};
use crate::time::{TICK_MS, Time};

pub(crate) const NAMES: [&str; 5] = ["Embra", "Aspen", "Cerulean", "Delta", "Echo"];

/// The wall clock at the world's start: the middle of 2026.
const WALL0: u64 = 1_784_505_600_000;

/// What a simulated machine's attached brain says: it answers, or it says
/// it is away though it is attached (its model calls failed).
fn brain_report(answers: bool) -> BrainReport {
    BrainReport { state: if answers { BrainState::Idle } else { BrainState::Away }, paused: false, turns_this_hour: 0, forming_since_ms: 0 }
}

/// SplitMix64: the run's one source of chance, written here so that no
/// version of a crate changes a run.
#[derive(Clone)]
pub(crate) struct Rng(pub u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `n`.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    pub(crate) fn chance(&mut self, per_mille: u64) -> bool {
        self.below(1000) < per_mille
    }

    fn between(&mut self, range: (u64, u64)) -> u64 {
        range.0 + self.below(range.1.saturating_sub(range.0) + 1)
    }
}

impl Entropy for Rng {
    fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            let bytes = self.next().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

enum What {
    Tick { node: usize, life: u64 },
    Datagram { to: usize, bytes: Vec<u8> },
    Frame { to: usize, link: LinkId, frame: LinkFrame },
    /// A link an end closed is gone, once what that end sent before is out.
    Closed { link: LinkId },
    Synced { node: usize, life: u64, author: usize, seq: u64, envelope: Envelope },
}

/// What a ledger database last heard of another is given up as stale when
/// that one has not answered for this long: a reader's wait, and a little.
const LEDGER_LINK_STALE_MS: u64 = 25_000;

/// The head of a machine's stream at its change `oseq`, as a simulated
/// ledger names it: a stream a machine, a change a number.
pub(crate) fn ledger_head(stream: usize, oseq: u64) -> Head {
    let mut hash = [stream as u8 + 1; ledger::NAME_LEN];
    hash[..8].copy_from_slice(&oseq.to_be_bytes());
    Head { origin: [stream as u8 + 1; ledger::NAME_LEN], oseq, hash }
}

fn ledger_heads(held: &[u64]) -> Vec<Head> {
    held.iter().enumerate().filter(|(_, oseq)| **oseq > 0).map(|(stream, oseq)| ledger_head(stream, *oseq)).collect()
}

fn ledger_numbers(heads: &[Head], machines: usize) -> Vec<u64> {
    let mut numbers = vec![0; machines];
    for head in heads {
        assert_eq!(*head, ledger_head(head.origin[0] as usize - 1, head.oseq), "a head is of a change that was written");
        numbers[head.origin[0] as usize - 1] = head.oseq;
    }
    numbers
}

/// One machine's ledger database, as far as a close needs it: what the
/// vendored database's replication does (`crates/wardsondb/src/replication`),
/// with a stream a machine and a change a number.
#[derive(Clone, Debug, Default)]
pub(crate) struct SimLedger {
    /// Whether the database runs.
    pub(crate) up: bool,
    /// How many changes of each machine's stream are on the disk here.
    pub(crate) held: Vec<u64>,
    /// The label it is frozen under, and what it held when it froze: what
    /// it tells from then on.
    pub(crate) frozen: Option<(String, Vec<u64>)>,
    /// The heads of a seal that waits for its changes, and of one taken.
    pub(crate) sealing: Option<Vec<u64>>,
    pub(crate) sealed: Option<Vec<u64>>,
    /// What the seal that was asked of it says of itself.
    pub(crate) statement: Option<crate::proto::LedgerStatement>,
    /// What a seal set aside: the stream and the change's number.
    pub(crate) discarded: Vec<(usize, u64)>,
    /// The statement of each other database's seal, as this one read it.
    link_seals: Vec<Option<crate::proto::LedgerStatement>>,
    /// What each machine's database told this one when it last answered,
    /// and when that was.
    links: Vec<Option<(Told, u64)>>,
    /// The most this database ever told of each stream.
    pub(crate) told_most: Vec<u64>,
    /// How often it was thawed, and under which labels it was frozen.
    pub(crate) thaws: u64,
    pub(crate) labels: Vec<String>,
}

impl SimLedger {
    fn new(machines: usize) -> Self {
        Self { up: true, held: vec![0; machines], links: vec![None; machines], link_seals: vec![None; machines], told_most: vec![0; machines], ..Self::default() }
    }

    /// What it tells as held: the seal's heads once it is sealed, what it
    /// froze with while it is frozen, what is on its disk otherwise.
    fn tells(&self) -> &[u64] {
        match (&self.sealed, &self.frozen) {
            (Some(heads), _) => heads,
            (None, Some((_, pin))) => pin,
            (None, None) => &self.held,
        }
    }

    fn told(&self) -> Told {
        Told { frozen: self.frozen.as_ref().map(|(label, _)| label.clone()), heads: ledger_heads(self.tells()) }
    }

    fn own(&self) -> Own {
        Own {
            frozen: self.frozen.as_ref().map(|(label, _)| label.clone()),
            heads: ledger_heads(&self.held),
            seal: self.sealed.as_ref().or(self.sealing.as_ref()).map(|heads| ledger_heads(heads)),
            unsure: false,
        }
    }

    /// Whether it takes a record of its own machine.
    pub(crate) fn takes_records(&self) -> bool {
        self.up && self.frozen.is_none() && self.sealing.is_none() && self.sealed.is_none()
    }

    fn freeze(&mut self, label: &str) {
        let so_already = self.frozen.as_ref().is_some_and(|(under, _)| under == label);
        if self.sealed.is_none() && self.sealing.is_none() && !so_already {
            self.frozen = Some((label.to_string(), self.held.clone()));
            self.labels.push(label.to_string());
        }
    }

    fn thaw(&mut self) {
        assert!(self.sealed.is_none(), "a sealed ledger is not thawed");
        if self.frozen.is_some() || self.sealing.is_some() {
            self.thaws += 1;
        }
        self.frozen = None;
        self.sealing = None;
        self.statement = None;
    }

    fn seal(&mut self, heads: Vec<u64>, statement: crate::proto::LedgerStatement) {
        if let Some(sealed) = &self.sealed {
            assert_eq!(*sealed, heads, "a sealed ledger is sealed with no other seal");
            return;
        }
        if self.frozen.is_none() {
            self.frozen = Some((String::new(), self.held.clone()));
        }
        self.sealing = Some(heads);
        self.statement = Some(statement);
        self.complete();
    }

    /// The statement of a seal this machine's service is to be shown: its
    /// own database's, or one another database told it.
    fn shows(&self) -> Option<crate::proto::LedgerStatement> {
        self.statement.clone().or_else(|| self.link_seals.iter().flatten().next().cloned())
    }

    /// A seal that waits is taken once every change it names is here:
    /// what lies past its heads is set aside.
    fn complete(&mut self) {
        let Some(heads) = self.sealing.clone().filter(|heads| heads.iter().zip(&self.held).all(|(named, held)| held >= named)) else { return };
        for (stream, named) in heads.iter().enumerate() {
            for oseq in named + 1..=self.held[stream] {
                self.discarded.push((stream, oseq));
            }
            self.held[stream] = *named;
        }
        self.sealing = None;
        self.sealed = Some(heads);
    }

    /// Reads a page of another database's journal: what that one tells,
    /// and the changes it holds that this one lacks, `page` of a stream at
    /// most, but what a seal that waits here does not name. A sealed one
    /// takes nothing.
    fn pull(&mut self, from: usize, source: &SimLedger, now: u64, page: u64) {
        self.links[from] = Some((source.told(), now));
        self.link_seals[from] = source.statement.clone().filter(|_| source.sealed.is_some());
        if self.sealed.is_some() {
            return;
        }
        for stream in 0..self.held.len() {
            let upto = match &self.sealing {
                Some(heads) => source.held[stream].min(heads[stream]),
                None => source.held[stream],
            };
            self.held[stream] = self.held[stream].max(upto.min(self.held[stream].saturating_add(page)));
        }
        self.complete();
    }
}

/// One machine: the member while its service runs, and what outlives it.
pub(crate) struct Node {
    pub(crate) member: Option<Member>,
    /// What is on disk, by author.
    pub(crate) disk: Vec<Vec<Envelope>>,
    /// What the store was handed and has not synced.
    unsynced: Vec<(usize, Envelope)>,
    /// What the brain acknowledged: kept by the store.
    pub(crate) acked: Vec<EntryRef>,
    /// How far the leader's log was settled as this machine knew it, with
    /// the term: kept by the store, as the node hands it over.
    pub(crate) kept: Option<(u64, u64)>,
    /// How far this machine's wall clock is from the world's, in
    /// milliseconds: two machines' clocks are rarely one.
    pub(crate) skew: i64,
    /// Its swarm directory was lost: the next start takes the epoch back
    /// and reads its own log from its peers, and so does every start until
    /// the member says it is back.
    pub(crate) lost: bool,
    /// How often the service was started.
    pub(crate) life: u64,
    /// Whether the brain is attached while the service runs.
    pub(crate) brain: bool,
    /// Its attached brain answers, or says it is away: its model calls
    /// failed.
    pub(crate) answers: bool,
    /// Whether the brain acknowledges what it is handed at once.
    pub(crate) acks: bool,
    pub(crate) delivered: Vec<Entry>,
    pub(crate) withdrawn: Vec<EntryRef>,
    pub(crate) events: Vec<Event>,
    /// Its ledger database, where its service keeps one: a program of its
    /// own, which runs on when the service stops.
    pub(crate) ledger: Option<SimLedger>,
}

pub(crate) struct World {
    pub(crate) sealed: Sealed,
    pub(crate) nodes: Vec<Node>,
    pub(crate) now: u64,
    queue: BTreeMap<(u64, u64), What>,
    queued: u64,
    rng: Rng,
    seed: u64,
    links: BTreeMap<LinkId, (usize, usize)>,
    next_link: LinkId,
    /// When the last frame of a link's direction arrives: a link keeps
    /// its order.
    link_clock: HashMap<(LinkId, usize), u64>,
    sync_clock: Vec<u64>,
    /// How long a machine's store takes to put an entry on disk, in
    /// milliseconds: from, to.
    pub(crate) sync: (u64, u64),
    /// `bus_reach[a][b]`: what `a` sends on the bus arrives at `b`.
    bus_reach: Vec<Vec<bool>>,
    /// `link_reach[a][b]`: `a` and `b` can hold a link.
    link_reach: Vec<Vec<bool>>,
    /// Whether there is a bus at all.
    pub(crate) bus: bool,
    /// Of a thousand datagrams, how many the bus loses, and how many it
    /// carries twice.
    pub(crate) loss: u64,
    pub(crate) twice: u64,
    /// How long the network takes, in milliseconds: at least and at most.
    pub(crate) delay: (u64, u64),
    pub(crate) largest_datagram: usize,
    /// Every datagram sent, with its sender, while `record` is on.
    pub(crate) record: bool,
    pub(crate) datagrams: Vec<(usize, Vec<u8>)>,
    /// How many times a member asked another for entries of a log.
    pub(crate) fetches: u64,
    /// A ledger database reads each other one every so many ticks, and
    /// so many changes of a stream at a time.
    pub(crate) ledger_every: u64,
    pub(crate) ledger_page: u64,
}

/// The charter of `machines` machines, all of which accepted, the first
/// leading.
pub(crate) fn sealed_of(machines: usize) -> Sealed {
    let view = CharterView::read(&charter_of(&NAMES[..machines]).encode_to_vec(), &FakeTrust).unwrap();
    let acceptances = (0..machines).map(|member| answer_of(&view, member, true, Clearance::Allow)).collect();
    Sealed::read(&SealedCharter { charter: view.bytes.clone(), acceptances, set: None }, &FakeTrust).unwrap()
}

impl World {
    /// `machines` instances in one epoch on a network that loses nothing,
    /// all started at once with their brains attached.
    pub(crate) fn new(seed: u64, machines: usize) -> Self {
        Self::made(seed, machines, &vec![false; machines])
    }

    /// As [`World::new`], with a ledger database beside every machine's
    /// service.
    pub(crate) fn with_ledgers(seed: u64, machines: usize) -> Self {
        Self::made(seed, machines, &vec![true; machines])
    }

    /// As [`World::new`], with a ledger database beside the service of
    /// each machine `ledgers` names.
    pub(crate) fn made(seed: u64, machines: usize, ledgers: &[bool]) -> Self {
        let mut world = Self {
            sealed: sealed_of(machines),
            nodes: (0..machines)
                .map(|node| Node {
                    member: None,
                    disk: vec![Vec::new(); machines],
                    unsynced: Vec::new(),
                    acked: Vec::new(),
                    kept: None,
                    skew: 0,
                    lost: false,
                    life: 0,
                    brain: true,
                    answers: true,
                    acks: true,
                    delivered: Vec::new(),
                    withdrawn: Vec::new(),
                    events: Vec::new(),
                    ledger: ledgers[node].then(|| SimLedger::new(machines)),
                })
                .collect(),
            now: 0,
            queue: BTreeMap::new(),
            queued: 0,
            rng: Rng(seed),
            seed,
            links: BTreeMap::new(),
            next_link: 1,
            link_clock: HashMap::new(),
            sync_clock: vec![0; machines],
            sync: (1, 3),
            bus_reach: vec![vec![true; machines]; machines],
            link_reach: vec![vec![true; machines]; machines],
            bus: true,
            loss: 0,
            twice: 0,
            delay: (1, 5),
            largest_datagram: 0,
            record: false,
            datagrams: Vec::new(),
            fetches: 0,
            ledger_every: 1,
            ledger_page: u64::MAX,
        };
        for node in 0..machines {
            world.start(node);
        }
        world
    }

    pub(crate) fn machines(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn wall(&self) -> u64 {
        WALL0 + self.now
    }

    pub(crate) fn time(&self) -> Time {
        Time(self.now)
    }

    fn schedule(&mut self, at: u64, what: What) {
        self.queued += 1;
        self.queue.insert((at, self.queued), what);
    }

    pub(crate) fn is_up(&self, node: usize) -> bool {
        self.nodes[node].member.is_some()
    }

    /// The member of a machine whose service runs.
    pub(crate) fn member(&self, node: usize) -> &Member {
        self.nodes[node].member.as_ref().expect("the service runs")
    }

    /// Starts a machine's service: a new start, with what is on its disk.
    pub(crate) fn start(&mut self, node: usize) {
        assert!(!self.is_up(node), "the service runs already");
        let life = self.nodes[node].life + 1;
        self.nodes[node].life = life;
        let name = self.sealed.view.name(node).to_string();
        let start = (node as u64 + 1) * 1_000_000 + life;
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&start.to_le_bytes());
        seed[8..16].copy_from_slice(&self.seed.to_le_bytes());
        let bus = BusKey::from_seed(&seed);
        let leaf = fake::leaf(&name, start);
        let key = KeyRecord {
            start_id: start,
            bus_public_key: bus.public().to_vec(),
            voucher: fake::sign(&leaf, &voucher_message(&self.sealed.view.epoch, StartId(start), &bus.public())),
            leaf_certificate: leaf,
            charter_sha256: self.sealed.view.sha256.to_vec(),
        };
        let identity = Identity { member: node, start: StartId(start), bus, key };
        let entropy = Rng(self.seed ^ start.wrapping_mul(0x5851_F42D_4C95_7F2D));
        let mut member =
            Member::new(self.sealed.clone(), identity, self.nodes[node].disk.clone(), &self.nodes[node].acked, self.nodes[node].lost, Box::new(FakeTrust), Box::new(entropy));
        if self.nodes[node].brain {
            member.set_brain(Some(brain_report(self.nodes[node].answers)));
        }
        if self.nodes[node].ledger.is_some() {
            member.with_ledger();
        }
        // A start takes up what its store kept of what is settled.
        let mut outs = Vec::new();
        if let Some((term, mark)) = self.nodes[node].kept {
            member.keep_settled(term, mark, self.time(), &mut outs);
        }
        self.nodes[node].member = Some(member);
        self.act(node, outs);
        self.schedule(self.now, What::Tick { node, life });
    }

    /// Stops a machine's service as a crash does. What its store had not
    /// synced is lost, or is on disk after all (`synced`).
    pub(crate) fn crash(&mut self, node: usize, synced: bool) {
        let unsynced = std::mem::take(&mut self.nodes[node].unsynced);
        if synced {
            for (author, envelope) in unsynced {
                self.nodes[node].disk[author].push(envelope);
            }
        }
        self.nodes[node].member = None;
        self.nodes[node].life += 1;
        let gone: Vec<LinkId> = self.links.iter().filter(|(_, ends)| ends.0 == node || ends.1 == node).map(|(id, _)| *id).collect();
        for id in gone {
            self.drop_link(id);
        }
    }

    /// Stops a machine as a crash does, and takes its swarm directory with
    /// it: its logs, what its brain acknowledged, what it knew settled. The
    /// sealed charter is what its peers hand back (the node's work); the
    /// next start reads its own log from them.
    pub(crate) fn lose(&mut self, node: usize) {
        self.crash(node, false);
        let machines = self.machines();
        let lost = &mut self.nodes[node];
        lost.disk = vec![Vec::new(); machines];
        lost.acked.clear();
        lost.kept = None;
        lost.lost = true;
    }

    /// Attaches or detaches a machine's brain.
    pub(crate) fn set_brain(&mut self, node: usize, attached: bool) {
        self.set_brain_answering(node, attached, true);
    }

    /// The machine's brain: attached or away, and an attached one answers
    /// or says it does not (its model calls failed: it says it is away
    /// though it is attached).
    pub(crate) fn set_brain_answering(&mut self, node: usize, attached: bool, answers: bool) {
        self.nodes[node].brain = attached;
        self.nodes[node].answers = answers;
        if let Some(member) = self.nodes[node].member.as_mut() {
            member.set_brain(attached.then_some(brain_report(answers)));
        }
    }

    // ----- the network

    fn drop_link(&mut self, id: LinkId) {
        if let Some((a, b)) = self.links.remove(&id) {
            for end in [a, b] {
                if let Some(member) = self.nodes[end].member.as_mut() {
                    member.link_down(id);
                }
            }
        }
    }

    fn drop_links_that_cannot_be(&mut self) {
        let gone: Vec<LinkId> =
            self.links.iter().filter(|(_, (a, b))| !self.link_reach[*a][*b] || !self.link_reach[*b][*a]).map(|(id, _)| *id).collect();
        for id in gone {
            self.drop_link(id);
        }
    }

    /// Nothing passes between `a` and `b`, on the bus or on a link.
    pub(crate) fn cut(&mut self, a: usize, b: usize) {
        self.cut_bus(a, b);
        self.cut_link(a, b);
    }

    pub(crate) fn cut_bus(&mut self, a: usize, b: usize) {
        self.bus_reach[a][b] = false;
        self.bus_reach[b][a] = false;
    }

    pub(crate) fn cut_link(&mut self, a: usize, b: usize) {
        self.link_reach[a][b] = false;
        self.link_reach[b][a] = false;
        self.drop_links_that_cannot_be();
    }

    /// What `from` sends on the bus no longer arrives at `to`; the other
    /// direction stays.
    pub(crate) fn cut_bus_one_way(&mut self, from: usize, to: usize) {
        self.bus_reach[from][to] = false;
    }

    pub(crate) fn heal(&mut self, a: usize, b: usize) {
        for reach in [&mut self.bus_reach, &mut self.link_reach] {
            reach[a][b] = true;
            reach[b][a] = true;
        }
    }

    pub(crate) fn heal_all(&mut self) {
        for a in 0..self.machines() {
            for b in 0..self.machines() {
                self.heal(a, b);
            }
        }
    }

    /// Cuts `node` off from every other machine.
    pub(crate) fn isolate(&mut self, node: usize) {
        for other in (0..self.machines()).filter(|other| *other != node) {
            self.cut(node, other);
        }
    }

    /// The machines of each group reach each other and no machine of
    /// another group.
    pub(crate) fn partition(&mut self, groups: &[&[usize]]) {
        self.heal_all();
        for a in 0..self.machines() {
            for b in 0..a {
                let together = groups.iter().any(|group| group.contains(&a) && group.contains(&b));
                if !together {
                    self.cut(a, b);
                }
            }
        }
    }

    // ----- the run

    /// Does what a member asked for, and what that makes others ask for.
    fn act(&mut self, node: usize, outs: Vec<Out>) {
        let mut todo: Vec<(usize, Out)> = outs.into_iter().map(|out| (node, out)).collect();
        todo.reverse();
        while let Some((node, out)) = todo.pop() {
            match out {
                Out::Datagram(bytes) => {
                    self.largest_datagram = self.largest_datagram.max(bytes.len());
                    if self.record {
                        self.datagrams.push((node, bytes.clone()));
                    }
                    if !self.bus {
                        continue;
                    }
                    for to in (0..self.machines()).filter(|to| *to != node) {
                        if !self.bus_reach[node][to] || self.rng.chance(self.loss) {
                            continue;
                        }
                        let copies = if self.rng.chance(self.twice) { 2 } else { 1 };
                        for _ in 0..copies {
                            let at = self.now + self.rng.between(self.delay);
                            self.schedule(at, What::Datagram { to, bytes: bytes.clone() });
                        }
                    }
                }
                Out::Dial(to) => {
                    let linked = self.links.values().any(|ends| *ends == (node, to) || *ends == (to, node));
                    if linked || !self.is_up(to) || !self.link_reach[node][to] || !self.link_reach[to][node] {
                        continue;
                    }
                    let id = self.next_link;
                    self.next_link += 1;
                    self.links.insert(id, (node, to));
                    let now = self.time();
                    for (end, peer) in [(node, to), (to, node)] {
                        let mut outs = Vec::new();
                        if let Some(member) = self.nodes[end].member.as_mut() {
                            member.link_up(now, id, peer, &mut outs);
                        }
                        todo.extend(outs.into_iter().rev().map(|out| (end, out)));
                    }
                }
                Out::LinkSend { link, frame } => {
                    let Some((a, b)) = self.links.get(&link).copied() else { continue };
                    self.fetches += u64::from(matches!(frame.frame, Some(crate::proto::link_frame::Frame::Fetch(_))));
                    let to = if a == node { b } else { a };
                    let earliest = self.now + self.rng.between(self.delay);
                    let clock = self.link_clock.entry((link, to)).or_insert(0);
                    *clock = earliest.max(*clock);
                    let at = *clock;
                    self.schedule(at, What::Frame { to, link, frame });
                }
                Out::LinkClose { link, .. } => {
                    // The service closes a link once what was sent on it
                    // before is out (`embra-swarmd`'s `LinkCmd::Close`):
                    // what this end sent arrives, and then the link is
                    // gone. A cut and a machine that stops drop it at once
                    // (`drop_link`).
                    let Some((a, b)) = self.links.get(&link).copied() else { continue };
                    let to = if a == node { b } else { a };
                    match self.link_clock.get(&(link, to)).copied().filter(|last| *last > self.now) {
                        Some(last) => self.schedule(last, What::Closed { link }),
                        None => self.drop_link(link),
                    }
                }
                Out::Persist { author, seq, envelope } => {
                    self.nodes[node].unsynced.push((author, envelope.clone()));
                    let at = (self.now + self.rng.between(self.sync)).max(self.sync_clock[node]);
                    self.sync_clock[node] = at;
                    let life = self.nodes[node].life;
                    self.schedule(at, What::Synced { node, life, author, seq, envelope });
                }
                Out::Deliver(entry) => {
                    let at = EntryRef { author: entry.body.author, seq: entry.body.seq };
                    self.nodes[node].delivered.push(entry);
                    if self.nodes[node].acks {
                        self.ack(node, at);
                    }
                }
                Out::Withdrawn(at) => self.nodes[node].withdrawn.push(at),
                Out::Ledger(stand) => {
                    let machines = self.machines();
                    let Some(ledger) = self.nodes[node].ledger.as_mut().filter(|ledger| ledger.up) else { continue };
                    match stand {
                        Stand::Open => ledger.thaw(),
                        Stand::Frozen(label) => ledger.freeze(&label),
                        Stand::Sealed { heads, statement } => {
                            // What the seal says of itself is read by a
                            // machine that holds the charter alone.
                            let closed = ledger::read_statement(&self.sealed, &FakeTrust, &statement).expect("a seal's statement reads");
                            assert_eq!(closed.heads, heads, "the statement names the heads it is sealed at");
                            ledger.seal(ledger_numbers(&heads, machines), statement);
                        }
                    }
                }
                Out::Event(event) => {
                    if event == Event::Recovered {
                        self.nodes[node].lost = false;
                    }
                    self.nodes[node].events.push(event);
                }
            }
        }
        // The store keeps what is settled when it rose, as the node hands
        // it over (`Do::Settled`).
        for node in &mut self.nodes {
            if let Some(known) = node.member.as_ref().map(Member::settled_known).filter(|known| known.1 > 0)
                && Some(known) > node.kept
            {
                node.kept = Some(known);
            }
        }
    }

    /// The ledger database of `node` reads the others it reaches, each
    /// every `ledger_every` ticks, and the machine's service looks at it.
    fn ledgers_move(&mut self, node: usize) -> Option<Seen> {
        let machines = self.machines();
        let (now, tick) = (self.now, self.now / TICK_MS);
        if self.nodes[node].ledger.as_ref()?.up {
            for from in (0..machines).filter(|from| *from != node) {
                let reaches = self.link_reach[node][from] && self.link_reach[from][node];
                let source = self.nodes[from].ledger.as_ref().filter(|source| source.up && reaches).cloned();
                let ledger = self.nodes[node].ledger.as_mut()?;
                match source {
                    Some(source) if (tick + node as u64 * 7 + from as u64 * 3).is_multiple_of(self.ledger_every.max(1)) => ledger.pull(from, &source, now, self.ledger_page),
                    Some(_) => {}
                    None => {
                        if ledger.links[from].as_ref().is_some_and(|(_, at)| now.saturating_sub(*at) > LEDGER_LINK_STALE_MS) {
                            ledger.links[from] = None;
                        }
                    }
                }
            }
        }
        let ledger = self.nodes[node].ledger.as_mut()?;
        for stream in 0..machines {
            ledger.told_most[stream] = ledger.told_most[stream].max(ledger.tells()[stream]);
        }
        Some(Seen { own: ledger.up.then(|| ledger.own()), members: ledger.links.iter().map(|link| link.as_ref().map(|(told, _)| told.clone())).collect() })
    }

    /// The intelligence of `node` writes a record into the epoch's ledger.
    /// Returns whether its database took it.
    pub(crate) fn record(&mut self, node: usize) -> bool {
        let up = self.is_up(node);
        let Some(ledger) = self.nodes[node].ledger.as_mut().filter(|ledger| up && ledger.takes_records()) else { return false };
        ledger.held[node] += 1;
        true
    }

    pub(crate) fn ledger(&self, node: usize) -> &SimLedger {
        self.nodes[node].ledger.as_ref().expect("the machine keeps a ledger")
    }

    /// The brain of `node` acknowledges an entry it was handed.
    pub(crate) fn ack(&mut self, node: usize, at: EntryRef) {
        self.nodes[node].acked.push(at);
        if let Some(member) = self.nodes[node].member.as_mut() {
            member.ack(at);
        }
    }

    /// Calls a member, and does what it asks for.
    pub(crate) fn with<R>(&mut self, node: usize, call: impl FnOnce(&mut Member, u64, &mut Vec<Out>) -> R) -> R {
        let wall = self.wall();
        let mut outs = Vec::new();
        let result = call(self.nodes[node].member.as_mut().expect("the service runs"), wall, &mut outs);
        self.act(node, outs);
        result
    }

    /// One message of the work from `node`'s intelligence.
    pub(crate) fn send(&mut self, node: usize, kind: &str, to: &[usize], payload: &[u8]) -> Result<EntryRef, String> {
        self.with(node, |member, wall, outs| member.send(wall, kind, to, None, payload.to_vec(), outs))
    }

    /// Hands `node` a datagram as the bus would. Returns whether it was
    /// taken.
    pub(crate) fn inject(&mut self, node: usize, bytes: &[u8]) -> bool {
        let now = self.time();
        self.with(node, |member, _, outs| member.datagram(now, bytes, outs))
    }

    fn step(&mut self) {
        let Some(((at, _), what)) = self.queue.pop_first() else { return };
        self.now = at;
        let (now, wall) = (self.time(), self.wall());
        let mut outs = Vec::new();
        let node = match what {
            What::Tick { node, life } => {
                if self.nodes[node].life != life {
                    return;
                }
                let wall = wall.saturating_add_signed(self.nodes[node].skew);
                let seen = self.ledgers_move(node);
                // A seal's statement is shown to the service of a machine
                // whose own database, or a member's, holds the seal.
                let shown = self.nodes[node].ledger.as_ref().filter(|ledger| ledger.up).and_then(SimLedger::shows);
                let Some(member) = self.nodes[node].member.as_mut() else { return };
                if let Some(seen) = seen {
                    member.ledger_seen(seen);
                }
                if let Some(statement) = shown {
                    let _ = member.end_by_statement(&statement, false, now, &mut outs);
                }
                member.tick(now, wall, &mut outs);
                self.schedule(at + TICK_MS, What::Tick { node, life });
                node
            }
            What::Datagram { to, bytes } => {
                let Some(member) = self.nodes[to].member.as_mut() else { return };
                member.datagram(now, &bytes, &mut outs);
                to
            }
            What::Frame { to, link, frame } => {
                if !self.links.contains_key(&link) {
                    return;
                }
                let Some(member) = self.nodes[to].member.as_mut() else { return };
                member.link_frame(now, link, frame, &mut outs);
                to
            }
            What::Closed { link } => {
                self.drop_link(link);
                return;
            }
            What::Synced { node, life, author, seq, envelope } => {
                if self.nodes[node].life != life {
                    return;
                }
                let place = self.nodes[node].unsynced.iter().position(|(of, held)| *of == author && *held == envelope);
                if let Some(place) = place {
                    self.nodes[node].unsynced.remove(place);
                }
                assert_eq!(self.nodes[node].disk[author].len() as u64 + 1, seq, "a log is stored in its order");
                self.nodes[node].disk[author].push(envelope);
                let Some(member) = self.nodes[node].member.as_mut() else { return };
                member.persisted(now, author, seq, &mut outs);
                node
            }
        };
        self.act(node, outs);
    }

    /// Lets `ms` milliseconds pass.
    pub(crate) fn run(&mut self, ms: u64) {
        let until = self.now + ms;
        while self.queue.first_key_value().is_some_and(|((at, _), _)| *at <= until) {
            self.step();
        }
        self.now = until;
    }

    /// Lets time pass until `done`, for `ms` milliseconds at most. Returns
    /// whether it came about.
    pub(crate) fn run_until(&mut self, ms: u64, mut done: impl FnMut(&World) -> bool) -> bool {
        let until = self.now + ms;
        loop {
            if done(self) {
                return true;
            }
            if !self.queue.first_key_value().is_some_and(|((at, _), _)| *at <= until) {
                self.now = until;
                return done(self);
            }
            self.step();
        }
    }

    // ----- what a test asks

    /// The machines whose service runs.
    pub(crate) fn up(&self) -> Vec<usize> {
        (0..self.machines()).filter(|node| self.is_up(*node)).collect()
    }

    /// The machine that leads, as every running machine has it; `None`
    /// while they differ.
    pub(crate) fn leader(&self) -> Option<usize> {
        let mut leaders = self.up().into_iter().map(|node| (self.member(node).state().term(), self.member(node).state().leader()));
        let first = leaders.next()?;
        leaders.all(|other| other == first).then_some(first.1)
    }

    /// The last verdict `node` reached on an entry: `None` while it has
    /// none, `Some(None)` in effect, `Some(Some(why))` refused.
    pub(crate) fn verdict(&self, node: usize, at: EntryRef) -> Option<Option<String>> {
        self.nodes[node].events.iter().rev().find_map(|event| match event {
            Event::Entry { author, seq, refused, .. } if *author == at.author as usize && *seq == at.seq => Some(refused.clone()),
            _ => None,
        })
    }

    /// Whether `node` was handed the entry.
    pub(crate) fn was_handed(&self, node: usize, at: EntryRef) -> bool {
        self.nodes[node].delivered.iter().any(|entry| entry.body.author == at.author && entry.body.seq == at.seq)
    }

    /// What `node` holds of every other machine's log, as a claim names it.
    pub(crate) fn fences_of(&self, node: usize) -> Vec<Fence> {
        let member = self.member(node);
        (0..self.machines())
            .filter(|of| *of != node)
            .map(|of| {
                let seq = member.heads()[of];
                Fence { author: of as u32, seq, hash: member.entry(of, seq).map(|entry| entry.hash.to_vec()).unwrap_or_default() }
            })
            .collect()
    }

    /// Whether the running machines hold the same logs and have the same
    /// state.
    pub(crate) fn agree(&self) -> bool {
        let up = self.up();
        let Some(first) = up.first() else { return true };
        up.iter().all(|node| self.member(*node).heads() == self.member(*first).heads() && self.member(*node).state() == self.member(*first).state())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame;
    use crate::id::Generation;
    use crate::proto::{Claim, Fence, Frame, Gone, KindDecl, Outcome, Sender};
    use crate::time::{FAILOVER_AFTER_MS, FAILOVER_STEP_MS, FETCH_WAIT_MS, HEARD_WITHIN_MS, LEASE_MS, OWN_LOG_GREETED_MS, OWN_LOG_WAIT_MS, REJOIN_WAIT_MS};

    const FIRST_KEY: Generation = Generation { term: 1, n: 1 };

    /// A world whose members have met, hold the bus's first key and agree.
    fn settled_world(seed: u64, machines: usize) -> World {
        let mut world = World::new(seed, machines);
        let ready = world.run_until(10_000, |world| world.agree() && world.up().iter().all(|node| world.member(*node).sealing() == Some(FIRST_KEY)));
        assert!(ready, "the members meet and the leader gives the bus its first key");
        world
    }

    fn refusal(world: &World, node: usize, at: EntryRef) -> String {
        world.verdict(node, at).flatten().unwrap_or_else(|| panic!("machine {node} refused {at:?}"))
    }

    /// Every member starts with its key, the leader gives the bus its
    /// first key generation once a majority holds the entry that says so,
    /// and from then on the members hear each other on the bus.
    #[test]
    fn the_members_meet_and_the_leader_gives_the_bus_its_first_key() {
        let mut world = settled_world(1, 3);
        assert_eq!(world.leader(), Some(0));
        for node in 0..3 {
            let member = world.member(node);
            assert_eq!(member.heads(), &[2, 1, 1], "the leader's key and its key generation; a key each");
            assert_eq!((member.state().term(), member.state().generation()), (1, FIRST_KEY));
            assert!(!member.state().rekey_owed());
            for other in (0..3).filter(|other| *other != node) {
                assert!(member.hears(other, world.time()), "{node} hears {other}");
                assert!(member.linked_to(other));
            }
        }
        world.run(3_000);
        for node in 0..3 {
            for other in (0..3).filter(|other| *other != node) {
                assert!(world.member(node).heard_on_the_bus(other).is_some(), "{node} hears {other} on the bus");
            }
        }
    }

    /// The leader's task reaches the member it names and nobody else's
    /// intelligence; the member's report reaches the leader. Every member
    /// holds both and has them in effect.
    #[test]
    fn a_task_reaches_the_member_it_names_and_its_report_the_leader() {
        let mut world = settled_world(2, 3);
        let task = world.send(0, frame::TASK, &[1], b"compare the two archives").unwrap();
        world.run(500);
        assert!(world.was_handed(1, task));
        assert!(!world.was_handed(2, task), "it names the second machine alone");
        let report = world.with(1, |member, wall, outs| member.send(wall, frame::REPORT, &[0], Some(task), b"they differ in three places".to_vec(), outs)).unwrap();
        world.run(500);
        assert!(world.was_handed(0, report));
        assert_eq!(world.nodes[0].delivered.last().unwrap().body.re, Some(task));
        for node in 0..3 {
            assert_eq!(world.verdict(node, task), Some(None), "in effect at {node}");
            assert_eq!(world.verdict(node, report), Some(None));
        }
        assert!(world.run_until(3_000, |world| world.agree()));
    }

    /// Work this machine answered is not handed to its brain again, also
    /// when the brain's acknowledgement was lost with a crash between the
    /// answer and it: the answer in its own log says the work is done. Work
    /// it read and did not answer is handed again.
    #[test]
    fn work_this_machine_answered_is_not_handed_to_its_brain_again() {
        let mut world = settled_world(34, 3);
        world.nodes[1].acks = false;
        let answered = world.send(0, frame::TASK, &[1], b"compare the two archives").unwrap();
        let read = world.send(0, frame::TASK, &[1], b"list the third archive").unwrap();
        world.run(500);
        assert!(world.was_handed(1, answered) && world.was_handed(1, read));
        world.with(1, |member, wall, outs| member.send(wall, frame::REPORT, &[0], Some(answered), b"they differ in three places".to_vec(), outs)).unwrap();
        world.run(500);
        world.crash(1, true);
        world.nodes[1].delivered.clear();
        world.start(1);
        world.run(8_000);
        let handed: Vec<EntryRef> = world.nodes[1].delivered.iter().map(|entry| EntryRef { author: entry.body.author, seq: entry.body.seq }).collect();
        assert_eq!(handed, [read], "the work it read and did not answer, and not the work it answered");
        assert!(world.member(1).owed().all(|entry| (entry.body.author, entry.body.seq) != (answered.author, answered.seq)));
        assert!(world.run_until(3_000, |world| world.agree()));
    }

    /// Work is answered by this machine's own answer alone: a finding of
    /// its own that names the work answers nothing, and neither does
    /// another member's answer to work that is addressed to both. After a
    /// crash the work is handed again.
    #[test]
    fn work_answered_with_a_finding_or_by_another_member_is_still_owed() {
        let mut world = settled_world(35, 3);
        world.nodes[1].acks = false;
        let poll = world.send(0, frame::POLL, &[], b"what part do you take?").unwrap();
        world.run(500);
        assert!(world.was_handed(1, poll) && world.was_handed(2, poll));
        world.with(2, |member, wall, outs| member.send(wall, frame::ANSWER, &[0], Some(poll), b"the second archive".to_vec(), outs)).unwrap();
        world.with(1, |member, wall, outs| member.send(wall, frame::FINDING, &[], Some(poll), b"the second archive is larger".to_vec(), outs)).unwrap();
        world.run(500);
        world.crash(1, true);
        world.nodes[1].delivered.clear();
        world.start(1);
        world.run(8_000);
        assert!(world.nodes[1].delivered.iter().any(|entry| (entry.body.author, entry.body.seq) == (poll.author, poll.seq)), "neither its own finding nor another member's answer answers it here");
    }

    // ----- a machine that lost its swarm directory

    fn no_two_histories(world: &World) {
        for node in world.up() {
            for author in 0..world.machines() {
                assert!(!world.member(node).is_forked(author), "machine {author} has two histories at {node}");
            }
        }
    }

    /// A machine whose swarm directory is gone takes its epoch back: it
    /// reads its own log from its peers, writes nothing before (a second
    /// entry at a place its peers hold one would stop it for good), and
    /// writes its start's key after its old entries once it is back.
    #[test]
    fn a_machine_that_lost_its_directory_reads_its_own_log_from_its_peers_before_it_writes() {
        let mut world = settled_world(36, 3);
        world.send(1, frame::FINDING, &[], b"what the first archive holds").unwrap();
        world.send(1, frame::FINDING, &[], b"what the second archive holds").unwrap();
        world.run(1_000);
        let held = world.member(0).heads()[1];
        let old: Vec<[u8; 32]> = (1..=held).map(|seq| world.member(0).entry(1, seq).unwrap().hash).collect();
        world.lose(1);
        world.start(1);
        assert!(world.member(1).is_recovering());
        assert_eq!(world.member(1).heads()[1], 0, "nothing of its own on its disk");
        assert!(world.send(1, frame::FINDING, &[], b"too soon").unwrap_err().contains("reads its own log back"));
        assert!(world.run_until(REJOIN_WAIT_MS - 1_000, |world| !world.member(1).is_recovering()), "it is back before the wait: every member greeted it");
        assert!(world.nodes[1].events.contains(&Event::Recovered));
        assert!(world.run_until(3_000, |world| world.member(1).heads()[1] > held), "it wrote its key after its old entries");
        for (seq, hash) in (1..=held).zip(&old) {
            assert_eq!(world.member(1).entry(1, seq).unwrap().hash, *hash, "its own entry {seq} is the one its peers hold");
        }
        assert_eq!(world.member(1).entry(1, held + 1).unwrap().body.kind, frame::KEY);
        world.send(1, frame::FINDING, &[], b"back at work").unwrap();
        assert!(world.run_until(5_000, |world| world.agree()));
        no_two_histories(&world);
    }

    /// A recovering start that hears no member writes nothing, however long
    /// it waits: a wait alone never makes it whole.
    #[test]
    fn a_recovered_start_that_hears_nobody_writes_nothing_however_long_it_waits() {
        let mut world = settled_world(37, 3);
        world.lose(1);
        world.isolate(1);
        world.start(1);
        world.run(60_000);
        assert!(world.member(1).is_recovering());
        assert_eq!(world.member(1).heads()[1], 0);
        assert!(world.nodes[1].disk[1].is_empty(), "nothing of its own was written");
        world.heal_all();
        assert!(world.run_until(15_000, |world| !world.member(1).is_recovering()));
        assert!(world.run_until(5_000, |world| world.agree()));
        no_two_histories(&world);
    }

    /// A machine that lost its directory and reaches a member that holds
    /// less of its log than another waits for that other. The member it
    /// reaches knows of the entries it lacks and asks the machine itself
    /// for them: that ask is how far the machine's log goes. It sends no
    /// pulse while it waits, and nobody counts it.
    #[test]
    fn a_recovered_start_waits_for_the_member_that_holds_more_of_its_log_than_the_one_it_hears() {
        let mut world = settled_world(38, 3);
        // The third machine hears the leader, and nothing of the second's newest entries reaches it.
        world.cut_link(0, 2);
        world.cut_link(1, 2);
        world.cut_bus_one_way(1, 2);
        world.send(1, frame::FINDING, &[], b"what the first archive holds").unwrap();
        world.send(1, frame::FINDING, &[], b"what the second archive holds").unwrap();
        world.run(2_000);
        let (more, less) = (world.member(0).heads()[1], world.member(2).heads()[1]);
        assert!(less < more, "the third machine lacks the newest entries: {less} of {more}");
        // The second machine loses its directory, and comes back reaching the third alone.
        world.lose(1);
        world.heal(1, 2);
        world.cut(0, 1);
        world.start(1);
        world.run(20_000);
        assert!(world.member(1).is_recovering(), "it waits for its entries the third machine knows of and does not hold");
        assert_eq!(world.member(1).heads()[1], less);
        assert!(!world.member(2).hears(1, world.time()), "silent while it reads: no pulse");
        world.heal_all();
        assert!(world.run_until(15_000, |world| !world.member(1).is_recovering()));
        // The third machine has the entries of the leader by now, which it
        // asks at once: the machines agree before the key of this start is
        // on its disk, so that is waited for as well.
        assert!(world.run_until(5_000, |world| world.agree() && world.member(1).heads()[1] > more), "its whole log, then the key of this start");
        no_two_histories(&world);
    }

    /// A machine the leader removed, and that knows it, still greets a
    /// machine that calls it, and sends no pulse: it stands for none of
    /// the epoch's members, and a recovering start that reaches it alone
    /// is not made whole by its word.
    #[test]
    fn a_machine_the_leader_removed_does_not_stand_for_the_epochs_members() {
        let mut world = settled_world(39, 3);
        world.with(0, |member, _, _| member.expel(2, "enough")).unwrap();
        assert!(world.run_until(10_000, |world| !world.member(2).state().current().is_member(2)), "the third machine knows it was removed");
        assert!(world.run_until(10_000, |world| !world.member(1).state().current().is_member(2)), "and so does the second");
        // The second machine's last entry is written under the removal: once its log is back it applies it.
        world.send(1, frame::FINDING, &[], b"after the removal").unwrap();
        world.run(1_000);
        let before = world.member(2).pulse_of(1).map(|pulse| pulse.start_id);
        world.lose(1);
        world.cut(0, 1);
        world.start(1);
        world.run(30_000);
        assert!(world.member(1).is_recovering(), "greeted by a machine that is no member, and hearing nobody, it waits");
        assert!(!world.member(1).state().current().is_member(2), "it applied the removal as far as its own last entry names");
        assert_eq!(world.member(2).pulse_of(1).map(|pulse| pulse.start_id), before, "and sent the removed machine no word of it: no pulse while it reads");
        assert_eq!(world.nodes[1].disk[1].len() as u64, world.member(1).heads()[1], "and writes nothing of its own");
        world.heal_all();
        assert!(world.run_until(15_000, |world| !world.member(1).is_recovering()));
        assert!(world.run_until(5_000, |world| world.member(0).heads() == world.member(1).heads()));
        no_two_histories(&world);
    }

    /// While a start reads its own log back it sends no pulse: no member
    /// takes one of its new start, and the leader counts nothing of it.
    /// Once it is back, it is heard.
    #[test]
    fn a_recovered_start_sends_no_pulse_and_counts_for_no_leader_until_its_log_is_whole() {
        let mut world = settled_world(45, 3);
        for n in 0..40 {
            world.send(1, frame::FINDING, &[], &vec![b'f'; 3_000 + n]).unwrap();
        }
        world.run(2_000);
        let before = world.member(0).pulse_of(1).map(|pulse| pulse.start_id).expect("its pulse");
        world.lose(1);
        world.record = true;
        world.start(1);
        let mut looked = 0;
        while world.member(1).is_recovering() {
            assert!(world.member(0).pulse_of(1).is_none_or(|pulse| pulse.start_id == before), "no pulse of its new start while it reads");
            assert!(world.member(2).pulse_of(1).is_none_or(|pulse| pulse.start_id == before));
            assert!(world.datagrams.iter().all(|(node, _)| *node != 1), "nothing on the bus: no pulse, and none of the entries it is handed back");
            looked += 1;
            assert!(looked < 400, "it is back within the wait");
            world.run(10);
        }
        assert!(world.run_until(3_000, |world| world.member(0).pulse_of(1).is_some_and(|pulse| pulse.start_id != before) && world.member(0).hears(1, world.time())), "heard once it is back");
        assert!(world.run_until(5_000, |world| world.agree()));
    }

    /// What a machine promised in its own log (that it counts for no
    /// leader of the terms up to one) stands after it lost its directory:
    /// it is worked out again from the entries its peers hand back.
    #[test]
    fn a_recovered_start_keeps_the_promise_its_own_log_holds() {
        let mut world = settled_world(40, 3);
        world.crash(0, true);
        assert!(world.run_until(60_000, |world| world.member(1).leads() && world.member(2).state().term() >= 2), "the next in the order leads");
        let promised = world.member(2).promised();
        assert!(promised >= 1, "it said the leader of term 1 is gone: {promised}");
        world.lose(2);
        world.start(2);
        assert_eq!(world.member(2).promised(), 0, "nothing of its own is on its disk");
        assert!(world.run_until(15_000, |world| !world.member(2).is_recovering()));
        assert_eq!(world.member(2).promised(), promised, "what its own log promises stands");
    }

    /// A recovering start writes under no earlier state than the one its
    /// own last entry was written under: an author's stamps never go back.
    /// Its own log whole, it waits for the leader's log that far.
    #[test]
    fn a_recovered_start_writes_under_no_earlier_state_than_its_own_last_entry_names() {
        let mut world = settled_world(41, 3);
        // The third machine misses what the leader writes from now on, and
        // has no link to fetch it over: what the second machine publishes
        // reaches it on the bus alone.
        world.cut_link(0, 2);
        world.cut_link(1, 2);
        world.cut_bus_one_way(0, 2);
        for n in 0..3 {
            world.send(0, frame::FINDING, &[], format!("the leader's finding {n}").as_bytes()).unwrap();
        }
        let newest = world.member(0).written(0);
        assert!(world.run_until(10_000, |world| world.member(1).state().applied() >= newest), "the second machine takes the leader's newest");
        world.send(1, frame::FINDING, &[], b"written under the leader's newest").unwrap();
        world.run(1_000);
        let head = world.member(1).heads()[1];
        let last = world.member(1).entry(1, head).unwrap();
        let under = (last.body.term, last.body.leader_seq);
        assert!(world.member(2).heads()[0] < under.1, "the third machine lacks the leader's newest");
        assert_eq!(world.member(2).heads()[1], head, "and holds the second machine's log whole");
        world.lose(1);
        world.heal(1, 2);
        world.cut(0, 1);
        world.start(1);
        world.run(20_000);
        assert!(world.member(1).is_recovering(), "its own log is whole, and its state is behind the one its last entry was written under");
        assert_eq!(world.member(1).heads()[1], head, "and it wrote nothing");
        world.heal_all();
        assert!(world.run_until(15_000, |world| !world.member(1).is_recovering()));
        assert!(world.run_until(3_000, |world| world.member(1).heads()[1] > head));
        let key = world.member(1).entry(1, head + 1).unwrap();
        assert_eq!(key.body.kind, frame::KEY);
        assert!((key.body.term, key.body.leader_seq) >= under, "written under {:?}, its last entry under {under:?}", (key.body.term, key.body.leader_seq));
        no_two_histories(&world);
    }

    /// A recovering start hands its brain the work once its own log is
    /// whole, and then what it did not answer alone: what it answered is
    /// read from its own log, which comes back last.
    #[test]
    fn a_recovered_start_hands_its_brain_what_it_did_not_answer_once_its_log_is_whole() {
        let mut world = settled_world(42, 3);
        let answered = world.send(0, frame::TASK, &[1], b"compare the two archives").unwrap();
        let read = world.send(0, frame::TASK, &[1], b"list the third archive").unwrap();
        world.run(500);
        for n in 0..200 {
            world.send(1, frame::FINDING, &[], &vec![b'f'; 3_000 + n]).unwrap();
        }
        world.with(1, |member, wall, outs| member.send(wall, frame::REPORT, &[0], Some(answered), b"they differ in three places".to_vec(), outs)).unwrap();
        world.run(3_000);
        world.lose(1);
        world.nodes[1].delivered.clear();
        world.start(1);
        while world.member(1).is_recovering() {
            assert!(world.nodes[1].delivered.is_empty(), "nothing is handed while it reads");
            world.run(10);
        }
        world.run(1_000);
        let handed: Vec<EntryRef> = world.nodes[1].delivered.iter().map(|entry| EntryRef { author: entry.body.author, seq: entry.body.seq }).collect();
        assert_eq!(handed, [read], "what it did not answer; not what it answered");
    }

    /// Two machines that lost their directories at once both come back
    /// from the one that kept its own.
    #[test]
    fn two_machines_that_lost_their_directories_at_once_both_come_back() {
        let mut world = settled_world(43, 3);
        world.send(1, frame::FINDING, &[], b"one").unwrap();
        world.send(2, frame::FINDING, &[], b"two").unwrap();
        world.run(1_000);
        world.lose(1);
        world.lose(2);
        world.start(1);
        world.start(2);
        assert!(world.run_until(20_000, |world| !world.member(1).is_recovering() && !world.member(2).is_recovering()));
        assert!(world.run_until(10_000, |world| world.agree()));
        no_two_histories(&world);
    }

    /// A recovering start is back once its own log is on its disk, not in
    /// its memory alone: a machine stopped right after it is back starts
    /// with that log, and writes its key after it even where it reaches
    /// nobody. (Its own last entry here is its key, written under the
    /// charter: the state it names asks for nothing more.)
    #[test]
    fn a_recovered_start_is_back_once_its_own_log_is_on_its_disk() {
        let mut world = settled_world(53, 3);
        assert_eq!(world.member(1).entry(1, world.member(1).heads()[1]).map(|entry| entry.body.kind.clone()).as_deref(), Some(frame::KEY));
        // Its store is slow from now on: an entry is on disk seconds after it is written, later than the
        // first pulse the start hears.
        world.sync = (3_000, 4_000);
        world.lose(1);
        world.start(1);
        assert!(world.run_until(20_000, |world| world.nodes[1].events.contains(&Event::Recovered)), "it is back");
        world.crash(1, false);
        world.isolate(1);
        world.start(1);
        world.run(8_000);
        world.heal_all();
        world.run(10_000);
        assert!((0..3).all(|node| !world.member(node).is_forked(1)), "its key came after its own log, which it held on disk");
        assert!(world.run_until(10_000, |world| world.agree()));
    }

    /// A recovering start takes the state its own last entry was written
    /// under as soon as it holds the leader's log that far, without hearing
    /// that it is settled: it applied that state before it was lost. With
    /// the leader out of reach and the other member never told, it would
    /// wait for a word nobody can give, and the epoch with it.
    #[test]
    fn a_recovered_start_takes_the_state_its_last_entry_names_without_hearing_it_settled() {
        let mut world = settled_world(54, 3);
        // The third machine hears the leader in no way: what it knows of the leader's log comes from the second.
        world.cut(0, 2);
        for n in 0..3 {
            world.send(0, frame::FINDING, &[], format!("the leader's finding {n}").as_bytes()).unwrap();
        }
        let newest = world.member(0).written(0);
        assert!(world.run_until(10_000, |world| world.member(1).state().applied() >= newest), "the second machine applies the leader's newest");
        world.send(1, frame::FINDING, &[], b"written under the leader's newest").unwrap();
        let own = world.member(1).written(1);
        assert!(world.run_until(500, |world| world.member(2).heads()[1] == own && world.member(2).heads()[0] >= newest), "the third machine holds it, and the leader's log that far");
        assert!(world.member(2).settled_known().1 < newest, "and was not told yet that the leader's log is settled that far");
        // The leader goes out of reach, and the second machine loses its directory before its next pulse.
        world.isolate(0);
        world.lose(1);
        world.start(1);
        assert!(world.run_until(15_000, |world| !world.member(1).is_recovering()), "it is back: its own entry says how far the leader's log is settled");
        assert!(world.member(1).state().applied() >= newest);
    }

    /// The one case a recovering start cannot tell: its newest entry
    /// reached a member it cannot reach, and nobody it hears knows of it.
    /// After the wait it writes where that member holds another entry. The
    /// first link between the two shows them the two histories, every
    /// member finds them, and they stop that one machine and nothing else.
    /// A restored backup meets the same.
    #[test]
    fn the_one_case_a_recovered_start_cannot_tell_stops_that_machine_and_no_other() {
        let mut world = settled_world(44, 3);
        world.cut(0, 2);
        world.cut(1, 2);
        world.send(1, frame::FINDING, &[], b"held by the leader alone").unwrap();
        world.run(1_000);
        assert!(world.member(0).heads()[1] > world.member(2).heads()[1]);
        world.lose(1);
        world.heal(1, 2);
        world.cut(0, 1);
        world.start(1);
        assert!(world.run_until(20_000, |world| !world.member(1).is_recovering()), "it hears a member, and nobody it hears knows more of its log");
        world.run(2_000);
        world.heal_all();
        assert!(world.run_until(20_000, |world| (0..3).all(|node| world.member(node).is_forked(1))), "every member finds the two histories, and the machine itself");
        assert!(world.send(1, frame::FINDING, &[], b"no more").unwrap_err().contains("two histories"));
        let goes_on = world.send(0, frame::FINDING, &[], b"the epoch goes on").unwrap();
        assert!(world.run_until(5_000, |world| world.verdict(2, goes_on) == Some(None)), "and the others go on");
    }

    /// Only the term's leader sends a task: one from another member is
    /// refused where it is sent, and one that a misbehaving service wrote
    /// all the same is stored by every member, refused by each, and handed
    /// to nobody's intelligence.
    #[test]
    fn a_task_from_a_member_that_is_not_the_leader_is_refused() {
        let mut world = settled_world(3, 3);
        assert_eq!(world.send(1, frame::TASK, &[2], b"do this").unwrap_err(), "the kind \"task\" is the leader's, and this instance does not lead");

        let crafted = world.with(1, |member, wall, outs| member.write_unchecked(frame::TASK, &[2], b"do this".to_vec(), wall, outs)).unwrap();
        world.run(500);
        for node in 0..3 {
            assert_eq!(world.member(node).heads()[1], crafted.seq, "stored at {node}: the chain needs it");
            assert_eq!(refusal(&world, node, crafted), "the kind \"task\" is the leader's, and its author did not lead term 1");
        }
        assert!(!world.was_handed(2, crafted));
        // The service's own kinds are not the intelligence's to send.
        assert_eq!(world.send(0, frame::REKEY, &[], b"").unwrap_err(), "the kind \"rekey\" is the service's own, and no message of the work");
        assert_eq!(world.send(1, frame::CLAIM, &[], b"").unwrap_err(), "the kind \"claim\" is the service's own, and no message of the work");
    }

    /// A kind the frame does not declare is refused where it is sent, and
    /// by every member when a service wrote it all the same. Once the
    /// leader ratified a frame that declares it, any member sends it.
    #[test]
    fn an_envelope_of_a_kind_the_frame_does_not_declare_is_refused() {
        let mut world = settled_world(4, 3);
        assert_eq!(world.send(1, "challenge", &[], b"that finding is wrong").unwrap_err(), "the frame's version 0 declares no kind \"challenge\"");
        let crafted = world.with(1, |member, wall, outs| member.write_unchecked("challenge", &[], b"that finding is wrong".to_vec(), wall, outs)).unwrap();
        world.run(500);
        for node in 0..3 {
            assert_eq!(refusal(&world, node, crafted), "the frame's version 0 declares no kind \"challenge\"");
        }
        assert!(world.nodes[0].delivered.is_empty() && world.nodes[2].delivered.is_empty());

        let challenge = KindDecl {
            name: "challenge".to_string(),
            may_send: Sender::Any as i32,
            expects_answer: true,
            max_bytes: 4096,
            meaning: "A finding is disputed: its author answers.".to_string(),
            ordinal: 0,
            by: 1,
        };
        let next = Frame { version: 0, terms: Vec::new(), kinds: vec![challenge] };
        assert_eq!(
            world.with(1, |member, wall, outs| member.ratify(wall, None, next.clone(), outs)).unwrap_err(),
            "the kind \"ratify\" is the leader's, and this instance does not lead"
        );
        world.with(0, |member, wall, outs| member.ratify(wall, None, next, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.member(node).state().current().frame == 1)), "the frame's next version takes effect");
        assert_eq!(world.member(2).state().frame().kinds[0].ordinal, 1, "the leader numbered the new kind");

        let sent = world.send(1, "challenge", &[], b"that finding is wrong").unwrap();
        world.run(500);
        assert!(world.was_handed(0, sent) && world.was_handed(2, sent), "a message to nobody by name is every member's");
        assert_eq!(world.verdict(2, sent), Some(None));
        assert_eq!(refusal(&world, 2, crafted), "the frame's version 0 declares no kind \"challenge\"", "what was written before it was declared stays refused");
    }

    /// A leader's state entry takes effect once a majority holds it. Cut
    /// off from every member the leader pauses the epoch: nothing is
    /// paused, there or anywhere. With the members back it is, everywhere.
    #[test]
    fn a_state_entry_takes_effect_once_a_majority_holds_it() {
        let mut world = settled_world(5, 3);
        world.isolate(0);
        let pause = world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        world.run(3_000);
        assert_eq!(world.member(0).heads()[0], pause.seq, "written and on disk");
        assert!(world.member(0).settled() < pause.seq);
        assert!((0..3).all(|node| !world.member(node).state().current().paused), "the leader alone is no majority");

        world.heal_all();
        assert!(world.run_until(5_000, |world| (0..3).all(|node| world.member(node).state().current().paused)), "paused once a majority holds the entry");
        assert_eq!(world.member(0).settled(), pause.seq);
        assert_eq!(world.send(1, frame::FINDING, &[], b"text").unwrap_err(), "the epoch's work was paused there");
        world.with(0, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| !world.member(node).state().current().paused)));
        world.send(1, frame::FINDING, &[], b"text").unwrap();
    }

    /// A leader's state entry reads in effect at the leader as soon as it is
    /// on its disk, and is settled once a majority holds it. One it wrote
    /// while it was cut off is settled nowhere when the lead passed
    /// meanwhile, not at the leader that wrote it either; one the next
    /// leader's claim names is, in the term it was written in.
    #[test]
    fn an_entry_that_no_majority_held_is_settled_nowhere_once_the_lead_passed() {
        let mut world = settled_world(14, 3);
        let pause = world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(!world.member(0).is_settled(0, pause.seq), "nobody else has it");
        world.run(3_000);
        world.with(0, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        world.run(3_000);
        assert!((0..3).all(|node| world.member(node).is_settled(0, pause.seq)));

        world.isolate(0);
        let lost = world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        world.run(2_000);
        assert_eq!(world.verdict(0, lost), Some(None), "in effect, by its author's own log");
        assert!(!world.member(0).is_settled(0, lost.seq));
        assert!(world.run_until(40_000, |world| world.member(1).leads()), "the others take over");
        assert!(!world.member(0).is_settled(0, lost.seq));
        world.heal_all();
        assert!(world.run_until(10_000, |world| world.agree() && world.leader() == Some(1)));
        world.run(3_000);
        for node in 0..3 {
            assert_eq!([pause, lost].map(|at| world.member(node).is_settled(0, at.seq)), [true, false], "machine {node}");
        }
    }

    /// A claim stands at a place of its author's own log, which has nothing
    /// to do with where the log of the leader before ends: here behind it. It
    /// is settled once a majority holds it in the term it begins, and stays
    /// so when the lead passes on. A member's word that it leaves stands at
    /// such a place too, and is settled with what it was written under.
    #[test]
    fn a_claim_and_a_members_own_word_are_settled_by_no_place_in_a_leaders_log() {
        let mut world = settled_world(15, 5);
        for node in [1, 4] {
            for n in 0..9 {
                world.send(node, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
            }
        }
        world.run(3_000);
        world.crash(0, true);
        assert!(world.run_until(60_000, |world| world.member(1).leads()), "the next member takes over");
        let claim = world.member(1).state().term_from();
        assert!(claim > world.member(1).state().fence(1).unwrap(), "behind the end of the first leader's log");
        assert!(!world.member(1).is_settled(1, claim), "nobody else has it");
        world.run(3_000);
        assert!((1..5).all(|node| world.member(node).is_settled(1, claim)));

        world.crash(1, true);
        assert!(world.run_until(60_000, |world| world.member(2).leads()), "and the next");
        world.run(3_000);
        assert!((2..5).all(|node| world.member(node).is_settled(1, claim)));

        let leaves = world.with(4, |member, wall, outs| member.leave(wall, "its operator asks for it", outs)).unwrap();
        assert!(leaves.seq > world.member(4).settled_known().1, "at a place the leader's log has not reached");
        assert!(world.member(4).is_settled(4, leaves.seq));
    }

    /// What a start takes up of what was settled counts in the term it
    /// was kept in, and in no other: the mark is a place in that term's
    /// leader's log. A machine whose store holds the first leader's mark
    /// starts again under the second. It holds an entry of the second
    /// leader at a place before that mark, and nobody told it that the
    /// entry is settled: it is not in effect there.
    #[test]
    fn what_was_settled_counts_in_the_term_it_was_kept_in() {
        let mut world = settled_world(9, 3);
        for n in 0..12 {
            world.send(0, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(3_000);
        let first = world.nodes[2].kept.expect("the store was handed what the first leader settled");
        assert_eq!((first.0, first.1), (1, world.member(0).settled()));

        // The lead passes to the next member.
        world.crash(0, true);
        assert!(world.run_until(60_000, |world| world.leader() == Some(1) && world.member(2).state().term() == 2), "the next member leads the second term");
        world.run(3_000);
        // The second leader pauses the epoch. The third machine has the
        // entry on its disk and stops before anybody says it is settled.
        let pause = world.with(1, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(pause.seq < first.1, "at a place before the first leader's mark ({} and {})", pause.seq, first.1);
        assert!(world.run_until(1_000, |world| world.nodes[2].disk[1].len() as u64 >= pause.seq), "the entry is on the third machine's disk");
        assert!(!world.member(2).state().current().paused, "and is not in effect there yet");
        world.crash(2, true);
        world.nodes[2].kept = Some(first);
        world.isolate(2);
        world.start(2);
        world.run(3_000);
        assert_eq!(world.member(2).state().term(), 2, "it is in the second term by the claim it holds");
        assert!(!world.member(2).state().current().paused, "the first term's mark says nothing of the second leader's log");

        // Told by the second leader, it takes effect.
        world.heal_all();
        assert!(world.run_until(5_000, |world| world.member(2).state().current().paused));
    }

    /// When the leader is gone the members that remain say so, each in its
    /// own log and once it has not heard the leader for the wait; the next
    /// machine in the order claims the next term on their word, and the
    /// work goes on under it.
    #[test]
    fn the_next_member_in_the_order_takes_over_when_a_majority_finds_the_leader_gone() {
        let mut world = settled_world(6, 3);
        let before = world.send(0, frame::TASK, &[2], b"count the entries").unwrap();
        world.run(1_000);
        world.crash(0, true);
        let down_at = world.now;

        world.run(HEARD_WITHIN_MS + FAILOVER_AFTER_MS - 1_000);
        assert_eq!((world.member(1).state().term(), world.member(1).promised()), (1, 0), "nobody says so before the wait is over");
        assert!(world.run_until(5_000, |world| world.member(1).leads() && world.member(2).state().term() == 2), "the second machine leads term 2");
        assert!(world.now - down_at < HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 2_000, "{} ms after the leader went", world.now - down_at);
        for node in [1, 2] {
            let member = world.member(node);
            assert_eq!((member.state().leader(), member.promised()), (1, 1));
            assert_eq!(member.state().fence(1), Some(before.seq), "the first leader's log ends with its task");
            assert!(world.nodes[node].events.contains(&Event::Gone { member: 1, upto: 1 }) && world.nodes[node].events.contains(&Event::Gone { member: 2, upto: 1 }));
            assert!(world.nodes[node].events.contains(&Event::Term { term: 2, leader: 1 }));
            assert_eq!(world.verdict(node, before), Some(None), "what the first leader sent inside its fence stays in effect");
        }
        assert!(!world.nodes[1].events.contains(&Event::Rebuilt) && !world.nodes[2].events.contains(&Event::Rebuilt));

        let task = world.send(1, frame::TASK, &[2], b"and compare them").unwrap();
        world.run(500);
        assert!(world.was_handed(2, task));
        assert_eq!(world.send(2, frame::TASK, &[1], b"no").unwrap_err(), "the kind \"task\" is the leader's, and this instance does not lead");
    }

    /// A member that is cut off from the others says nothing: it is the
    /// one that is gone. The others take over without it; and in a
    /// partition without a majority on either side nobody does.
    #[test]
    fn without_a_majority_nobody_takes_over() {
        let mut world = settled_world(7, 3);
        world.isolate(2);
        world.run(60_000);
        assert_eq!((world.member(2).state().term(), world.member(2).promised()), (1, 0), "the member that is cut off says nothing");
        assert_eq!((world.member(0).state().term(), world.member(1).promised()), (1, 0), "the others hear their leader");
        assert!(world.member(0).leads() && !world.member(0).is_held());

        // Five machines, the leader with one member and three by themselves, each alone.
        let mut world = settled_world(8, 5);
        world.partition(&[&[0, 1], &[2], &[3], &[4]]);
        world.run(90_000);
        for node in 0..5 {
            assert_eq!((world.member(node).state().term(), world.member(node).promised()), (1, 0), "machine {node}");
        }
        assert!(world.member(0).is_held(), "the leader counts two of five and sends nothing a leader alone may send");
        world.heal_all();
        assert!(world.run_until(10_000, |world| !world.member(0).is_held() && world.agree()));
        assert_eq!(world.leader(), Some(0));
    }

    /// Two members never take over by themselves: with the leader gone the
    /// other is no majority. The operator promotes it, and when the first
    /// machine is back it follows.
    #[test]
    fn two_members_never_take_over_by_themselves_and_the_operator_can_promote_one() {
        let mut world = settled_world(9, 2);
        world.crash(0, true);
        world.run(120_000);
        assert_eq!((world.member(1).state().term(), world.member(1).promised()), (1, 0));
        assert!(!world.nodes[1].events.iter().any(|event| matches!(event, Event::Gone { .. })));

        let claim = world.with(1, |member, wall, outs| member.promote(wall, outs)).unwrap();
        assert!(world.run_until(1_000, |world| world.member(1).leads()), "the operator's word is enough");
        assert_eq!(world.member(1).state().term(), 2);
        assert_eq!(world.with(1, |member, wall, outs| member.promote(wall, outs)).unwrap_err(), "this instance leads already");
        world.run(LEASE_MS + 1_000);
        assert!(world.member(1).is_held(), "alone it sends nothing a leader alone may send");

        world.start(0);
        assert!(world.run_until(10_000, |world| world.agree() && !world.member(1).is_held()), "the first machine follows");
        assert_eq!((world.member(0).state().term(), world.member(0).state().leader()), (2, 1));
        assert_eq!(world.verdict(0, claim), Some(None));
        let task = world.send(1, frame::TASK, &[0], b"carry on").unwrap();
        world.run(500);
        assert!(world.was_handed(0, task));
    }

    /// With two members and both services running, the leader's brain
    /// away is something both of them see: the leader's own service says
    /// so, the two are the majority, and the other member takes over.
    #[test]
    fn two_members_agree_that_the_leaders_brain_is_away() {
        let mut world = settled_world(32, 2);
        world.set_brain(0, false);
        assert!(world.run_until(30_000, |world| world.agree() && world.leader() == Some(1)));
        assert!(world.nodes[1].events.contains(&Event::Gone { member: 0, upto: 1 }) && world.nodes[1].events.contains(&Event::Gone { member: 1, upto: 1 }));
        let task = world.send(1, frame::TASK, &[0], b"when your brain is back").unwrap();
        world.run(500);
        assert_eq!(world.verdict(0, task), Some(None));
    }

    /// A leader that counts no majority for the length of its lease sends
    /// nothing a leader alone may send, well before anyone takes over.
    /// What it sent before that and nobody held is past the next term's
    /// fence: when the leader is back it follows, and every member,
    /// itself among them, has that task as not in effect.
    #[test]
    fn a_leader_that_hears_no_majority_sends_no_task() {
        let mut world = settled_world(10, 3);
        world.isolate(0);
        world.run(2_000);
        let lost = world.send(0, frame::TASK, &[1], b"nobody will hold this").unwrap();
        world.run(HEARD_WITHIN_MS + LEASE_MS);
        assert!(world.member(0).is_held());
        assert!(world.nodes[0].events.contains(&Event::LeaderHeld(true)));
        assert_eq!(
            world.send(0, frame::TASK, &[1], b"nor this").unwrap_err(),
            "this instance leads and counts no majority of the members: it sends nothing a leader alone may send until it does"
        );
        world.send(0, frame::FINDING, &[], b"what any member may send it still writes").unwrap();

        assert!(world.run_until(30_000, |world| world.member(1).leads()), "the others take over");
        assert_eq!(world.member(0).state().term(), 1, "the first leader does not know yet");
        world.heal_all();
        assert!(world.run_until(10_000, |world| world.agree() && world.leader() == Some(1)), "a leader that returns sees the higher term and steps down");
        assert!(!world.member(0).leads() && !world.member(0).is_held());
        assert_eq!(world.nodes[0].events.iter().filter(|event| matches!(event, Event::LeaderHeld(_))).collect::<Vec<_>>(), [&Event::LeaderHeld(true), &Event::LeaderHeld(false)]);
        for node in 0..3 {
            assert_eq!(refusal(&world, node, lost), "its author led term 1, and wrote it after that term's log ended for the epoch", "machine {node}");
        }
        assert!(!world.was_handed(1, lost));
        assert_eq!(world.send(0, frame::TASK, &[1], b"no").unwrap_err(), "the kind \"task\" is the leader's, and this instance does not lead");
    }

    /// A leader that was stopped and comes back finds the later term in
    /// its peers' logs before it writes anything, and follows.
    #[test]
    fn a_leader_that_returns_sees_the_higher_term_and_steps_down() {
        let mut world = settled_world(11, 3);
        world.crash(0, true);
        assert!(world.run_until(40_000, |world| world.member(1).leads() && world.member(2).state().term() == 2));
        world.start(0);
        assert!(world.run_until(10_000, |world| world.agree() && world.member(0).sealing() == Some(FIRST_KEY)), "it follows and is handed the bus's key");
        assert_eq!((world.member(0).state().term(), world.member(0).state().leader()), (2, 1));
        assert!(world.nodes[0].events.contains(&Event::Term { term: 2, leader: 1 }));
        let finding = world.send(0, frame::FINDING, &[], b"back").unwrap();
        world.run(500);
        assert!(world.was_handed(1, finding) && world.was_handed(2, finding));
        // The order goes on from the term in effect: the third machine is next.
        world.crash(1, true);
        assert!(world.run_until(40_000, |world| world.member(2).leads() && world.member(0).state().term() == 3));
    }

    /// When the next machine in the order is gone as well, the one after
    /// it takes over, a step later, with the term that is its own.
    #[test]
    fn the_member_after_the_next_takes_over_when_the_next_is_gone_too() {
        let mut world = settled_world(12, 5);
        world.crash(0, true);
        world.crash(1, true);
        let down_at = world.now;
        assert!(world.run_until(60_000, |world| world.member(2).leads()), "the third machine leads");
        let took = world.now - down_at;
        let a_step_later = FAILOVER_AFTER_MS + FAILOVER_STEP_MS..HEARD_WITHIN_MS + FAILOVER_AFTER_MS + FAILOVER_STEP_MS + 2_000;
        assert!(a_step_later.contains(&took), "{took} ms");
        assert!(world.run_until(2_000, |world| world.agree()));
        assert_eq!((world.member(4).state().term(), world.member(4).state().leader()), (3, 2), "term 2 is the second machine's and was never claimed");
        assert_eq!(world.member(3).state().former_leaders(), [(1, 0), (3, 2)]);
    }

    /// A member whose brain is away is no leader: when the leader's brain
    /// does not come back the others, and the leader's own service, say
    /// so, and the next machine takes over. The machine itself stays a
    /// member and follows.
    #[test]
    fn a_leader_whose_brain_is_away_gives_way() {
        let mut world = settled_world(13, 3);
        world.set_brain(0, false);
        assert!(world.run_until(40_000, |world| world.agree() && world.leader() == Some(1)));
        assert!(world.nodes[1].events.contains(&Event::Gone { member: 0, upto: 1 }), "the leader's own service said so too");
        assert_eq!(world.member(0).state().term(), 2);
        // A machine whose brain is away claims nothing: the next term skips it.
        world.set_brain(2, false);
        world.crash(1, true);
        world.run(90_000);
        assert_eq!(world.member(0).state().term(), 2, "the first machine's brain is away, and so is the third's");
        world.set_brain(0, true);
        assert!(world.run_until(40_000, |world| world.member(0).leads() && world.member(2).state().term() == 4), "term 3 was the third machine's; the first takes term 4");
    }

    /// With two members, a leader whose brain is attached and says it does
    /// not answer (its model calls failed, two in a row: the swarm
    /// tracker's #60) is found unable by both: its own service says so
    /// too, so the two are the majority, and the other member takes over.
    #[test]
    fn two_members_agree_that_the_leaders_attached_brain_does_not_answer() {
        let mut world = settled_world(32, 2);
        world.set_brain_answering(0, true, false);
        assert!(world.run_until(30_000, |world| world.agree() && world.leader() == Some(1)));
        assert!(world.nodes[1].events.contains(&Event::Gone { member: 0, upto: 1 }) && world.nodes[1].events.contains(&Event::Gone { member: 1, upto: 1 }));
    }

    /// A leader whose brain is attached and does not answer gives way like
    /// one whose brain is away, and a machine whose attached brain does not
    /// answer claims nothing; a call that completes makes it able again.
    #[test]
    fn a_leader_whose_attached_brain_does_not_answer_gives_way() {
        let mut world = settled_world(13, 3);
        world.set_brain_answering(0, true, false);
        assert!(world.run_until(40_000, |world| world.agree() && world.leader() == Some(1)));
        assert!(world.nodes[1].events.contains(&Event::Gone { member: 0, upto: 1 }), "the leader's own service said so too");
        assert_eq!(world.member(0).state().term(), 2);
        world.set_brain_answering(2, true, false);
        world.crash(1, true);
        world.run(90_000);
        assert_eq!(world.member(0).state().term(), 2, "neither the first machine's brain nor the third's answers");
        world.set_brain_answering(0, true, true);
        assert!(world.run_until(40_000, |world| world.member(0).leads() && world.member(2).state().term() == 4), "term 3 was the third machine's; the first takes term 4");
    }

    /// A member that said the leader is gone counts for that leader no
    /// longer: what the leader writes afterwards is not settled by what
    /// that member holds of it, however much it holds.
    #[test]
    fn a_member_that_said_the_leader_is_gone_counts_for_that_leader_no_longer() {
        let mut world = settled_world(14, 3);
        // The leader's brain is away, and the second machine's too: the
        // first to take over would be the third, a step later.
        world.set_brain(0, false);
        world.set_brain(1, false);
        assert!(world.run_until(30_000, |world| (0..3).all(|node| world.member(node).promised() == 1)), "every member says the leader is gone");
        assert!(world.member(0).leads() && !world.member(0).is_held(), "its lease has not run out");
        let pause = world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        world.run(3_000);
        assert!((0..3).all(|node| world.member(node).heads()[0] == pause.seq), "every member holds the entry");
        assert!(world.member(0).settled() < pause.seq, "and none of them counts");
        assert!((0..3).all(|node| !world.member(node).state().current().paused));
        assert_eq!(world.member(2).state().term(), 1);
        // The third machine takes over and holds the entry: it is inside
        // the fence, and in effect in the term that follows.
        assert!(world.run_until(20_000, |world| world.agree() && world.leader() == Some(2)));
        assert!(world.member(1).state().current().paused);
        assert!(world.member(1).state().fence(1) >= Some(pause.seq));
    }

    /// On a network where two members cannot reach each other and both
    /// reach a third (two wireless clients an access point keeps apart),
    /// the member that never hears the leader says nothing, since the
    /// member it does hear hears the leader. The work passes through the
    /// third.
    #[test]
    fn a_member_that_cannot_reach_the_leader_stays_while_the_others_hear_it() {
        let mut world = World::new(15, 3);
        world.cut(0, 2);
        assert!(world.run_until(20_000, |world| world.agree() && (0..3).all(|node| world.member(node).sealing() == Some(FIRST_KEY))));
        world.run(60_000);
        assert!(!world.member(2).hears(0, world.time()) && !world.member(2).linked_to(0));
        assert_eq!((world.member(2).state().term(), world.member(2).promised()), (1, 0));
        assert!(world.member(0).leads() && !world.member(0).is_held());
        let task = world.send(0, frame::TASK, &[2], b"through the second machine").unwrap();
        assert!(world.run_until(8_000, |world| world.was_handed(2, task)), "fetched from the member that holds it");
        let report = world.send(2, frame::REPORT, &[0], b"done").unwrap();
        assert!(world.run_until(8_000, |world| world.was_handed(0, report)));
    }

    /// The operator promotes a member that was cut off while the leader
    /// went on with the others. Its claim is of the highest term, so every
    /// member follows it; what the leader settled meanwhile is past the
    /// claim's fence and not in effect, and the members that had it judge
    /// every entry again.
    #[test]
    fn the_operators_promotion_of_a_member_that_was_cut_off_is_followed_by_all() {
        let mut world = settled_world(16, 3);
        world.isolate(2);
        let pause = world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(world.run_until(5_000, |world| world.member(0).state().current().paused && world.member(1).state().current().paused));
        let claim = world.with(2, |member, wall, outs| member.promote(wall, outs)).unwrap();
        assert!(world.run_until(1_000, |world| world.member(2).leads()));
        assert_eq!(world.member(2).state().term(), 3, "the third machine's own next term");

        world.heal_all();
        assert!(world.run_until(10_000, |world| world.agree() && world.leader() == Some(2)));
        for node in 0..3 {
            assert!(!world.member(node).state().current().paused, "machine {node}: the pause is past the fence");
            assert_eq!(world.verdict(node, claim), Some(None));
            assert_eq!(refusal(&world, node, pause), "its author led term 1, and wrote it after that term's log ended for the epoch");
            assert_eq!(world.nodes[node].events.contains(&Event::Rebuilt), node != 2, "machine {node}");
        }
    }

    /// The claim of a machine whose service misbehaves: of the next term it
    /// leads, naming a thousand entries of the first machine's log that
    /// were never written. No member can judge it: what it waits for does
    /// not exist.
    fn claims_more_than_was_written(world: &mut World, node: usize) -> EntryRef {
        claims_more_of(world, node, 0)
    }

    /// The same, of the log of machine `of`.
    fn claims_more_of(world: &mut World, node: usize, of: usize) -> EntryRef {
        let mut fences = world.fences_of(node);
        for fence in fences.iter_mut().filter(|fence| fence.author as usize == of) {
            *fence = Fence { author: of as u32, seq: fence.seq + 1_000, hash: vec![7; 32] };
        }
        let term = if node == 0 { world.machines() as u64 + 1 } else { node as u64 + 1 };
        let claim = Claim { term, left: 1, fences, gone: Vec::new(), by_operator: false };
        world.with(node, |member, wall, outs| member.write_unchecked(frame::CLAIM, &[], claim.encode_to_vec(), wall, outs)).unwrap()
    }

    /// A claim that names more of a log than was ever written holds up no
    /// takeover. It can be judged by nobody, and every member read its
    /// author's log no further than it: no member claimed a term while a
    /// claim it held was not judged, so with the leader gone the lead
    /// passed by an operator's word alone, for the rest of the epoch (the
    /// second look at the swarm, 2026-12-17).
    #[test]
    fn a_claim_that_names_more_of_a_log_than_was_written_holds_up_no_takeover() {
        let mut world = settled_world(41, 5);
        let crafted = claims_more_than_was_written(&mut world, 4);
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.member(node).heads()[4] == crafted.seq)), "every member holds it");
        world.crash(0, true);
        let taken = world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 10_000, |world| world.member(1).leads() && (2..5).all(|node| world.member(node).state().term() == 2));
        assert!(taken, "the second machine leads term 2, and the others follow it");
        for node in 1..5 {
            assert_eq!(world.verdict(node, crafted), None, "machine {node}: the claim is judged by nobody");
        }
        let task = world.send(1, frame::TASK, &[2], b"carry on").unwrap();
        world.run(500);
        assert!(world.was_handed(2, task));
    }

    /// A machine that cannot claim the term the order gives it gives the
    /// term up. A machine claims a term once: one whose claim of its next
    /// term did not take (here it names what was never written) can write
    /// no other for that term, and while it was heard and its brain
    /// answered, every member waited for it to take the lead, which then
    /// passed by an operator's word alone. It says that its own term's
    /// leader is gone, and the machine after it takes over.
    #[test]
    fn a_machine_that_cannot_claim_its_term_gives_it_up() {
        let mut world = settled_world(48, 5);
        let crafted = claims_more_than_was_written(&mut world, 1);
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.member(node).heads()[1] == crafted.seq)));
        world.crash(0, true);
        let wait = HEARD_WITHIN_MS + FAILOVER_AFTER_MS + FAILOVER_STEP_MS + 2 * FETCH_WAIT_MS + 10_000;
        assert!(world.run_until(wait, |world| world.member(2).leads() && [1, 3, 4].iter().all(|node| world.member(*node).state().leader() == 2)), "the third machine leads");
        for node in 1..5 {
            assert_eq!(world.member(node).state().former_leaders(), vec![(1, 0), (3, 2)], "machine {node}: term 3 follows term 1");
            assert!(world.nodes[node].events.contains(&Event::Gone { member: 1, upto: 2 }), "machine {node}: the second machine said so itself");
        }
        assert!(world.member(1).may_write() && !world.member(2).is_held(), "the second machine is a member like any other");
        let task = world.send(2, frame::TASK, &[1], b"carry on").unwrap();
        world.run(500);
        assert!(world.was_handed(1, task));
    }

    /// A member that holds what this one lacks is asked, and its answer
    /// waited for: on a slow network a second member that holds it too is
    /// not asked meanwhile, tick after tick. The third machine hears the
    /// other two on the bus, which says how far they hold the leader's
    /// log, and its findings are larger than the bus carries.
    #[test]
    fn a_member_that_holds_more_is_asked_and_its_answer_waited_for() {
        let mut world = settled_world(60, 3);
        world.cut_link(2, 0);
        world.cut_link(2, 1);
        let sent: Vec<EntryRef> = (0..5).map(|_| world.send(0, frame::FINDING, &[], &[b'f'; 2_000]).unwrap()).collect();
        world.run(3_000);
        assert_eq!(world.member(2).heads()[0], sent[0].seq - 1, "nothing of them arrived");
        world.delay = (250, 300);
        world.heal_all();
        let before = world.fetches;
        assert!(world.run_until(10_000, |world| world.member(2).heads()[0] == sent[4].seq), "fetched from a member that holds them");
        assert!(world.fetches - before <= 2, "{} fetches for five entries two members hold", world.fetches - before);
    }

    /// What a claim names and no member holds is asked for now and then,
    /// of one member after another, for the rest of the epoch: not at
    /// every tick, which an answer that brought nothing came to.
    #[test]
    fn what_no_member_holds_is_asked_for_now_and_then() {
        let mut world = settled_world(49, 5);
        let crafted = claims_more_than_was_written(&mut world, 4);
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.member(node).heads()[4] == crafted.seq)));
        world.run(2_000);
        let before = world.fetches;
        world.run(60_000);
        let asked = world.fetches - before;
        // Five members, a minute, a fetch each wait: sixty, and a few more.
        let most = 5 * 60_000 / FETCH_WAIT_MS + 10;
        assert!((20..=most).contains(&asked), "{asked} fetches in a minute");
    }

    /// A machine claims a term once, whatever became of its claim: a second
    /// claim of the same term is refused on every machine, on one that
    /// could not judge the first as well. Read there as a first claim, it
    /// held on some machines and not on others.
    #[test]
    fn a_term_is_claimed_once_though_its_first_claim_is_judged_by_nobody() {
        let mut world = settled_world(50, 5);
        let crafted = claims_more_than_was_written(&mut world, 4);
        let again = Claim { term: 5, left: 1, fences: world.fences_of(4), gone: Vec::new(), by_operator: true };
        let second = world.with(4, |member, wall, outs| member.write_unchecked(frame::CLAIM, &[], again.encode_to_vec(), wall, outs)).unwrap();
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.verdict(node, second).is_some())));
        for node in 0..5 {
            assert_eq!(world.verdict(node, crafted), None, "machine {node}");
            assert_eq!(refusal(&world, node, second), "its author claimed term 5 before it", "machine {node}");
            assert_eq!((world.member(node).state().term(), world.member(node).claims_not_judged()), (1, (1, 0)), "machine {node}");
        }
    }

    /// A claim names its machine's next term and no later one: a machine
    /// leads one term in every round of the order. An operator's claim
    /// rests on no member's word, and any later term its machine leads was
    /// taken: a claim of a term near the top of the range held on every
    /// machine, and no machine had a term to claim after it, so the lead
    /// could not pass again for the rest of the epoch (the second look at
    /// the swarm, 2026-12-17). Such a claim is refused everywhere, and the
    /// lead passes afterwards as before.
    #[test]
    fn a_claim_names_its_machines_next_term_and_no_later_one() {
        let mut world = settled_world(44, 5);
        // The fifth machine leads terms 5, 10, 15 and so on: one near the top of the range is its to claim.
        let far = 5 * (u64::MAX / 5 - 1);
        let crafted = Claim { term: far, left: 1, fences: world.fences_of(4), gone: Vec::new(), by_operator: true };
        let at = world.with(4, |member, wall, outs| member.write_unchecked(frame::CLAIM, &[], crafted.encode_to_vec(), wall, outs)).unwrap();
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.verdict(node, at).is_some())));
        for node in 0..5 {
            assert_eq!(refusal(&world, node, at), format!("it names term {far}, more than a round after term 1: a machine claims its next term"), "machine {node}");
            assert_eq!(world.member(node).state().term(), 1, "machine {node}");
        }
        // The lead passes as before: the second machine's operator promotes it.
        world.with(1, |member, wall, outs| member.promote(wall, outs)).unwrap();
        assert!(world.run_until(20_000, |world| (0..5).all(|node| world.member(node).state().term() == 2)), "the second machine leads term 2");
        assert_eq!(world.leader(), Some(1));

        // A machine's next term after a claim of its own that did not hold is a whole round later, and it is taken.
        let mut world = settled_world(45, 5);
        let unfounded = Claim { term: 5, left: 1, fences: world.fences_of(4), gone: Vec::new(), by_operator: false };
        let first = world.with(4, |member, wall, outs| member.write_unchecked(frame::CLAIM, &[], unfounded.encode_to_vec(), wall, outs)).unwrap();
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.verdict(node, first).is_some_and(|verdict| verdict.is_some()))), "a claim that rests on nobody's word is refused");
        let next = Claim { term: 10, left: 1, fences: world.fences_of(4), gone: Vec::new(), by_operator: true };
        world.with(4, |member, wall, outs| member.write_unchecked(frame::CLAIM, &[], next.encode_to_vec(), wall, outs)).unwrap();
        assert!(world.run_until(20_000, |world| (0..5).all(|node| world.member(node).state().term() == 10)), "term 10 is its next, a round after the one it claimed before");
    }

    /// A member's next pulse says the term it took: the term's leader
    /// counts a member once its pulse says the leader's term, and a pulse
    /// goes out every second. The leader's claim is settled within a few
    /// ticks of being followed.
    #[test]
    fn a_new_leader_counts_its_members_within_ticks_of_being_followed() {
        for seed in 51..56 {
            let mut world = settled_world(seed, 3);
            world.crash(0, true);
            assert!(world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 5_000, |world| world.member(1).leads() && world.member(2).state().term() == 2));
            // Two ticks. A claim is written seven tenths of a second after
            // the pulses of its second: the next second's pulse is later.
            world.run(200);
            let leader = world.member(1);
            assert!(leader.settled() >= leader.state().term_from(), "seed {seed}: its claim is settled");
        }
    }

    /// A claim that was passed by is not waited for again. A claim that is
    /// due waits, as long as a fetch does, for a claim of a later term that
    /// is not judged; the claim of a term the epoch is past can change
    /// nothing any more, and no takeover waits for it.
    #[test]
    fn a_claim_that_was_passed_by_is_not_waited_for_again() {
        let mut world = settled_world(57, 5);
        claims_more_than_was_written(&mut world, 1);
        world.crash(0, true);
        let wait = HEARD_WITHIN_MS + FAILOVER_AFTER_MS + FAILOVER_STEP_MS + 2 * FETCH_WAIT_MS + 10_000;
        assert!(world.run_until(wait, |world| world.member(2).leads() && [1, 3, 4].iter().all(|node| world.member(*node).state().term() == 3)));
        assert_eq!(world.member(3).claims_not_judged(), (1, 0), "the claim of term 2 is judged by nobody still");
        world.crash(2, true);
        let down_at = world.now;
        assert!(world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 10_000, |world| world.member(3).leads()), "the fourth machine leads term 4");
        assert!(world.now - down_at < HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 2_000, "{} ms after the leader went: no fetch's wait among it", world.now - down_at);
    }

    /// A claim this machine wrote that is not on its disk yet is not one
    /// that did not take. On a store that takes longer than a tick, the
    /// machine that had just claimed its term found that it could claim it
    /// no more, said its own term's leader was gone, and led the term
    /// counting for nobody, itself included.
    #[test]
    fn a_claim_that_is_not_on_its_authors_disk_yet_gives_no_term_up() {
        let mut world = settled_world(58, 3);
        world.sync = (300, 400);
        world.crash(0, true);
        assert!(world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 10_000, |world| world.member(1).leads() && world.member(2).state().term() == 2));
        world.run(LEASE_MS + 2_000);
        let leader = world.member(1);
        assert_eq!((leader.promised(), leader.is_held()), (1, false), "it leads the term it claimed, and counts for it");
        assert!(!world.nodes[1].events.contains(&Event::Gone { member: 1, upto: 2 }));
    }

    /// A member asks a log's author for what members say they hold of it,
    /// whatever a claim names: a start that reads its own log back takes
    /// what it is asked for as how far its log goes, and waited for what
    /// was never written. The third machine lacks the second's newest
    /// entries and holds a claim that names a thousand more; the second
    /// loses its directory and reaches the third alone.
    #[test]
    fn a_log_is_asked_of_its_author_as_far_as_members_hold_it_whatever_a_claim_names() {
        let mut world = settled_world(59, 3);
        world.cut_link(0, 2);
        world.cut_link(1, 2);
        world.cut_bus_one_way(1, 2);
        world.send(1, frame::FINDING, &[], b"what the first archive holds").unwrap();
        world.send(1, frame::FINDING, &[], b"what the second archive holds").unwrap();
        world.run(2_000);
        let (more, less) = (world.member(0).heads()[1], world.member(2).heads()[1]);
        assert!(less < more, "the third machine lacks the newest entries: {less} of {more}");
        let crafted = claims_more_of(&mut world, 0, 1);
        assert!(world.run_until(5_000, |world| world.member(2).heads()[0] == crafted.seq), "the third machine holds the claim");
        world.lose(1);
        world.heal(1, 2);
        world.cut(0, 1);
        world.start(1);
        world.run(20_000);
        assert!(world.member(1).is_recovering(), "it waits for its entries the third machine knows of and does not hold");
        world.heal_all();
        assert!(world.run_until(15_000, |world| !world.member(1).is_recovering()), "it holds what the members hold of its log, and is back");
        assert!(world.run_until(5_000, |world| world.agree() && world.member(1).heads()[1] > more), "its whole log, then the key of this start");
        no_two_histories(&world);
    }

    /// The machine whose log such a claim overstates writes again after
    /// its next start. A start writes nothing before it holds its own log
    /// as far as the members it hears hold it; a claim's word that it goes
    /// further is the word of a machine that may hold nothing of it, and
    /// held the start back for good: it wrote no key, and so nothing at
    /// all, a void among it.
    #[test]
    fn a_machine_whose_log_a_claim_overstates_writes_again_after_its_next_start() {
        let mut world = settled_world(42, 5);
        let crafted = claims_more_than_was_written(&mut world, 4);
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.member(node).heads()[4] == crafted.seq)));
        world.crash(0, true);
        let held = world.nodes[0].disk[0].len() as u64;
        world.start(0);
        assert!(world.run_until(REJOIN_WAIT_MS + 5_000, |world| world.member(0).heads()[0] == held + 1), "the key of its next start");
        assert!(world.member(0).leads());
        let task = world.send(0, frame::TASK, &[2], b"carry on").unwrap();
        world.run(500);
        assert!(world.was_handed(2, task));
        world.with(0, |member, wall, outs| member.void(wall, "enough", outs)).unwrap();
    }

    /// The link between two machines.
    fn link_between(world: &World, a: usize, b: usize) -> LinkId {
        *world.links.iter().find(|(_, ends)| **ends == (a, b) || **ends == (b, a)).expect("the two are linked").0
    }

    /// The third of three machines, started again and linked to the second
    /// alone, before the first entry of its start. With how far its own log
    /// goes.
    fn started_again_before_its_key(seed: u64) -> (World, u64) {
        let mut world = settled_world(seed, 3);
        world.crash(2, true);
        world.cut_link(0, 2);
        world.start(2);
        assert!(world.run_until(REJOIN_WAIT_MS - 1_000, |world| world.member(2).linked_to(1)));
        let held = world.member(2).heads()[2];
        assert!(!world.member(2).may_write());
        (world, held)
    }

    /// A member's word that a machine's log goes further than it does holds
    /// that machine's next start back for a while and not for good. A start
    /// waits for the entries of its own that a member says it holds, since
    /// a second entry at a place its peers hold one stops the machine in
    /// this epoch; but the member may be wrong, or go before it handed them
    /// over, and the operator's void waited with the rest.
    #[test]
    fn a_word_of_its_log_that_nobody_makes_good_holds_a_start_back_for_a_while_alone() {
        // An entry in the machine's name that nobody signed is no word at all.
        let (mut world, held) = started_again_before_its_key(61);
        let mut made_up = world.member(1).entry(2, held).unwrap().envelope.clone();
        let mut body = crate::proto::EnvelopeBody::decode(made_up.body.as_slice()).unwrap();
        body.seq += 1_000;
        made_up.body = body.encode_to_vec();
        let (now, link) = (world.time(), link_between(&world, 1, 2));
        let frame = LinkFrame { frame: Some(crate::proto::link_frame::Frame::Entry(made_up)) };
        world.with(2, |member, _, outs| member.link_frame(now, link, frame, outs));
        assert!(world.run_until(REJOIN_WAIT_MS + 1_000, |world| world.member(2).heads()[2] == held + 1), "the key of its start, once it waited for a greeting");

        // A member's own word is waited for, and nobody makes this one good.
        let (mut world, held) = started_again_before_its_key(62);
        let since = world.now;
        let now = world.time();
        let pulse = world.member(1).pulse_that_overstates(now, 2);
        world.with(2, |member, _, _| member.hears_over_its_link(now, &pulse, 1));
        world.run(OWN_LOG_WAIT_MS - 10_000);
        assert_eq!((world.member(2).heads()[2], world.member(2).may_write()), (held, false), "its members may hold what it lost");
        assert!(world.run_until(20_000, |world| world.member(2).may_write()), "no entry came");
        assert!(world.now - since <= OWN_LOG_WAIT_MS + 1_000, "{} ms", world.now - since);
        world.with(2, |member, wall, outs| member.void(wall, "enough", outs)).unwrap();
        world.heal_all();
        assert!(world.run_until(5_000, |world| (0..3).all(|node| world.member(node).state().ended().is_some())), "its operator's void ends the epoch for all");
        no_two_histories(&world);
    }

    /// A start whose log comes back entry by entry waits as long as that
    /// takes: what counts is when the last one came.
    #[test]
    fn a_start_waits_for_its_own_log_as_long_as_entries_come() {
        let mut world = settled_world(63, 3);
        for n in 0..48u8 {
            world.send(2, frame::FINDING, &[], &vec![n; 64 << 10]).unwrap();
        }
        world.run(2_000);
        let held = world.member(1).heads()[2];
        world.crash(2, true);
        world.nodes[2].disk[2].truncate(held as usize - 48);
        // A frame takes three seconds on its way, and an answer holds three of them.
        world.delay = (3_000, 3_000);
        world.start(2);
        let from = world.now;
        assert!(world.run_until(300_000, |world| world.member(2).may_write()), "it is back");
        assert!(world.now - from > 2 * OWN_LOG_WAIT_MS, "{} ms: longer than a start waits for the first of them", world.now - from);
        world.run(20_000);
        assert_eq!(world.member(2).entry(2, held + 1).map(|entry| entry.body.kind.as_str()), Some(frame::KEY), "its whole log, then its start's key");
        no_two_histories(&world);
    }

    /// A member that holds what a start lost, went, and is back as the wait
    /// for it ends is given the time to hand it over. The start wrote its key
    /// before the answer came: a second entry at a place the member holds
    /// one, after which the machine writes nothing more in the epoch.
    #[test]
    fn a_member_that_is_back_late_hands_a_start_what_it_lost() {
        let mut world = settled_world(65, 3);
        // The third machine's last finding reached the second alone.
        world.cut(0, 1);
        world.cut(0, 2);
        let held = world.member(1).heads()[2] + 1;
        world.send(2, frame::FINDING, &[], b"what the first archive holds").unwrap();
        assert!(world.run_until(2_000, |world| world.member(1).heads()[2] == held));
        assert_eq!(world.member(0).heads()[2], held - 1);
        world.crash(2, true);
        world.nodes[2].disk[2].pop();
        world.delay = (400, 400);
        world.start(2);
        let began = world.now;
        assert!(world.run_until(REJOIN_WAIT_MS, |world| world.member(2).linked_to(1)));
        // It says that it holds more, and goes before any of it arrives.
        world.cut_link(1, 2);
        assert!(!world.run_until(OWN_LOG_WAIT_MS - 1_500 - (world.now - began), |world| world.member(2).may_write()));
        world.heal(1, 2);
        assert!(world.run_until(20_000, |world| world.member(2).may_write()));
        world.run(5_000);
        assert_eq!(world.member(2).entry(2, held + 1).map(|entry| entry.body.kind.as_str()), Some(frame::KEY), "its whole log, then its start's key");
        no_two_histories(&world);
    }

    /// A member that greets again and again with a word nobody makes good
    /// holds a start back for its first minutes and no longer.
    #[test]
    fn a_member_that_greets_again_and_again_holds_a_start_back_for_a_while_alone() {
        let (mut world, held) = started_again_before_its_key(66);
        let (since, link) = (world.now, link_between(&world, 1, 2));
        while !world.member(2).may_write() {
            assert!(world.now - since <= OWN_LOG_GREETED_MS + OWN_LOG_WAIT_MS + 1_000, "{} ms", world.now - since);
            let now = world.time();
            let hello = world.member(1).greeting_that_overstates(now, 2);
            let frame = LinkFrame { frame: Some(crate::proto::link_frame::Frame::Hello(hello)) };
            world.with(2, |member, _, outs| member.link_frame(now, link, frame, outs));
            world.run(20_000);
        }
        assert!(world.now - since > OWN_LOG_GREETED_MS);
        world.run(1_000);
        assert_eq!(world.member(2).heads()[2], held + 1);
        no_two_histories(&world);
    }

    /// Every member that says it holds more is asked, one after another: two
    /// that are wrong about it keep a start from no entry the third holds.
    #[test]
    fn every_member_that_says_it_holds_more_is_asked_in_its_turn() {
        let mut world = settled_world(64, 5);
        world.send(4, frame::FINDING, &[], b"what the first archive holds").unwrap();
        world.run(1_000);
        let held = world.member(3).heads()[4];
        world.crash(4, true);
        world.nodes[4].disk[4].pop();
        for node in 0..3 {
            // They never took that finding, and are wrong about how far the log goes.
            world.crash(node, true);
            world.nodes[node].disk[4].pop();
            world.start(node);
        }
        world.cut(3, 0);
        world.cut(3, 1);
        world.cut(3, 2);
        world.cut_link(3, 4);
        world.start(4);
        assert!(world.run_until(REJOIN_WAIT_MS, |world| (0..3).all(|node| world.member(4).linked_to(node))));
        for second in 0..OWN_LOG_WAIT_MS / 1_000 {
            for node in 0..3 {
                let now = world.time();
                let pulse = world.member(node).pulse_that_overstates(Time(now.0 + 3_600_000), 4);
                world.with(4, |member, _, _| member.hears_over_its_link(now, &pulse, node));
            }
            if second == 0 {
                world.heal(3, 4);
            }
            world.run(1_000);
        }
        assert!(world.member(4).heads()[4] >= held, "the fourth machine handed it over");
        world.run(5_000);
        no_two_histories(&world);
    }

    /// What a member says is kept to the epoch's own size: a pulse names a
    /// log a machine, and of the starts a member greets as the last alone is
    /// kept.
    #[test]
    fn what_a_member_says_is_kept_to_the_epochs_own_size() {
        let mut world = settled_world(65, 3);
        let now = world.time();
        let pulse = world.member(1).pulse_that_names_more_logs(Time(now.0 + 10_000), 5_000);
        world.with(2, |member, _, _| member.hears_over_its_link(now, &pulse, 1));
        assert_eq!(world.member(2).pulse_of(1).unwrap().heads.len(), 3);
        let link = link_between(&world, 1, 2);
        for start in 0..200u64 {
            let hello = world.member(1).greeting_of_another_start(now, 7_000_000 + start);
            world.with(2, |member, _, outs| member.link_frame(now, link, LinkFrame { frame: Some(crate::proto::link_frame::Frame::Hello(hello)) }, outs));
        }
        assert_eq!(world.member(2).greeted_starts(1), Some(7_000_199));
    }

    /// Five machines; the leader's last task reached the second machine
    /// alone, the leader is gone, and the second machine claims the next
    /// term, naming that task in its fence. Its entries reach the others
    /// on the bus; no link to it can be made, so nothing is fetched from
    /// it.
    fn a_claim_naming_what_its_author_alone_holds(seed: u64) -> (World, EntryRef) {
        let mut world = settled_world(seed, 5);
        // More of the leader's log is settled than the claim's place in its
        // author's: a place in one log says nothing of another.
        for n in 0..4 {
            world.send(0, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(3_000);
        for other in 2..5 {
            world.cut(0, other);
        }
        let last = world.send(0, frame::TASK, &[1], b"count the entries").unwrap();
        assert!(world.run_until(2_000, |world| world.member(1).heads()[0] == last.seq));
        world.crash(0, true);
        for other in 2..5 {
            world.cut_link(1, other);
        }
        assert!(world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 10_000, |world| world.member(1).leads()), "the second machine claims term 2");
        let claim = EntryRef { author: 1, seq: world.member(1).state().term_from() };
        assert!(world.run_until(5_000, |world| (2..5).all(|node| world.member(node).heads()[1] >= claim.seq)), "the others hold its claim");
        for node in 2..5 {
            assert_eq!((world.member(node).heads()[0], world.member(node).state().term()), (last.seq - 1, 1), "machine {node} holds no such task, and cannot judge the claim");
        }
        (world, claim)
    }

    /// A claim whose named entries went with the machines that held them
    /// is passed by: the members that remain, a majority, take the next
    /// term from the one they are in. The claim's author could not be
    /// followed by any of them, so it settled nothing in its term
    /// (`a_leader_whose_claim_no_member_can_judge_settles_nothing`).
    #[test]
    fn a_claim_whose_named_entries_went_with_their_holders_is_passed_by() {
        let (mut world, claim) = a_claim_naming_what_its_author_alone_holds(43);
        world.crash(1, true);
        let wait = HEARD_WITHIN_MS + FAILOVER_AFTER_MS + FAILOVER_STEP_MS + 10_000;
        assert!(world.run_until(wait, |world| world.member(2).leads() && (3..5).all(|node| world.member(node).state().leader() == 2)), "the third machine leads");
        for node in 2..5 {
            let member = world.member(node);
            assert_eq!((member.state().term(), member.state().former_leaders()), (3, vec![(1, 0), (3, 2)]), "machine {node}: term 3 follows term 1");
            assert_eq!(world.verdict(node, claim), None, "machine {node}: the claim of term 2 is judged by nobody");
        }
        let task = world.send(2, frame::TASK, &[3], b"carry on").unwrap();
        world.run(500);
        assert!(world.was_handed(3, task));
        assert!(!world.member(2).is_held(), "three of five follow it");

        // Which claims a claim passes by is read from the two claims alone:
        // the claim's author, back with everything its claim names, judges
        // its own claim as holding and passes it by like every member. And
        // the members it hands those entries to judge the claim then, and
        // are in term 3 as before.
        world.heal_all();
        world.start(1);
        assert!(world.run_until(20_000, |world| world.agree() && world.member(1).state().term() == 3), "the second machine follows term 3");
        for node in 1..5 {
            let member = world.member(node);
            assert_eq!(member.state().former_leaders(), vec![(1, 0), (3, 2)], "machine {node}");
            assert_eq!(world.verdict(node, claim), Some(None), "machine {node}: the claim of term 2 holds, and no term followed from it");
            assert!(claim.seq <= member.state().fence(1).unwrap(), "machine {node}: at a place inside the first leader's log");
            assert!(!member.is_settled(1, claim.seq), "machine {node}: it is in effect nowhere");
            assert_eq!(member.claims_not_judged(), (0, 0), "machine {node}");
        }
        assert!(world.nodes[1].events.contains(&Event::Rebuilt), "it had followed its own claim");
    }

    /// A member counts for the leader of the term it is in. A leader whose
    /// claim no member can judge is followed by none, counts no majority
    /// and settles nothing, however far the members hold its log: so a
    /// later claim that passes its claim by loses nothing that was settled.
    #[test]
    fn a_leader_whose_claim_no_member_can_judge_settles_nothing() {
        let (mut world, claim) = a_claim_naming_what_its_author_alone_holds(44);
        let pause = world.with(1, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(world.run_until(5_000, |world| (2..5).all(|node| world.member(node).heads()[1] == pause.seq)), "the others hold its pause");
        world.run(LEASE_MS + 2_000);
        let leader = world.member(1);
        assert!(!leader.state().current().paused && leader.settled() < pause.seq, "nothing of its term is settled");
        assert!(leader.is_held(), "it counts no majority");
        assert_eq!(world.send(1, frame::TASK, &[2], b"no").unwrap_err(), "this instance leads and counts no majority of the members: it sends nothing a leader alone may send until it does");
        assert_eq!(claim.seq, world.member(1).state().term_from());
    }

    /// A member's word that the leader is gone names what that member held
    /// of every log, and a claim rests on a word only when its author
    /// holds as much. A word that names more of a log than was ever
    /// written is left out, and the claim rests on the others': it held
    /// every claim back, for as long as its author was a member.
    #[test]
    fn a_word_that_names_more_of_a_log_than_was_written_is_left_out_of_a_claim() {
        let mut world = settled_world(45, 5);
        world.crash(0, true);
        let mut heads = world.member(4).heads().to_vec();
        heads[0] += 1_000;
        let crafted = world.with(4, |member, wall, outs| member.write_unchecked(frame::GONE, &[], Gone { upto: 1, heads }.encode_to_vec(), wall, outs)).unwrap();
        let taken = world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 10_000, |world| world.member(1).leads() && (2..5).all(|node| world.member(node).state().term() == 2));
        assert!(taken, "the second machine leads term 2 on the word of the three others");
        let claim = world.member(1).entry(1, world.member(1).state().term_from()).and_then(crate::state::EpochState::claim_of).expect("its claim");
        assert!(!claim.gone.iter().any(|word| word.author == 4), "the fifth machine's word is no part of it: {:?} (crafted at {})", claim.gone, crafted.seq);
    }

    /// A word that names an entry its reader does not hold is waited for
    /// as long as a fetch is: the entry may be on its way, and what a
    /// member held when it found the leader gone stays in effect with its
    /// word. A claim written the moment it was due would have left the
    /// word out, and ended the leader's log before the entry.
    #[test]
    fn a_word_whose_entries_are_on_their_way_is_waited_for() {
        let mut world = settled_world(46, 5);
        // The leader's last task reaches the fourth machine alone, which
        // shares the bus with the others and no link: nothing is fetched
        // from it.
        for other in [1, 2, 4] {
            world.cut(0, other);
            world.cut_link(3, other);
        }
        let last = world.send(0, frame::TASK, &[3], b"count the entries").unwrap();
        assert!(world.run_until(2_000, |world| world.member(3).heads()[0] == last.seq));
        world.crash(0, true);
        // The fifth machine is cut off: three members say the leader is
        // gone, and the second machine holds the logs as far as two of
        // those words name them, which is no majority of five.
        world.isolate(4);
        let said = |world: &World, by: usize| world.nodes[1].events.contains(&Event::Gone { member: by, upto: 1 });
        assert!(world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 5_000, |world| (1..4).all(|by| said(world, by))));
        world.run(1_000);
        assert_eq!(world.member(1).state().term(), 1);
        // The fifth machine is back and says so too. The claim is due: it
        // waits for the entry the fourth machine's word names.
        for other in [1, 2, 3] {
            world.heal(4, other);
        }
        world.cut_link(4, 3);
        assert!(world.run_until(5_000, |world| said(world, 4)));
        world.run(1_000);
        assert_eq!((world.member(1).state().term(), world.member(1).heads()[0]), (1, last.seq - 1), "the claim waits for the task");
        world.heal(1, 3);
        assert!(world.run_until(FETCH_WAIT_MS, |world| world.member(1).leads()), "the task is here, and the claim is written");
        assert!(world.run_until(10_000, |world| (2..5).all(|node| world.member(node).state().term() == 2)));
        for node in 1..5 {
            assert_eq!(world.member(node).state().fence(1), Some(last.seq), "machine {node}: the first leader's log ends with its task");
        }
        assert_eq!(world.verdict(3, last), Some(None));
        let claim = world.member(1).entry(1, world.member(1).state().term_from()).and_then(crate::state::EpochState::claim_of).expect("its claim");
        assert_eq!(claim.gone.len(), 4, "it rests on every member's word");
    }

    /// A start that reads its own log back from the members is told how
    /// far that log goes by what a member asks it for. A member asks a
    /// log's author for what members said they hold, never for what a
    /// claim names: the claim's word reached the start through a member
    /// that believed nothing of it, and the start was back never.
    #[test]
    fn a_start_that_reads_its_own_log_back_is_not_held_by_what_a_claim_says_of_it() {
        let mut world = settled_world(47, 5);
        let crafted = claims_more_than_was_written(&mut world, 4);
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.member(node).heads()[4] == crafted.seq)));
        let held = world.member(1).heads()[0];
        world.lose(0);
        world.start(0);
        assert!(world.run_until(REJOIN_WAIT_MS + 10_000, |world| !world.member(0).is_recovering()), "it is back");
        assert!(world.run_until(5_000, |world| world.member(0).heads()[0] == held + 1 && world.agree()), "its own log, then the key of this start");
        no_two_histories(&world);
    }

    /// A member that missed entries fetches them over a link: from their
    /// author, or from whoever holds them.
    #[test]
    fn a_gap_in_a_members_log_is_fetched_over_a_link() {
        let mut world = settled_world(17, 3);
        world.isolate(2);
        let sent: Vec<EntryRef> = (0..5).map(|n| world.send(0, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap()).collect();
        world.run(1_000);
        assert_eq!(world.member(2).heads()[0], sent[0].seq - 1, "nothing arrived");
        // Its link to the author stays cut: the second machine has them.
        world.heal(1, 2);
        world.heal(2, 1);
        assert!(world.run_until(10_000, |world| world.member(2).heads()[0] == sent[4].seq), "fetched from the member that holds them");
        assert!(!world.member(2).linked_to(0));
        for at in &sent {
            assert!(world.was_handed(2, *at));
        }
        let order: Vec<u64> = world.nodes[2].delivered.iter().map(|entry| entry.body.seq).collect();
        assert_eq!(order, sent.iter().map(|at| at.seq).collect::<Vec<_>>(), "in the order they were written");
    }

    /// With no bus at all the epoch works: the members meet, the leader's
    /// key generation is settled, a task and its report pass, and a
    /// takeover comes about, all over links.
    #[test]
    fn every_exchange_completes_over_links_alone() {
        let mut world = World::new(18, 3);
        world.bus = false;
        assert!(world.run_until(10_000, |world| world.agree() && (0..3).all(|node| world.member(node).sealing() == Some(FIRST_KEY))));
        let task = world.send(0, frame::TASK, &[1], b"over a link").unwrap();
        assert!(world.run_until(2_000, |world| world.was_handed(1, task)));
        let report = world.send(1, frame::REPORT, &[0], b"done").unwrap();
        assert!(world.run_until(2_000, |world| world.was_handed(0, report)));
        assert!((0..3).all(|node| world.member(node).heard_on_the_bus((node + 1) % 3).is_none()), "nothing was heard on a bus");
        world.crash(0, true);
        assert!(world.run_until(40_000, |world| world.member(1).leads() && world.member(2).state().term() == 2));
    }

    /// A datagram is taken once. The same bytes again are refused before
    /// anything is opened, and so is one that was altered on the way, in
    /// its header or in what is sealed.
    #[test]
    fn a_replayed_datagram_is_refused() {
        let mut world = settled_world(19, 3);
        world.record = true;
        world.run(2_500);
        world.record = false;
        let of_the_leader: Vec<Vec<u8>> = world.datagrams.iter().filter(|(from, _)| *from == 0).map(|(_, bytes)| bytes.clone()).collect();
        assert!(of_the_leader.len() >= 2, "the leader's pulses");
        for bytes in &of_the_leader {
            assert!(!world.inject(1, bytes), "the second machine took it when the bus carried it");
        }
        // A machine that never saw them takes one, once.
        world.isolate(2);
        world.record = true;
        world.run(1_500);
        world.record = false;
        let unseen = world.datagrams.iter().rev().find(|(from, _)| *from == 0).map(|(_, bytes)| bytes.clone()).unwrap();
        assert!(world.inject(2, &unseen));
        assert!(!world.inject(2, &unseen), "the same bytes again");
    }

    #[test]
    fn a_datagram_altered_on_the_way_is_refused() {
        let mut world = settled_world(20, 3);
        world.isolate(2);
        world.record = true;
        world.run(1_500);
        world.record = false;
        let unseen = world.datagrams.iter().rev().find(|(from, _)| *from == 0).map(|(_, bytes)| bytes.clone()).unwrap();
        for place in [5, 12, 30, 39, 40, unseen.len() - 1] {
            let mut altered = unseen.clone();
            altered[place] ^= 0x01;
            assert!(!world.inject(2, &altered), "byte {place}");
        }
        let mut longer = unseen.clone();
        longer.push(0);
        assert!(!world.inject(2, &longer));
        assert!(!world.inject(2, &unseen[..unseen.len() - 1]));
        assert!(world.inject(2, &unseen), "as it was sent it is taken");
    }

    /// A datagram that is not taken leaves nothing behind. A datagram's
    /// header is in the clear, and anyone on the segment can write one that
    /// names the epoch, a member and a start of its own choosing: the key of
    /// a member's start is kept once a datagram of that start was taken,
    /// and never for a header alone.
    #[test]
    fn a_datagram_that_is_not_taken_leaves_no_key_behind() {
        let mut world = settled_world(23, 3);
        world.isolate(2);
        world.record = true;
        world.run(1_500);
        world.record = false;
        let unseen = world.datagrams.iter().rev().find(|(from, _)| *from == 0).map(|(_, bytes)| bytes.clone()).unwrap();
        let kept = world.member(2).sealers_kept();
        assert!(kept >= 2, "its own start's key, and the key of each start it took a datagram of: {kept}");
        for start in 1..=500u64 {
            let mut forged = unseen.clone();
            forged[24..32].copy_from_slice(&(0x5eed_0000_0000_0000 + start).to_be_bytes());
            assert!(!world.inject(2, &forged), "a start no member has");
        }
        assert_eq!(world.member(2).sealers_kept(), kept, "five hundred headers that opened nothing");
        assert!(world.inject(2, &unseen), "as it was sent it is taken");
        assert_eq!(world.member(2).sealers_kept(), kept, "under the key that was kept already");
    }

    /// A pulse counts for who is heard only under a start that was met
    /// over a link: what a restarted member sends on the bus opens, and
    /// counts for nothing where its new start has no link.
    #[test]
    fn a_pulse_under_a_start_never_met_over_a_link_counts_for_nothing() {
        let mut world = settled_world(21, 3);
        world.crash(2, true);
        world.cut_link(1, 2);
        world.start(2);
        assert!(world.run_until(10_000, |world| world.member(2).sealing() == Some(FIRST_KEY) && world.member(0).hears(2, world.time())));
        assert!(world.run_until(10_000, |world| world.member(1).heads()[2] == 2), "the key of its new start reaches the second machine");
        world.run(3_000);
        assert!(world.member(1).heard_on_the_bus(2).is_some_and(|at| world.time().since(at) < 1_500), "its pulses open at the second machine");
        assert!(!world.member(1).hears(2, world.time()), "and count for nothing: this start was never met there");
        world.heal(1, 2);
        assert!(world.run_until(5_000, |world| world.member(1).hears(2, world.time())), "met over a link, it is heard");
    }

    /// A member that holds the epoch's key moves no other member's replay
    /// window and keeps no member heard that is gone. Every holder of a
    /// generation's key derives every member's key of it, so it can seal
    /// a message another member signed again, under a counter of its
    /// choosing. One old pulse or entry sealed so with a counter at the
    /// top of the range was taken, and every later datagram of that
    /// member's start was refused there as seen before; and with the
    /// pulses of two starts of a leader that was started again, sealed
    /// again by turns, each replaced the other as that leader's newest
    /// word, so that a leader that had stopped was heard for as long as
    /// they came and nobody found it gone (the second look at the swarm,
    /// 2026-12-17). A message the bus brought before, or one of a start
    /// before the member's newest, moves nothing.
    #[test]
    fn a_holder_of_the_key_moves_no_other_members_window_and_keeps_no_member_heard() {
        // What the leader sealed while `ms` went by: a pulse and an entry of it, as the third machine holds them.
        fn of_the_leader(world: &mut World, ms: u64) -> (Vec<u8>, Vec<u8>) {
            world.datagrams.clear();
            world.record = true;
            world.send(0, frame::FINDING, &[], b"a finding of the leader's").unwrap();
            world.run(ms);
            world.record = false;
            let mut found = (None, None);
            for (from, bytes) in world.datagrams.iter().filter(|(from, _)| *from == 0) {
                let _ = from;
                match world.member(2).sealed_again(bytes, 0) {
                    Some((_, true)) => found.0 = Some(bytes.clone()),
                    Some((_, false)) => found.1 = Some(bytes.clone()),
                    None => {}
                }
            }
            (found.0.expect("a pulse of the leader's"), found.1.expect("an entry of the leader's"))
        }
        let mut world = settled_world(42, 3);
        world.run(3_000);
        let (first_pulse, first_entry) = of_the_leader(&mut world, 2_500);

        // An old pulse and an old entry, sealed again far ahead: neither is taken, and the leader's own datagrams still are.
        let top = u64::MAX - 8;
        for (n, old) in [&first_pulse, &first_entry].into_iter().enumerate() {
            let (forged, _) = world.member(2).sealed_again(old, top + n as u64).unwrap();
            assert!(!world.inject(1, &forged), "what the bus brought before is taken from no datagram");
        }
        world.run(3_000);
        assert!(world.member(1).heard_on_the_bus(0).is_some_and(|at| world.time().since(at) < 1_500), "the leader's own datagrams are taken as before");

        // Another epoch. Its leader is started again: a second start, with pulses of its own.
        let mut world = settled_world(43, 3);
        world.run(3_000);
        let (first_pulse, _) = of_the_leader(&mut world, 2_500);
        world.crash(0, true);
        world.start(0);
        assert!(world.run_until(20_000, |world| world.member(1).hears(0, world.time()) && world.member(0).may_write()), "the leader is back");
        world.run(2_000);
        let (second_pulse, _) = of_the_leader(&mut world, 2_500);
        // Then it stops for good, and the third machine seals its old pulses again by turns.
        world.crash(0, true);
        let mut counter = 1 << 40;
        for _ in 0..40 {
            for old in [&first_pulse, &second_pulse] {
                counter += 1;
                let (forged, _) = world.member(2).sealed_again(old, counter).unwrap();
                world.inject(1, &forged);
            }
            world.run(250);
        }
        assert!(!world.member(1).hears(0, world.time()), "a leader that stopped is not heard for the pulses it sent before");
        assert!(world.member(1).heard_on_the_bus(0).is_none_or(|at| world.time().since(at) > 5_000), "nor on the bus");
    }

    /// A member leaves. The leader removes it and gives the bus a key
    /// generation the member is never handed: what the others send from
    /// then on does not open there.
    #[test]
    fn a_member_that_left_cannot_open_the_next_key_generation() {
        let mut world = settled_world(22, 3);
        assert_eq!(world.with(0, |member, wall, outs| member.leave(wall, "done", outs)).unwrap_err(), "the leader does not leave: promote another member first, or void the epoch");
        world.with(2, |member, wall, outs| member.leave(wall, "done here", outs)).unwrap();
        let next = Generation { term: 1, n: 2 };
        assert!(world.run_until(10_000, |world| [0, 1].iter().all(|node| world.member(*node).sealing() == Some(next))), "the two that remain seal with the next generation");
        for node in [0, 1] {
            assert_eq!(world.member(node).state().current().members, 0b011);
            assert!(world.nodes[node].events.contains(&Event::Removed(2)) && world.nodes[node].events.contains(&Event::Rekeyed(next)));
            assert!(!world.member(node).linked_to(2));
        }
        assert!(!world.member(2).holds_key(next), "it was never handed the key");
        assert!(world.nodes[2].events.contains(&Event::Removed(2)), "it knows it is out");
        assert_eq!(world.send(2, frame::FINDING, &[], b"text").unwrap_err(), "this instance is no member of the epoch any more");

        world.record = true;
        world.run(12_000);
        world.record = false;
        let later: Vec<Vec<u8>> = world.datagrams.iter().filter(|(from, _)| *from == 0).map(|(_, bytes)| bytes.clone()).collect();
        assert!(later.len() >= 10);
        for bytes in later.iter().rev().take(3) {
            assert!(!world.inject(2, bytes), "sealed with a key it does not hold");
        }
        let finding = world.send(1, frame::FINDING, &[], b"between the two").unwrap();
        world.run(500);
        assert!(world.was_handed(0, finding) && !world.was_handed(2, finding));
    }

    /// The leader removes a member on the operator's word: one removal at
    /// a time, each settled before the next is written.
    #[test]
    fn the_leader_removes_one_member_at_a_time() {
        let mut world = settled_world(23, 5);
        assert_eq!(world.with(1, |member, _, _| member.expel(3, "it does not answer")).unwrap_err(), "only the leader removes a member");
        assert_eq!(world.with(0, |member, _, _| member.expel(0, "no")).unwrap_err(), "the leader removes a member other than itself");
        world.with(0, |member, _, _| member.expel(3, "it does not answer")).unwrap();
        world.with(0, |member, _, _| member.expel(4, "nor does it")).unwrap();
        world.run(300);
        let removals = |world: &World| world.member(0).heads()[0] - 2;
        assert_eq!(removals(&world), 1, "the second waits for the first to be settled");
        assert!(world.run_until(10_000, |world| [0, 1, 2].iter().all(|node| world.member(*node).state().current().members == 0b00111)));
        let next = Generation { term: 1, n: 2 };
        assert!(world.run_until(10_000, |world| [0, 1, 2].iter().all(|node| world.member(*node).sealing() == Some(next))), "one key generation after both");
        assert!(!world.member(3).holds_key(next) && !world.member(4).holds_key(next), "which neither of them was handed");
        assert_eq!(world.member(0).heads()[0], 5, "its key, the first generation, two removals, the next generation");
        // Each machine that was removed knows it: it is told that its removal is settled before the links to it
        // close, and is no member of an epoch whose leader it hears no more.
        for removed in [3, 4] {
            assert!(world.run_until(5_000, |world| !world.member(removed).state().current().is_member(removed)), "member {removed} was told of its removal");
        }
    }

    /// A machine that is removed is told so, also when nobody is left to
    /// tell it afterwards. In an epoch of two the member's removal is
    /// settled the moment the member itself holds the entry: the leader
    /// then closes its link and gives the bus another key, and its next
    /// pulse is one the removed machine cannot read. The last thing it is
    /// sent over the link is that its removal is settled. Without it the
    /// machine held the entry that removed it, did not know that it was in
    /// effect, and stayed a member of an epoch whose leader it heard no
    /// more (found on three machines, where the two others were out).
    #[test]
    fn a_machine_that_is_removed_is_told_so_when_nobody_is_left_to_tell_it() {
        // Over several orders of arrival.
        for seed in 1..=24 {
            let mut world = settled_world(seed, 2);
            world.with(0, |member, _, _| member.expel(1, "it idles")).unwrap();
            assert!(world.run_until(10_000, |world| !world.member(0).state().current().is_member(1)), "seed {seed}: the removal is settled at the leader");
            assert!(world.run_until(5_000, |world| !world.member(1).state().current().is_member(1)), "seed {seed}: the machine that was removed knows it");
            assert!(world.member(1).state().ended().is_none(), "seed {seed}: the epoch itself goes on");
        }
    }

    /// How far the leader's log is settled only rises, and a member takes
    /// it from every pulse whose signature holds, a pulse that is not
    /// newer than the last one too. The word a machine is sent as it is
    /// removed can be written in the same moment as the pulse before it: a
    /// member that read it from a newer pulse alone would let it pass.
    #[test]
    fn what_is_settled_is_read_from_a_pulse_of_the_same_moment() {
        let mut world = settled_world(31, 2);
        let at = Time(world.now + 50);
        let (plain, saying) = {
            let leader = world.member(0);
            (leader.pulse_saying(at, 0), leader.pulse_saying(at, 40))
        };
        let before = world.with(1, |member, _, _| member.hears_over_its_link(at, &plain, 0));
        assert!(before < 40, "the leader's log is not settled that far: {before}");
        let after = world.with(1, |member, _, _| member.hears_over_its_link(at, &saying, 0));
        assert_eq!(after, 40, "a pulse of the same moment says how far the log is settled");
        // And never from a pulse whose signature does not hold.
        let mut forged = world.member(0).pulse_saying(Time(at.0 + 1), 90);
        forged.signature[0] ^= 1;
        assert_eq!(world.with(1, |member, _, _| member.hears_over_its_link(Time(at.0 + 1), &forged, 0)), 40);
    }

    /// A member knows how far another member's wall clock is from its own,
    /// by the clock each pulse carries: ahead and behind, as near as the
    /// network's moment allows. It is shown, never an order of anything:
    /// every log converges whatever the clocks say.
    #[test]
    fn a_member_knows_how_far_another_members_clock_is_from_its_own() {
        let mut world = settled_world(32, 3);
        world.nodes[1].skew = 220_000;
        world.nodes[2].skew = -90_000;
        world.run(3_000);
        let near = |ahead: Option<i64>, want: i64| ahead.is_some_and(|ahead| (ahead - want).abs() < 1_000);
        assert!(near(world.member(0).clock_ahead_ms(1), 220_000), "{:?}", world.member(0).clock_ahead_ms(1));
        assert!(near(world.member(0).clock_ahead_ms(2), -90_000), "{:?}", world.member(0).clock_ahead_ms(2));
        assert!(near(world.member(1).clock_ahead_ms(2), -310_000), "{:?}", world.member(1).clock_ahead_ms(2));
        assert!(near(world.member(2).clock_ahead_ms(0), 90_000), "{:?}", world.member(2).clock_ahead_ms(0));
        world.send(0, frame::FINDING, &[], b"clocks apart").unwrap();
        world.run(3_000);
        assert!(world.agree());
    }

    /// A pulse that tells no clock, as an earlier release's, says nothing
    /// of its sender's: what was known of it goes with it.
    #[test]
    fn a_pulse_that_tells_no_clock_says_nothing_of_it() {
        let mut world = settled_world(33, 2);
        world.nodes[0].skew = 240_000;
        world.run(3_000);
        assert!(world.member(1).clock_ahead_ms(0).is_some_and(|ahead| (ahead - 240_000).abs() < 1_000));
        let at = Time(world.now + 50);
        let older = world.member(0).pulse_of_an_earlier_release(at);
        world.with(1, |member, _, _| member.hears_over_its_link(at, &older, 0));
        assert_eq!(world.member(1).clock_ahead_ms(0), None);
    }

    /// Nobody holds a key after every member was restarted: a key is never
    /// on disk. The leader asks its members, and when none answers it
    /// makes the next generation.
    #[test]
    fn after_every_member_restarted_the_leader_makes_a_new_key() {
        let mut world = settled_world(24, 3);
        for node in 0..3 {
            world.crash(node, true);
        }
        for node in 0..3 {
            world.start(node);
        }
        let next = Generation { term: 1, n: 2 };
        assert!(world.run_until(20_000, |world| (0..3).all(|node| world.member(node).sealing() == Some(next))), "the leader made the next generation");
        assert!(world.agree());
        assert_eq!(world.leader(), Some(0), "the term is the one it was");
        world.run(3_000);
        assert!(world.member(1).heard_on_the_bus(2).is_some(), "the bus carries pulses again");
        // One member restarted is handed the key by the others.
        world.crash(1, true);
        world.start(1);
        assert!(world.run_until(5_000, |world| world.member(1).sealing() == Some(next)));
        assert_eq!(world.member(0).state().generation(), next, "no new generation for one restart");
    }

    /// A leader that lost the bus's key and is answered by nobody makes the
    /// next generation, and a removal it wrote that is not settled is
    /// waited for first, as it is where a key is owed: the key goes to the
    /// members that remain. That branch had no such wait: the machine being
    /// removed was handed the key that was then in effect, and the removal
    /// that settled after it owed no further one (the second look at the
    /// swarm, 2026-12-17).
    #[test]
    fn a_leader_that_lost_the_key_waits_for_a_removal_it_wrote_before_it_makes_the_next() {
        let mut world = settled_world(41, 5);
        for node in 0..5 {
            world.crash(node, true);
        }
        for node in 0..5 {
            world.start(node);
        }
        // The leader asks its members for the key, and none holds one.
        assert!(world.run_until(20_000, |world| world.member(0).asked_for_the_key().is_some() && world.member(0).may_write()), "the leader asks for the key");
        let asked = world.member(0).asked_for_the_key().unwrap();
        // A store that takes a moment: an entry is not settled at once.
        world.sync = (300, 400);
        // Just before the leader gives its wait up, its operator removes a member.
        world.run(FETCH_WAIT_MS - 150 - world.time().since(asked));
        world.with(0, |member, _, _| member.expel(3, "it is not wanted")).unwrap();
        let remain = [0, 1, 2, 4];
        let done = world.run_until(40_000, |world| {
            let leader = world.member(0);
            leader.state().current().members == 0b10111 && leader.sealing().is_some_and(|key| key != FIRST_KEY) && remain.iter().all(|node| world.member(*node).sealing() == leader.sealing())
        });
        assert!(done, "the machine is removed, and the members that remain seal with a new key");
        let in_effect = world.member(0).state().generation();
        assert_eq!(world.member(0).sealing(), Some(in_effect));
        assert!(!world.member(3).holds_key(in_effect), "the machine that was removed was never handed the key in effect");
        assert!(world.nodes[3].events.contains(&Event::Removed(3)), "it knows it is out");
    }

    /// A machine whose disk went back in time finds that its peers hold
    /// more of its own log than it does, and fetches its own entries
    /// before it writes anything beside them.
    #[test]
    fn a_member_whose_log_is_ahead_elsewhere_fetches_its_own_entries_before_it_writes() {
        let mut world = settled_world(25, 3);
        for n in 0..3 {
            world.send(2, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(1_000);
        world.crash(2, true);
        let held = world.nodes[2].disk[2].len();
        world.nodes[2].disk[2].truncate(held - 2);
        world.start(2);
        assert!(world.run_until(10_000, |world| world.agree() && world.member(2).heads()[2] == held as u64 + 1), "its own entries, then the key of this start");
        assert!((0..3).all(|node| !world.member(node).is_forked(2)));
        world.send(2, frame::FINDING, &[], b"and on").unwrap();
    }

    /// A machine that wrote beside what its peers hold of its log (a
    /// backup restored on a machine nobody could reach in time, a cloned
    /// disk) has two histories. Its peers take nothing more of it, show it
    /// the entry they hold, and it writes nothing more.
    #[test]
    fn two_entries_of_one_author_at_one_place_stop_that_author() {
        let mut world = settled_world(26, 3);
        for n in 0..3 {
            world.send(2, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(1_000);
        world.crash(2, true);
        let held = world.nodes[2].disk[2].len();
        world.nodes[2].disk[2].truncate(held - 2);
        world.isolate(2);
        world.start(2);
        world.run(8_000);
        assert_eq!(world.member(2).heads()[2], held as u64 - 1, "alone, it wrote its key where its peers hold a finding");

        world.heal_all();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| world.member(node).is_forked(2))), "every member finds the two histories");
        assert!(world.nodes[0].events.contains(&Event::Forked(2)) && world.nodes[2].events.contains(&Event::Forked(2)));
        assert_eq!(
            world.send(2, frame::FINDING, &[], b"text").unwrap_err(),
            "this machine's own log has two histories (a restored backup, a cloned disk): it writes nothing more in this epoch"
        );
        assert_eq!(world.member(0).heads()[2], held as u64, "its peers keep what they held");
        // The others go on.
        let task = world.send(0, frame::TASK, &[1], b"without the third").unwrap();
        world.run(500);
        assert!(world.was_handed(1, task));
    }

    /// Five machines; the fifth writes findings, the last of which the
    /// fourth does not get (it is cut off meanwhile). Then the fifth
    /// machine's disk goes back and it writes alone: two histories, which
    /// every member finds. The members hold its first history, the fourth
    /// one entry short of the others.
    fn two_histories_with_one_member_an_entry_short(seed: u64) -> (World, u64) {
        let mut world = settled_world(seed, 5);
        for n in 0..2 {
            world.send(4, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(1_000);
        world.isolate(3);
        world.send(4, frame::FINDING, &[], b"the finding the fourth machine misses").unwrap();
        world.run(1_000);
        world.crash(4, true);
        let held = world.nodes[4].disk[4].len();
        world.nodes[4].disk[4].truncate(held - 2);
        world.isolate(4);
        world.start(4);
        world.run(REJOIN_WAIT_MS + 3_000);
        assert_eq!(world.member(4).heads()[4], held as u64 - 1, "alone, it wrote its key where its peers hold a finding");
        world.heal_all();
        assert!(world.run_until(10_000, |world| (0..5).all(|node| world.member(node).is_forked(4))), "every member finds the two histories");
        world.run(2_000);
        (world, held as u64)
    }

    /// After two histories of a machine are found, the lead still passes
    /// to every member. A member takes nothing more of such a machine's
    /// log, and the members hold it to different places: a claim names it
    /// as far as its author holds it, so a member that held less could
    /// never judge the claim and stayed in the term before, for good. What
    /// a claim names of such a log is still fetched, where it continues
    /// the history held here.
    #[test]
    fn after_two_histories_are_found_the_lead_still_passes_to_every_member() {
        let (mut world, held) = two_histories_with_one_member_an_entry_short(61);
        assert_eq!((world.member(1).heads()[4], world.member(3).heads()[4]), (held, held - 1), "the fourth machine holds one entry less of it");
        world.crash(0, true);
        let followed = |world: &World| world.member(1).leads() && [2, 3].iter().all(|node| world.member(*node).state().term() == 2);
        let taken = world.run_until(HEARD_WITHIN_MS + FAILOVER_AFTER_MS + 2 * FETCH_WAIT_MS + 10_000, followed);
        assert!(taken, "the second machine leads term 2 and the others follow it: the fourth holds {:?} in term {}", world.member(3).heads(), world.member(3).state().term());
        assert_eq!(world.member(3).heads()[4], held, "the entry the claim names was fetched");
        assert!(!world.member(1).is_held());
        let task = world.send(1, frame::TASK, &[3], b"carry on").unwrap();
        world.run(500);
        assert!(world.was_handed(3, task));
    }

    /// A machine whose disk went back by one entry, and that wrote its key
    /// alone, holds a log as long as its peers' copies: a pulse's heads say
    /// nothing of it. The first link it makes shows the member the entry at
    /// the place the member holds, and every member finds the two
    /// histories; without it its peers would take nothing more of it, and
    /// say nothing.
    #[test]
    fn a_machine_whose_disk_went_back_one_entry_is_found_with_two_histories() {
        let mut world = settled_world(46, 3);
        for n in 0..3 {
            world.send(2, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(1_000);
        world.crash(2, true);
        let held = world.nodes[2].disk[2].len();
        world.nodes[2].disk[2].truncate(held - 1);
        world.isolate(2);
        world.start(2);
        world.run(8_000);
        assert_eq!(world.member(2).heads()[2], held as u64, "alone, it wrote its key where its peers hold a finding");
        assert_eq!(world.member(0).heads()[2], held as u64, "and its log is as long as their copies");
        world.heal_all();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| world.member(node).is_forked(2))), "every member finds the two histories");
        assert!(world.send(2, frame::FINDING, &[], b"no more").unwrap_err().contains("two histories"));
        let task = world.send(0, frame::TASK, &[1], b"without the third").unwrap();
        world.run(500);
        assert!(world.was_handed(1, task), "the others go on");
    }

    /// Nobody takes an entry of a log with two histories, and its machine
    /// writes none: a leader's neither, which would write a removal of its
    /// own accord when a member says that it leaves.
    #[test]
    fn a_leader_whose_log_has_two_histories_writes_no_removal() {
        let mut world = settled_world(46, 3);
        for n in 0..3 {
            world.send(0, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(1_000);
        world.crash(0, true);
        let held = world.nodes[0].disk[0].len();
        world.nodes[0].disk[0].truncate(held - 1);
        world.isolate(0);
        world.start(0);
        world.run(5_000);
        world.heal_all();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| world.member(node).is_forked(0))), "every member finds the two histories");
        assert!(world.member(0).leads());
        let head = world.member(0).heads()[0];
        world.with(2, |member, wall, outs| member.leave(wall, "done here", outs)).unwrap();
        world.run(3_000);
        assert_eq!(world.member(0).heads()[0], head, "it wrote nothing more");
    }

    /// A member that took a machine's other history finds the two as well:
    /// the member that finds them shows every member both entries.
    #[test]
    fn a_member_that_took_the_other_history_of_a_machine_finds_the_two_as_well() {
        let mut world = settled_world(47, 3);
        // The second machine misses the third's last finding.
        world.isolate(1);
        world.send(2, frame::FINDING, &[], b"held by the leader and its author").unwrap();
        world.run(1_000);
        let held = world.member(0).heads()[2];
        assert_eq!(world.member(1).heads()[2], held - 1);
        // Its disk goes back by that finding, and it reaches the second machine alone.
        world.crash(2, true);
        world.nodes[2].disk[2].pop();
        world.heal(1, 2);
        world.cut(0, 2);
        world.start(2);
        assert!(world.run_until(15_000, |world| world.member(1).heads()[2] == held), "it wrote its key where the leader holds the finding, and the second machine took it");
        world.heal_all();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| world.member(node).is_forked(2))), "every member finds the two histories");
    }

    /// A machine that wrote as many entries as it lost, alone, holds a log
    /// as long as its peers' copies, and its newest entry is of a start
    /// they do not know: they cannot verify it. The first entry of that
    /// start, shown with it, shows them the two histories.
    #[test]
    fn a_machine_that_wrote_as_many_entries_as_it_lost_is_found_with_two_histories() {
        let mut world = settled_world(49, 3);
        for n in 0..3 {
            world.send(2, frame::FINDING, &[], format!("finding {n}").as_bytes()).unwrap();
        }
        world.run(1_000);
        world.crash(2, true);
        let held = world.nodes[2].disk[2].len();
        world.nodes[2].disk[2].truncate(held - 3);
        world.isolate(2);
        world.start(2);
        world.run(8_000);
        world.send(2, frame::FINDING, &[], b"written alone").unwrap();
        world.send(2, frame::FINDING, &[], b"written alone again").unwrap();
        world.run(1_000);
        assert_eq!(world.member(2).heads()[2], held as u64, "its key and two findings where its peers hold three findings");
        assert_eq!(world.member(0).heads()[2], held as u64);
        world.heal_all();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| world.member(node).is_forked(2))), "every member finds the two histories");
    }

    /// A member that found two histories of a machine shows both entries
    /// to every member it greets later. A member that took the machine's
    /// other history finds them then, and shows them on: the machine
    /// itself finds them by the entry it does not hold.
    #[test]
    fn two_histories_found_are_shown_to_every_member_greeted_later() {
        let mut world = settled_world(50, 3);
        world.isolate(1);
        world.send(2, frame::FINDING, &[], b"held by the leader and its author").unwrap();
        world.run(1_000);
        let held = world.member(0).heads()[2];
        world.crash(2, true);
        world.nodes[2].disk[2].pop();
        world.heal(1, 2);
        world.cut(0, 2);
        world.start(2);
        assert!(world.run_until(15_000, |world| world.member(1).heads()[2] == held), "it wrote its key where the leader holds the finding, and the second machine took it");
        // The leader meets it and finds the two histories; the link is cut before what it shows arrives.
        world.heal(0, 2);
        assert!(world.run_until(10_000, |world| world.member(0).is_forked(2)));
        world.cut(0, 2);
        world.run(1_000);
        assert!(!world.member(1).is_forked(2) && !world.member(2).is_forked(2), "nobody else was shown them");
        world.heal(0, 1);
        assert!(world.run_until(10_000, |world| world.member(1).is_forked(2)), "the second machine finds them once the leader greets it");
        assert!(world.run_until(5_000, |world| world.member(2).is_forked(2)), "and the machine itself, by the entry the second machine was shown");
    }

    /// The member that finds two histories shows them at once to every
    /// member it is linked with, not to their author alone: a member that
    /// holds the author's other history and no link to the author finds
    /// them then.
    #[test]
    fn two_histories_found_are_shown_at_once_to_every_member_linked() {
        let mut world = settled_world(51, 3);
        world.isolate(1);
        world.send(2, frame::FINDING, &[], b"held by the leader and its author").unwrap();
        world.run(1_000);
        let held = world.member(0).heads()[2];
        world.crash(2, true);
        world.nodes[2].disk[2].pop();
        world.heal(1, 2);
        world.cut(0, 2);
        world.start(2);
        assert!(world.run_until(15_000, |world| world.member(1).heads()[2] == held), "the second machine took its key");
        // The second machine is linked with the leader and no longer with the third.
        world.cut(1, 2);
        world.heal(0, 1);
        world.run(2_000);
        assert!((0..3).all(|node| !world.member(node).is_forked(2)), "two copies as long: nothing shows yet");
        world.heal(0, 2);
        assert!(world.run_until(10_000, |world| world.member(0).is_forked(2)), "the leader meets the third machine and finds them");
        assert!(world.run_until(5_000, |world| world.member(1).is_forked(2)), "and shows them to the second machine at once");
    }

    /// A start's key goes on every link, not on the bus alone. A member
    /// that came to hold another entry in its place after the start
    /// greeted it, while the bus lost the key, finds the two histories by
    /// it; and so does the machine itself, which reaches no other member.
    #[test]
    fn a_starts_key_goes_on_every_link_and_the_bus_losing_it_hides_no_second_history() {
        let mut world = settled_world(48, 3);
        world.isolate(1);
        world.send(2, frame::FINDING, &[], b"held by the leader and its author").unwrap();
        world.run(1_000);
        let held = world.member(0).heads()[2];
        let (finding, hash) = world.member(0).entry(2, held).map(|entry| (entry.envelope.clone(), entry.hash)).unwrap();
        world.crash(2, true);
        world.nodes[2].disk[2].pop();
        // The third machine reaches the second alone, and the second holds one entry less of its log.
        world.heal(1, 2);
        world.cut(0, 2);
        world.start(2);
        assert!(world.run_until(15_000, |world| world.member(2).written(2) == held), "it writes its key after the wait");
        // The key is not on disk yet. The second machine takes the leader's finding in its place (a member it
        // reaches handed it on), and the bus loses what is sent while the key is published.
        let link = world.links.iter().find(|(_, ends)| **ends == (1, 2) || **ends == (2, 1)).map(|(id, _)| *id).expect("the two are linked");
        let now = world.time();
        world.with(1, |member, _, outs| member.link_frame(now, link, LinkFrame { frame: Some(crate::proto::link_frame::Frame::Entry(finding)) }, outs));
        world.loss = 1_000;
        world.run(20);
        world.loss = 0;
        assert!(world.member(1).is_forked(2) || world.member(1).entry(2, held).map(|entry| entry.hash) == Some(hash), "it holds the finding in the key's place");
        assert!(world.run_until(5_000, |world| world.member(1).is_forked(2)), "the second machine finds the two histories by the key");
        assert!(world.run_until(5_000, |world| world.member(2).is_forked(2)), "and so does the machine itself");
    }

    /// What the brain was handed is owed until it acknowledges it: a
    /// service that is restarted hands it over again, and what was
    /// acknowledged never again.
    #[test]
    fn what_the_brain_was_handed_is_owed_until_it_acknowledges_it() {
        let mut world = settled_world(27, 3);
        world.nodes[1].acks = false;
        let first = world.send(0, frame::TASK, &[1], b"first").unwrap();
        let second = world.send(0, frame::FINDING, &[], b"second").unwrap();
        world.run(500);
        let owed = |world: &World| world.member(1).owed().map(|entry| entry.body.seq).collect::<Vec<_>>();
        assert_eq!(owed(&world), [first.seq, second.seq]);
        world.ack(1, second);
        assert_eq!(owed(&world), [first.seq], "one acknowledged out of its order");

        world.crash(1, true);
        world.nodes[1].delivered.clear();
        world.start(1);
        assert!(world.run_until(10_000, |world| world.was_handed(1, first)), "handed over again by the service that was restarted");
        assert!(!world.was_handed(1, second), "what was acknowledged is not");
        world.ack(1, first);
        assert_eq!(owed(&world), Vec::<u64>::new());
    }

    /// The operator ends the epoch from any member, and it is over where
    /// the word is held; the leader declares it satisfied, and it is over
    /// once a majority holds that. Nothing is written afterwards.
    #[test]
    fn an_epoch_ends_by_any_members_void_or_the_leaders_word() {
        let mut world = settled_world(28, 3);
        world.with(2, |member, wall, outs| member.void(wall, "enough", outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.member(node).state().ended() == Some(Outcome::Voided))));
        assert_eq!(world.send(0, frame::TASK, &[1], b"text").unwrap_err(), "the epoch has ended (voided)");
        assert!((0..3).all(|node| world.nodes[node].events.iter().filter(|event| matches!(event, Event::Ended(_))).count() == 1));

        let mut world = settled_world(29, 3);
        assert_eq!(
            world.with(1, |member, wall, outs| member.declare(wall, Outcome::Satisfied, "done", outs)).unwrap_err(),
            "the kind \"declare\" is the leader's, and this instance does not lead"
        );
        world.with(0, |member, wall, outs| member.declare(wall, Outcome::Satisfied, "the archives agree", outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.member(node).state().ended() == Some(Outcome::Satisfied))));
        // A member that was away when it ended learns it when it is back.
        let mut world = settled_world(30, 3);
        world.crash(2, true);
        world.with(0, |member, wall, outs| member.declare(wall, Outcome::Broken, "no way on", outs)).unwrap();
        world.run(3_000);
        world.start(2);
        assert!(world.run_until(10_000, |world| world.member(2).state().ended() == Some(Outcome::Broken)));
    }

    /// Nothing a member puts on the bus is larger than the bus carries: an
    /// entry that would be goes over the links.
    #[test]
    fn no_datagram_is_larger_than_the_bus_carries() {
        let mut world = settled_world(31, 5);
        for size in [1usize, 600, 899, 900, 901, 2_000, 60_000] {
            let sent = world.send(0, frame::FINDING, &[], &vec![b'x'; size]).unwrap();
            assert!(world.run_until(3_000, |world| (1..5).all(|node| world.was_handed(node, sent))), "{size} bytes");
        }
        assert!(world.largest_datagram <= crate::wire::DATAGRAM_MAX, "{}", world.largest_datagram);
        assert!(world.largest_datagram > 1_000, "an entry of 900 bytes went on the bus: {}", world.largest_datagram);
    }
}

/// Runs of many minutes in which the network and the machines do what a
/// seed says: partitions, cuts, a bus that is lost, crashes with and
/// without what was not synced, brains that go away, and the members'
/// work and the operators' acts meanwhile. In the end the network heals,
/// every machine runs, and the members have to agree.
#[cfg(test)]
mod chaos {
    use std::collections::BTreeMap;

    use super::*;
    use crate::frame::{self, Class};
    use crate::proto::{Claim, Frame, Gone, KindDecl, Sender};
    use crate::state::EpochState;

    pub(super) struct Run {
        pub(super) world: World,
        /// By term: how far its leader said a majority held its log.
        pub(super) settled: BTreeMap<u64, u64>,
        pub(super) at_rest: bool,
        /// How many times a machine lost its swarm directory.
        pub(super) lost: usize,
        /// How many claims and words were written that name more of a log
        /// than their author held.
        pub(super) overstated: usize,
        /// What a run with ledgers did beside.
        pub(super) ledgers: Ledgers,
    }

    fn leaders(world: &World) -> Vec<usize> {
        world.up().into_iter().filter(|node| world.member(*node).leads()).collect()
    }

    fn note(world: &World, settled: &mut BTreeMap<u64, u64>) {
        for node in leaders(world) {
            let member = world.member(node);
            // A term counts once something of it is settled: its claim.
            if member.settled() >= member.state().term_from() {
                let highest = settled.entry(member.state().term()).or_insert(0);
                *highest = (*highest).max(member.settled());
            }
        }
    }

    fn one_more_kind(frame: &Frame) -> Option<Frame> {
        const NAMES: [&str; 3] = ["challenge", "yield", "merge"];
        let name = NAMES.iter().find(|name| frame.kinds.iter().all(|kind| kind.name != **name))?;
        let mut next = frame.clone();
        next.kinds.push(KindDecl {
            name: (*name).to_string(),
            may_send: Sender::Any as i32,
            expects_answer: false,
            max_bytes: 2048,
            meaning: "A kind the members agreed on.".to_string(),
            ordinal: 0,
            by: 0,
        });
        Some(next)
    }

    /// A machine loses its swarm directory where a crash would have stopped
    /// it, and comes back on a network that is whole with every machine
    /// running: what it wrote is on a machine it reaches. (The one case
    /// it cannot tell, its newest entry on a machine it does not reach,
    /// has a test of its own.)
    fn lose(world: &mut World, node: usize) {
        world.lose(node);
        world.heal_all();
        let down: Vec<usize> = (0..world.machines()).filter(|other| *other != node && !world.is_up(*other)).collect();
        for other in down {
            world.start(other);
        }
        world.start(node);
        world.run_until(60_000, |world| !world.member(node).is_recovering());
    }

    /// Stops a machine as a crash does, or, in the runs where machines
    /// lose their swarm directory, at times that way: a member of an epoch
    /// that is not over, the one a member hands its charter back to. A run
    /// without draws nothing more of its seed.
    fn stop(world: &mut World, rng: &mut Rng, loses: bool, lost: &mut usize, node: usize, synced: bool) {
        let running = |world: &World| world.up().iter().all(|up| world.member(*up).state().ended().is_none());
        if loses && rng.chance(300) && members(world).contains(&node) && running(world) {
            *lost += 1;
            lose(world, node);
        } else {
            world.crash(node, synced);
        }
    }

    fn act(world: &mut World, rng: &mut Rng, promotes: bool, loses: bool, lost: &mut usize) {
        let machines = world.machines();
        let any = |rng: &mut Rng| rng.below(machines as u64) as usize;
        match rng.below(25) {
            // The machine that leads goes: cut off, or stopped.
            22..=24 => {
                for node in leaders(world) {
                    if rng.chance(500) {
                        world.isolate(node);
                    } else {
                        let synced = rng.chance(500);
                        stop(world, rng, loses, lost, node, synced);
                    }
                }
            }
            0 | 1 => {
                let node = any(rng);
                world.isolate(node);
            }
            2 | 3 => world.heal_all(),
            4 => {
                let side: Vec<bool> = (0..machines).map(|_| rng.chance(500)).collect();
                for a in 0..machines {
                    for b in 0..a {
                        if side[a] == side[b] { world.heal(a, b) } else { world.cut(a, b) }
                    }
                }
            }
            5 => {
                let (a, b) = (any(rng), any(rng));
                if a != b {
                    match rng.below(3) {
                        0 => world.cut_link(a, b),
                        1 => world.cut_bus(a, b),
                        _ => world.cut_bus_one_way(a, b),
                    }
                }
            }
            6 | 7 => {
                let node = any(rng);
                if world.is_up(node) {
                    let synced = rng.chance(500);
                    stop(world, rng, loses, lost, node, synced);
                }
            }
            8 | 9 => {
                let node = any(rng);
                if !world.is_up(node) {
                    world.start(node);
                }
            }
            10 => {
                let node = any(rng);
                // One draw, as before: an attached brain sometimes does not
                // answer (its model calls failed), and says it is away.
                let roll = rng.below(1000);
                world.set_brain_answering(node, roll < 600, roll < 400);
            }
            11 => world.bus = !world.bus,
            12..=15 => {
                for node in leaders(world) {
                    let to = any(rng);
                    let size = [20, 200, 880, 3_000][rng.below(4) as usize];
                    let _ = world.send(node, frame::TASK, &[to], &vec![b't'; size]);
                }
            }
            16 | 17 => {
                let node = any(rng);
                if world.is_up(node) {
                    let kind = [frame::FINDING, frame::REPORT, frame::ASK, "challenge"][rng.below(4) as usize];
                    let to: Vec<usize> = if rng.chance(500) { Vec::new() } else { vec![any(rng)] };
                    let _ = world.send(node, kind, &to, b"what a member says");
                }
            }
            18 => {
                for node in leaders(world) {
                    let paused = world.member(node).state().current().paused;
                    let _ = world.with(node, |member, wall, outs| member.pause(wall, !paused, outs));
                }
            }
            19 => {
                for node in leaders(world) {
                    if let Some(next) = one_more_kind(world.member(node).state().frame()) {
                        let _ = world.with(node, |member, wall, outs| member.ratify(wall, None, next, outs));
                    }
                }
            }
            20 => {
                let node = any(rng);
                if world.is_up(node) && world.member(node).state().current().count() > 3 {
                    if world.member(node).leads() {
                        let other = any(rng);
                        let _ = world.with(node, |member, _, _| member.expel(other, "the operator's word"));
                    } else {
                        let _ = world.with(node, |member, wall, outs| member.leave(wall, "done here", outs));
                    }
                }
            }
            _ => {
                let node = any(rng);
                if promotes && world.is_up(node) {
                    let _ = world.with(node, |member, wall, outs| member.promote(wall, outs));
                } else if world.is_up(node) && rng.chance(120) {
                    // One run in some ends: by the leader's word, or by any member's operator.
                    if world.member(node).leads() {
                        let _ = world.with(node, |member, wall, outs| member.declare(wall, crate::proto::Outcome::Satisfied, "done", outs));
                    } else {
                        let _ = world.with(node, |member, wall, outs| member.void(wall, "enough", outs));
                    }
                }
            }
        }
    }

    /// The service of `node` misbehaves: it writes a claim of the next term
    /// it leads, or its word that the leader is gone, naming more of
    /// another machine's log than it holds. An entry or two more, which
    /// are written later and are other entries than it names; or a
    /// thousand, which never are. It overstates and breaks no promise of
    /// its own log (`Member::write_unchecked`). Returns whether it wrote.
    fn overstate(world: &mut World, rng: &mut Rng, node: usize) -> bool {
        if !world.is_up(node) || !world.member(node).may_write() {
            return false;
        }
        let machines = world.machines();
        let other = (node + 1 + rng.below(machines as u64 - 1) as usize) % machines;
        let more = [1, 2, 1_000][rng.below(3) as usize];
        let state = world.member(node).state();
        let term = state.term();
        let (kind, payload) = if rng.chance(500) {
            let Some(next) = (term + 1..=term + machines as u64).find(|next| state.leader_of(*next) == node) else { return false };
            let mut fences = world.fences_of(node);
            for fence in fences.iter_mut().filter(|fence| fence.author as usize == other) {
                fence.seq += more;
                fence.hash = vec![7; 32];
            }
            (frame::CLAIM, Claim { term: next, left: term, fences, gone: Vec::new(), by_operator: rng.chance(500) }.encode_to_vec())
        } else {
            let mut heads = world.member(node).heads().to_vec();
            heads[other] += more;
            (frame::GONE, Gone { upto: term, heads }.encode_to_vec())
        };
        world.with(node, |member, wall, outs| member.write_unchecked(kind, &[], payload, wall, outs)).is_some()
    }

    /// The members as the running machine of the highest term has them.
    pub(super) fn members(world: &World) -> Vec<usize> {
        let Some(ahead) = world.up().into_iter().max_by_key(|node| (world.member(*node).state().term(), world.member(*node).state().applied())) else {
            return Vec::new();
        };
        let view = world.member(ahead).state().current();
        (0..world.machines()).filter(|node| view.is_member(*node)).collect()
    }

    /// Every member runs, they hold the same logs and have the same state,
    /// one of them leads and counts a majority, everything it wrote is
    /// settled, and every entry has its verdict.
    fn at_rest(world: &World) -> bool {
        let members = members(world);
        let Some(first) = members.first().copied() else { return false };
        if !members.iter().all(|node| world.is_up(*node)) {
            return false;
        }
        let state = world.member(first).state();
        let leader = state.leader();
        members.iter().all(|node| {
            let member = world.member(*node);
            member.heads() == world.member(first).heads() && member.state() == state && member.unjudged() == 0
        }) && members.contains(&leader)
            && (state.ended().is_some() || (world.member(leader).leads() && !world.member(leader).is_held() && world.member(leader).settled() == world.member(leader).heads()[leader]))
    }

    pub(super) fn run(seed: u64, promotes: bool, loses: bool) -> Run {
        run_with(seed, promotes, loses, false)
    }

    /// A run; with `overstates`, one in which the service of one member, the
    /// seed's choice, misbehaves ([`overstate`]). A run without draws
    /// nothing more of its seed.
    pub(super) fn run_with(seed: u64, promotes: bool, loses: bool, overstates: bool) -> Run {
        run_all(seed, promotes, loses, overstates, false)
    }

    /// A run in which the machines keep the epoch's ledger: a database
    /// beside each service (one machine in some runs has none), records
    /// written at any moment, databases that stop and come back, services
    /// that start again without what their store kept of what is settled,
    /// and leaders that close the ledger. The rules of the close are
    /// checked while it runs ([`ledgers_hold`]).
    pub(super) fn run_with_ledgers(seed: u64) -> Run {
        run_all(seed, false, false, false, true)
    }

    /// What the machines of a run with ledgers do beside what every run
    /// does.
    fn act_on_ledgers(world: &mut World, rng: &mut Rng, counts: &mut Ledgers) {
        let machines = world.machines();
        for node in 0..machines {
            if rng.chance(450) {
                for _ in 0..1 + rng.below(3) {
                    counts.records += usize::from(world.record(node));
                }
            }
        }
        if rng.chance(80) {
            let node = rng.below(machines as u64) as usize;
            if let Some(ledger) = world.nodes[node].ledger.as_mut() {
                ledger.up = !ledger.up;
            }
        }
        if rng.chance(120) {
            // A service stops before its store kept what it knew settled:
            // what it kept a while ago is there, or nothing is.
            let node = rng.below(machines as u64) as usize;
            if world.is_up(node) {
                world.crash(node, rng.chance(500));
                world.nodes[node].kept = if rng.chance(600) { counts.kept_before.get(node).copied().flatten() } else { None };
                counts.marks_lost += 1;
            }
        }
        counts.kept_before = world.nodes.iter().map(|node| node.kept).collect();
        if rng.chance(160) {
            for node in leaders(world) {
                let asked = world.with(node, |member, wall, outs| member.declare(wall, crate::proto::Outcome::Satisfied, "done", outs));
                counts.closes += usize::from(asked == Ok(crate::member::Declared::Closing));
            }
        }
    }

    /// What the runs with ledgers did, so that they are known to be runs
    /// of what they are meant to be of.
    #[derive(Default)]
    pub(super) struct Ledgers {
        pub(super) records: usize,
        pub(super) marks_lost: usize,
        pub(super) closes: usize,
        /// What each machine's store kept of what is settled a round ago.
        kept_before: Vec<Option<(u64, u64)>>,
    }

    fn run_all(seed: u64, promotes: bool, loses: bool, overstates: bool, ledgers: bool) -> Run {
        let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ 0x00C0_FFEE);
        let machines = 3 + rng.below(3) as usize;
        let mut world = if ledgers {
            // One machine in some runs keeps no ledger.
            let without = rng.chance(150).then(|| rng.below(machines as u64) as usize);
            let mut world = World::made(seed, machines, &(0..machines).map(|node| Some(node) != without).collect::<Vec<_>>());
            world.ledger_every = [1, 5, 30][rng.below(3) as usize];
            world.ledger_page = [u64::MAX, 1, 2][rng.below(3) as usize];
            world
        } else {
            World::new(seed, machines)
        };
        world.loss = rng.below(4) * 30;
        world.twice = rng.below(3) * 20;
        world.delay = (1, [5, 40, 300][rng.below(3) as usize]);
        let mut settled = BTreeMap::new();
        let mut lost = 0;
        let mut overstated = 0;
        let mut counts = Ledgers::default();
        let misbehaves = overstates.then(|| rng.below(machines as u64) as usize);
        world.run(4_000);
        for _ in 0..22 {
            act(&mut world, &mut rng, promotes, loses, &mut lost);
            if let Some(node) = misbehaves
                && rng.chance(400)
            {
                overstated += usize::from(overstate(&mut world, &mut rng, node));
            }
            if ledgers {
                act_on_ledgers(&mut world, &mut rng, &mut counts);
            }
            let mut left = 300 + rng.below(9_000);
            while left > 0 {
                let step = left.min(400);
                world.run(step);
                note(&world, &mut settled);
                if ledgers {
                    ledgers_hold(seed, &world);
                }
                left -= step;
            }
        }
        // The network heals, and every machine runs with its brain.
        world.heal_all();
        world.bus = true;
        world.loss = 0;
        world.twice = 0;
        world.delay = (1, 5);
        world.ledger_every = 1;
        world.ledger_page = u64::MAX;
        for node in 0..machines {
            if !world.is_up(node) {
                world.start(node);
            }
            world.set_brain(node, true);
            if let Some(ledger) = world.nodes[node].ledger.as_mut() {
                ledger.up = true;
            }
        }
        let mut rested = false;
        for _ in 0..600 {
            world.run(500);
            note(&world, &mut settled);
            if ledgers {
                ledgers_hold(seed, &world);
            }
            if at_rest(&world) && !(ledgers && leaders(&world).iter().any(|node| world.member(*node).is_closing())) {
                rested = true;
                break;
            }
        }
        if ledgers {
            // The databases read each other, and each service looks at its own.
            world.run(30_000);
            ledgers_hold(seed, &world);
        }
        Run { world, settled, at_rest: rested, lost, overstated, ledgers: counts }
    }

    /// The members in effect where the epoch ended by its leader's word,
    /// as a running machine whose state ended so has them.
    fn members_at_the_end(world: &World) -> Option<crate::state::View> {
        world.up().into_iter().map(|node| world.member(node).state()).find(|state| state.ended_at().is_some()).map(EpochState::current)
    }

    /// What holds of the ledgers at every moment of a run.
    ///
    /// - Every seal that was asked of a database names the same heads, and
    ///   a database that took its seal holds exactly them.
    /// - No change that a majority of the members in effect at the end
    ///   ever told as held lies past those heads.
    pub(super) fn ledgers_hold(seed: u64, world: &World) {
        let machines = world.machines();
        let kept: Vec<(usize, &SimLedger)> = (0..machines).filter_map(|node| world.nodes[node].ledger.as_ref().map(|ledger| (node, ledger))).collect();
        let seals: Vec<(usize, &Vec<u64>)> = kept.iter().filter_map(|(node, ledger)| ledger.sealed.as_ref().or(ledger.sealing.as_ref()).map(|heads| (*node, heads))).collect();
        let Some((first, heads)) = seals.first().copied() else { return };
        for (node, other) in &seals {
            assert_eq!(*other, heads, "seed {seed}: machines {first} and {node} seal at other heads\n{}", describe_ledgers(world));
        }
        for (node, ledger) in &kept {
            if ledger.sealed.is_some() {
                assert_eq!(&ledger.held, heads, "seed {seed}: machine {node} took its seal and holds other changes\n{}", describe_ledgers(world));
            }
        }
        let Some(view) = members_at_the_end(world) else { return };
        for (stream, head) in heads.iter().enumerate() {
            let told_past = kept.iter().filter(|(node, ledger)| view.is_member(*node) && ledger.told_most[stream] > *head).count();
            assert!(
                told_past < view.majority(),
                "seed {seed}: change {} of machine {stream}'s stream was told as held by {told_past} of {} members and lies outside the seal\n{}",
                head + 1,
                view.count(),
                describe_ledgers(world)
            );
        }
    }

    /// What holds of the ledgers at the end of a run: the databases are
    /// what the epoch's state says. An epoch that ended by its leader's
    /// word with an end of the ledger: every member's database took the
    /// seal. Any other: none was asked to seal, and a member's database is
    /// open or frozen as the state says.
    pub(super) fn check_ledgers(seed: u64, run: &Run) -> Closed {
        let world = &run.world;
        ledgers_hold(seed, world);
        let members = members(world);
        let stand = world.member(members[0]).ledger_stand();
        let said = describe_ledgers(world);
        let with_ledgers: Vec<usize> = members.iter().copied().filter(|node| world.nodes[*node].ledger.is_some()).collect();
        for node in &with_ledgers {
            assert_eq!(world.member(*node).ledger_stand(), stand, "seed {seed}: machine {node} says another stand\n{said}");
            assert!(world.member(*node).state_is_final(), "seed {seed}: machine {node} holds its state for one that may be undone\n{said}");
        }
        let (mut sealed, mut set_aside) = (0, 0);
        for node in (0..world.machines()).filter(|node| world.nodes[*node].ledger.is_some()) {
            let ledger = world.ledger(node);
            let member = members.contains(&node);
            match &stand {
                Stand::Sealed { heads, .. } if member => {
                    assert_eq!(ledger.sealed.as_ref().map(|numbers| ledger_heads(numbers)), Some(heads.clone()), "seed {seed}: machine {node} did not take the seal\n{said}");
                    sealed += 1;
                    set_aside += ledger.discarded.len();
                }
                Stand::Sealed { .. } => {}
                _ => {
                    assert!(ledger.sealed.is_none() && ledger.sealing.is_none(), "seed {seed}: machine {node} was asked to seal an epoch that did not end so\n{said}");
                    if member {
                        match &stand {
                            Stand::Open => assert!(ledger.takes_records(), "seed {seed}: machine {node}'s ledger takes no record in a running epoch\n{said}"),
                            Stand::Frozen(label) if ledger::pause_of(label).is_some() => {
                                assert_eq!(ledger.frozen.as_ref().map(|(under, _)| under), Some(label), "seed {seed}: machine {node}'s ledger is not frozen under the pause\n{said}")
                            }
                            _ => assert!(!ledger.takes_records(), "seed {seed}: machine {node}'s ledger takes records in an epoch that is over\n{said}"),
                        }
                    }
                }
            }
        }
        Closed { sealed, set_aside }
    }

    /// What a run's ledgers came to.
    pub(super) struct Closed {
        /// The members whose database took the epoch's seal.
        pub(super) sealed: usize,
        /// The records those databases set aside.
        pub(super) set_aside: usize,
    }

    fn describe_ledgers(world: &World) -> String {
        let mut text = describe(world);
        for node in 0..world.machines() {
            let Some(ledger) = world.nodes[node].ledger.as_ref() else {
                text.push_str(&format!("  ledger {node}: none\n"));
                continue;
            };
            text.push_str(&format!(
                "  ledger {node}: up {} held {:?} frozen {:?} sealing {:?} sealed {:?} told most {:?} set aside {:?} labels {:?} thaws {}\n",
                ledger.up, ledger.held, ledger.frozen, ledger.sealing, ledger.sealed, ledger.told_most, ledger.discarded, ledger.labels, ledger.thaws
            ));
        }
        text
    }

    fn describe(world: &World) -> String {
        let mut text = format!("at {} ms\n", world.now);
        for node in 0..world.machines() {
            if !world.is_up(node) {
                text.push_str(&format!("  {node}: down\n"));
                continue;
            }
            let member = world.member(node);
            let state = member.state();
            text.push_str(&format!(
                "  {node}: term {} leader {} applied {} settled {} promised {} held {} heads {:?} unjudged {} view {:#b} frame {} paused {} ended {:?} terms {:?}\n",
                state.term(),
                state.leader(),
                state.applied(),
                member.settled(),
                member.promised(),
                member.is_held(),
                member.heads(),
                member.unjudged(),
                state.current().members,
                state.current().frame,
                state.current().paused,
                state.ended(),
                state.former_leaders().iter().map(|(term, leader)| (*term, *leader, state.fence(*term))).collect::<Vec<_>>(),
            ));
        }
        text
    }

    /// What has to hold at the end of a run, whatever happened in it.
    pub(super) fn check(seed: u64, run: &Run, settled_stays: bool) {
        let world = &run.world;
        assert!(run.at_rest, "seed {seed}: the members did not come to rest\n{}", describe(world));
        let members = members(world);
        let state: &EpochState = world.member(members[0]).state();
        // Every log converged, and nobody has two histories.
        for node in &members {
            assert_eq!(world.member(*node).heads(), world.member(members[0]).heads(), "seed {seed}");
            for author in 0..world.machines() {
                assert!(!world.member(*node).is_forked(author), "seed {seed}: machine {author} has two histories at {node}");
                let head = world.member(*node).heads()[author];
                for seq in 1..=head {
                    assert_eq!(world.member(*node).entry(author, seq).map(|entry| entry.hash), world.member(members[0]).entry(author, seq).map(|entry| entry.hash));
                }
            }
        }
        // A term has one leader, and it is the order's.
        for (term, leader) in state.former_leaders() {
            assert_eq!(leader, state.leader_of(term), "seed {seed}: term {term}");
        }
        // What a leader settled is in effect: its term is one of the
        // epoch's, and its log ends for the epoch no earlier.
        if settled_stays {
            for (term, mark) in &run.settled {
                let end = if *term == state.term() { Some(state.applied()) } else { state.fence(*term) };
                assert!(end.is_some_and(|end| end >= *mark), "seed {seed}: term {term} settled its log to {mark}; it ends at {end:?}\n{}", describe(world));
            }
        }
        // Every member has the same verdict on every entry, and the work
        // in effect reached the intelligence of each member it names. A
        // claim has one verdict as well, or none on any machine: one that
        // names more of a log than was written is judged by nobody, and
        // none is left that could be judged.
        let reference = world.member(members[0]);
        for node in &members {
            assert_eq!(world.member(*node).claims_not_judged().1, 0, "seed {seed}: machine {node} holds a claim it could judge and did not\n{}", describe(world));
        }
        for author in 0..world.machines() {
            for seq in 1..=reference.heads()[author] {
                let entry = reference.entry(author, seq).unwrap();
                let kind = entry.body.kind.as_str();
                let at = EntryRef { author: author as u32, seq };
                if kind == frame::CLAIM {
                    let verdict = world.verdict(members[0], at);
                    for node in &members {
                        assert_eq!(world.verdict(*node, at), verdict, "seed {seed}: the claim {at:?} at machine {node}\n{}", describe(world));
                    }
                }
                if matches!(kind, frame::KEY | frame::CLAIM | frame::GONE) {
                    continue;
                }
                let verdict = world.verdict(members[0], at);
                assert!(verdict.is_some(), "seed {seed}: {at:?} ({kind}) has no verdict");
                for node in &members {
                    assert_eq!(world.verdict(*node, at), verdict, "seed {seed}: {at:?} ({kind}) at machine {node}\n{}", describe(world));
                }
                let work = frame::rule(state.frame(), kind).is_some_and(|rule| rule.class == Class::Work);
                if verdict == Some(None) && work {
                    for node in members.iter().filter(|node| **node != author) {
                        let named = entry.body.to.is_empty() || entry.body.to.contains(&(*node as u32));
                        assert_eq!(world.was_handed(*node, at), named, "seed {seed}: {at:?} ({kind}) and machine {node}");
                    }
                }
            }
        }
    }

    fn digest(world: &World) -> String {
        let mut text = String::new();
        for node in 0..world.machines() {
            text.push_str(&format!("{node}: {:?} {:?}\n", world.is_up(node).then(|| world.member(node).heads().to_vec()), world.nodes[node].events));
        }
        text
    }

    /// A run is a function of its seed: the same seed gives the same run,
    /// to the last event of every machine.
    #[test]
    fn the_same_seed_gives_the_same_run() {
        let first = run(7, false, false);
        let second = run(7, false, false);
        assert_eq!(first.world.now, second.world.now);
        assert_eq!(digest(&first.world), digest(&second.world));
        let other = run(8, false, false);
        assert_ne!(digest(&first.world), digest(&other.world), "another seed is another run");
    }

    /// Across two hundred runs, each with its own network and its own
    /// misfortunes: no term has two leaders, every log converges, every
    /// member has the same state and the same verdict on every entry, the
    /// work in effect reached everyone it names, and nothing a leader
    /// settled is lost.
    #[test]
    fn across_two_hundred_seeds_no_term_has_two_leaders_and_every_log_converges() {
        let (mut takeovers, mut removed, mut ended, mut settled) = (0, 0, 0, 0);
        for seed in 1..=200 {
            let run = run(seed, false, false);
            check(seed, &run, true);
            let members = members(&run.world);
            let state = run.world.member(members[0]).state();
            takeovers += state.former_leaders().len() - 1;
            removed += run.world.machines() - members.len();
            ended += usize::from(state.ended().is_some());
            settled += run.settled.len();
        }
        // The runs are of what they are meant to be of.
        assert!(takeovers >= 60, "{takeovers} takeovers");
        assert!(settled >= 200 && removed >= 20 && ended >= 5, "{settled} terms with something settled, {removed} members removed, {ended} epochs ended");
    }

    /// With operators who promote members at any moment, what a leader
    /// settled can end outside a later term (the operator's word is
    /// taken as it is); the members agree in the end all the same.
    #[test]
    fn with_operators_promoting_at_any_moment_the_members_still_agree() {
        let (mut promoted, mut rebuilt) = (0, 0);
        for seed in 1_001..=1_060 {
            let run = run(seed, true, false);
            check(seed, &run, false);
            let world = &run.world;
            let members = members(world);
            promoted += usize::from(world.member(members[0]).state().term() > 1);
            rebuilt += world.nodes.iter().filter(|node| node.events.contains(&Event::Rebuilt)).count();
        }
        assert!(promoted >= 30 && rebuilt >= 3, "{promoted} runs with a later term, {rebuilt} machines that judged every entry again");
    }

    /// Across a hundred runs in which the service of one member overstates
    /// the logs, in claims and in its word that the leader is gone: the
    /// members come to rest, what a leader settled stays, every claim has
    /// the same verdict on every machine or none on any, and the lead
    /// passes on meanwhile. A claim that names what was never written is
    /// judged by nobody and holds up nothing.
    #[test]
    fn across_a_hundred_seeds_a_member_that_overstates_the_logs_holds_up_nobody() {
        let (mut overstated, mut not_judged, mut takeovers) = (0, 0, 0);
        for seed in 3_001..=3_100 {
            let run = run_with(seed, false, false, true);
            check(seed, &run, true);
            let members = members(&run.world);
            overstated += run.overstated;
            not_judged += run.world.member(members[0]).claims_not_judged().0;
            takeovers += run.world.member(members[0]).state().former_leaders().len() - 1;
        }
        // The runs are of what they are meant to be of.
        assert!(overstated >= 300 && not_judged >= 40 && takeovers >= 60, "{overstated} claims and words that overstate, {not_judged} claims judged by nobody, {takeovers} takeovers");
    }

    /// Across two hundred runs in which the machines keep the epoch's
    /// ledger, write records at any moment and close it: every seal names
    /// the same heads, no change that a majority of the members in effect
    /// at the end ever told as held lies outside them, nothing is sealed
    /// where the epoch did not end by its leader's word, and at the end
    /// each database is what the epoch's state says. Everything the runs
    /// without a ledger show holds as well.
    #[test]
    fn across_two_hundred_seeds_every_ledger_is_sealed_at_the_same_heads_and_nothing_a_majority_held_is_outside() {
        let (mut records, mut marks_lost, mut closes, mut sealed_runs, mut sealed, mut set_aside, mut refused, mut takeovers) = (0, 0, 0, 0, 0, 0, 0, 0);
        for seed in 4_001..=4_200 {
            let run = run_with_ledgers(seed);
            check(seed, &run, true);
            let closed = check_ledgers(seed, &run);
            records += run.ledgers.records;
            marks_lost += run.ledgers.marks_lost;
            closes += run.ledgers.closes;
            sealed_runs += usize::from(closed.sealed > 0);
            sealed += closed.sealed;
            set_aside += closed.set_aside;
            refused += run.world.nodes.iter().map(|node| node.events.iter().filter(|event| matches!(event, Event::CloseRefused(_))).count()).sum::<usize>();
            takeovers += run.world.member(members(&run.world)[0]).state().former_leaders().len() - 1;
        }
        let said = format!(
            "{records} records, {closes} closes begun, {marks_lost} starts without what was settled, {sealed_runs} epochs sealed at {sealed} machines, {set_aside} records set aside, {refused} closes refused, {takeovers} takeovers"
        );
        // The runs are of what they are meant to be of.
        assert!(records >= 4_000 && closes >= 120 && marks_lost >= 250, "{said}");
        assert!(sealed_runs >= 50 && sealed >= 200 && set_aside >= 40 && refused >= 50 && takeovers >= 60, "{said}");
    }

    /// Across a hundred runs in which machines also lose their swarm
    /// directory and come back: each reads its own log back from its
    /// members, no log has two histories, and everything the runs without
    /// a loss show holds as well.
    #[test]
    fn across_a_hundred_seeds_a_machine_that_lost_its_directory_comes_back_and_no_log_has_two_histories() {
        let (mut lost, mut back) = (0, 0);
        for seed in 2_001..=2_100 {
            let run = run(seed, false, true);
            check(seed, &run, true);
            assert!(run.world.nodes.iter().all(|node| !node.lost), "seed {seed}: a machine still reads its own log back\n{}", describe(&run.world));
            lost += run.lost;
            back += run.world.nodes.iter().map(|node| node.events.iter().filter(|event| **event == Event::Recovered).count()).sum::<usize>();
        }
        assert!(lost >= 50 && back == lost, "{lost} directories lost, {back} starts back");
    }
}

/// The epoch's ledger and its close, with a ledger database beside each
/// machine's service ([`SimLedger`]): the leader pauses, gathers and
/// declares; the members seal where the `declare` says.
#[cfg(test)]
mod ledgers {
    use super::*;
    use crate::frame;
    use crate::id::Generation;
    use crate::member::{CloseFault, Declared};
    use crate::proto::{Declare, LedgerStatement, Outcome};
    use crate::time::{FAILOVER_AFTER_MS, HEARD_WITHIN_MS, LEASE_MS, LEDGER_AGAIN_MS};

    /// A world whose members have met and agree, each with a ledger
    /// database beside its service (or the machines `ledgers` names).
    fn met(mut world: World) -> World {
        let first = Generation { term: 1, n: 1 };
        let ready = world.run_until(10_000, |world| world.agree() && world.up().iter().all(|node| world.member(*node).sealing() == Some(first)));
        assert!(ready, "the members meet and the leader gives the bus its first key");
        world
    }

    fn world(seed: u64, machines: usize) -> World {
        met(World::with_ledgers(seed, machines))
    }

    fn close(world: &mut World, node: usize) -> Result<Declared, String> {
        world.with(node, |member, wall, outs| member.declare(wall, Outcome::Satisfied, "the archives agree", outs))
    }

    fn refusals(world: &World, node: usize) -> Vec<CloseFault> {
        world.nodes[node].events.iter().filter_map(|event| if let Event::CloseRefused(why) = event { Some(why.clone()) } else { None }).collect()
    }

    /// The places of the entries of `kind` in the log of `author`, as
    /// `node` holds it.
    fn places(world: &World, node: usize, author: usize, kind: &str) -> Vec<u64> {
        (1..=world.member(node).heads()[author]).filter(|seq| world.member(node).entry(author, *seq).is_some_and(|entry| entry.body.kind == kind)).collect()
    }

    fn ended(world: &World, nodes: &[usize]) -> bool {
        nodes.iter().all(|node| world.member(*node).state().ended() == Some(Outcome::Satisfied))
    }

    /// Each machine writes `counts[machine]` records, and every database
    /// holds them all.
    fn written(world: &mut World, counts: &[u64]) {
        for (node, count) in counts.iter().enumerate() {
            for _ in 0..*count {
                assert!(world.record(node), "machine {node} takes a record");
            }
        }
        let all = counts.to_vec();
        assert!(world.run_until(5_000, |world| (0..counts.len()).all(|node| world.ledger(node).held == all)), "the databases carry the records to each other");
    }

    /// The leader ends an epoch that has a ledger by closing the ledger
    /// first: it pauses the epoch, every member's ledger is frozen under
    /// the pause's label, and the `declare` names the leader's heads.
    /// Every member seals at exactly those, and no record is taken after.
    #[test]
    fn the_leader_closes_the_ledger_before_it_ends_the_epoch() {
        let mut world = world(41, 3);
        written(&mut world, &[2, 1, 3]);
        assert_eq!(close(&mut world, 1).unwrap_err(), "the kind \"declare\" is the leader's, and this instance does not lead");
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.member(0).is_closing() && world.nodes[0].events.contains(&Event::Closing));
        assert_eq!(close(&mut world, 0).unwrap_err(), "the epoch's end is on its way: its ledger is closed first");
        assert!(places(&world, 0, 0, frame::DECLARE).is_empty(), "nothing ends before the ledgers are gathered");
        assert!(world.run_until(5_000, |world| ended(world, &[0, 1, 2])), "the epoch ends");
        assert!(!world.member(0).is_closing() && refusals(&world, 0).is_empty());

        // The log: one pause, and the declare after it with the heads.
        let pause = places(&world, 1, 0, frame::PAUSE);
        let declare = places(&world, 1, 0, frame::DECLARE);
        assert_eq!((pause.len(), declare.len()), (1, 1));
        assert!(pause[0] < declare[0]);
        let said = Declare::decode(world.member(1).entry(0, declare[0]).unwrap().body.payload.as_slice()).unwrap();
        assert_eq!(ledger::heads_of(&said), Some(vec![ledger_head(0, 2), ledger_head(1, 1), ledger_head(2, 3)]));
        assert_eq!((said.outcome, said.note.as_str()), (Outcome::Satisfied as i32, "the archives agree"));

        let label = ledger::pause_label(1, pause[0]);
        assert!(world.run_until(2_000, |world| (0..3).all(|node| world.ledger(node).sealed.is_some())));
        for node in 0..3 {
            let db = world.ledger(node);
            assert_eq!(db.sealed, Some(vec![2, 1, 3]), "machine {node} sealed where the declare says");
            assert_eq!(db.held, vec![2, 1, 3]);
            assert_eq!((db.labels.clone(), db.thaws), (vec![label.clone()], 0), "frozen once, under the pause's label");
            assert!(db.discarded.is_empty() && db.sealing.is_none());
            assert!(!world.record(node), "a sealed ledger takes no record");
            assert!(matches!(world.member(node).ledger_stand(), Stand::Sealed { .. }));
        }
        // Its own database's seal is shown to each service at every look:
        // a machine whose logs said the end takes it from nowhere else.
        world.run(3_000);
        for node in 0..3 {
            assert_eq!(world.nodes[node].events.iter().filter(|event| matches!(event, Event::Ended(_))).count(), 1, "machine {node}: the end is said once");
            assert!(world.member(node).ended_by_statement().is_none() && world.member(node).state().ended_at().is_some());
        }
        let stands: Vec<Stand> = (0..3).map(|node| world.member(node).ledger_stand()).collect();
        assert!(stands.iter().all(|stand| *stand == stands[0]), "every member says the same seal, statement and all");
    }

    /// A ledger takes no record while its epoch is paused, the leader's
    /// operator's pause included, and takes records again once the epoch
    /// is resumed.
    #[test]
    fn a_paused_epochs_ledger_takes_no_record_until_the_epoch_is_resumed() {
        let mut world = world(42, 3);
        written(&mut world, &[1, 1, 1]);
        world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).frozen.is_some())));
        let label = ledger::pause_label(1, places(&world, 0, 0, frame::PAUSE)[0]);
        for node in 0..3 {
            assert_eq!(world.ledger(node).frozen, Some((label.clone(), vec![1, 1, 1])));
            assert!(!world.record(node), "machine {node} takes no record while the epoch is paused");
            assert_eq!(world.member(node).ledger_stand(), Stand::Frozen(label.clone()));
        }
        world.with(0, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).frozen.is_none())));
        for node in 0..3 {
            assert_eq!(world.ledger(node).thaws, 1);
            assert!(world.record(node));
        }
        assert!(world.ledger(0).sealed.is_none() && places(&world, 0, 0, frame::DECLARE).is_empty());
    }

    /// A record that reached no member the leader gathered is outside the
    /// seal: the machine that wrote it sets it aside when it learns where
    /// the ledger ended. A member that is not heard is not waited for.
    #[test]
    fn a_record_that_reached_no_gathered_member_is_set_aside_by_the_close() {
        let mut world = world(43, 3);
        written(&mut world, &[1, 1, 1]);
        world.isolate(2);
        assert!(world.record(2) && world.record(2), "the machine that is cut off writes on");
        assert!(world.record(0));
        world.run(HEARD_WITHIN_MS + 500);
        assert!(!world.member(0).hears(2, world.time()));
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(5_000, |world| ended(world, &[0, 1])), "the two that hear each other end the epoch");
        assert!(world.run_until(2_000, |world| world.ledger(0).sealed.is_some() && world.ledger(1).sealed.is_some()));
        assert_eq!(world.ledger(0).sealed, Some(vec![2, 1, 1]));
        assert!(world.ledger(2).sealed.is_none() && world.ledger(2).held == vec![1, 1, 3], "the third knows nothing of it yet");

        world.heal_all();
        assert!(world.run_until(20_000, |world| world.ledger(2).sealed.is_some()), "it learns the end and seals");
        assert_eq!(world.ledger(2).sealed, Some(vec![2, 1, 1]));
        assert_eq!(world.ledger(2).held, vec![2, 1, 1], "it holds what the others hold");
        assert_eq!(world.ledger(2).discarded, vec![(2, 2), (2, 3)], "its two late records are set aside, not dropped");
    }

    /// A member that is heard and whose ledger is not gathered holds the
    /// close: past the leader's lease the end is not written, the member
    /// is named, and the epoch stays paused. Asked again once that
    /// member's database answers, the leader ends the epoch.
    #[test]
    fn a_heard_member_whose_ledger_is_not_gathered_holds_the_close_and_is_named() {
        let mut world = world(44, 3);
        written(&mut world, &[1, 1, 1]);
        world.nodes[2].ledger.as_mut().unwrap().up = false;
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        world.run(LEASE_MS - 500);
        assert!(world.member(0).is_closing() && refusals(&world, 0).is_empty(), "it waits for its lease's length");
        world.run(1_000);
        assert_eq!(refusals(&world, 0), vec![CloseFault::Waits(vec![2])]);
        assert!(!world.member(0).is_closing());
        world.run(3_000);
        assert!(places(&world, 0, 0, frame::DECLARE).is_empty(), "no end is written afterwards");
        assert!(world.member(0).state().current().paused && world.member(0).state().ended().is_none(), "the epoch stays paused");
        assert!(world.ledger(0).sealed.is_none() && world.ledger(0).frozen.is_some() && world.ledger(2).frozen.is_none());

        // The database is back: its service sees it and freezes it, and
        // the leader gathers it.
        world.nodes[2].ledger.as_mut().unwrap().up = true;
        world.run(LEDGER_AGAIN_MS + 500);
        assert!(world.ledger(2).frozen.is_some(), "seen again, the database is frozen");
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(5_000, |world| ended(world, &[0, 1, 2])));
        assert!(world.run_until(2_000, |world| (0..3).all(|node| world.ledger(node).sealed == Some(vec![1, 1, 1]))));
        assert_eq!(places(&world, 0, 0, frame::PAUSE).len(), 1, "the epoch was paused already: no second pause");
    }

    /// A member that tells a head the leader's database does not hold is
    /// waited for, and counts once the leader's holds it.
    #[test]
    fn the_leader_declares_no_end_before_it_holds_what_a_gathered_member_tells() {
        let mut world = world(45, 3);
        written(&mut world, &[1, 1, 1]);
        // The databases read each other one change at a time from here on:
        // the leader reads what the second machine froze with before it
        // holds it.
        world.ledger_page = 1;
        world.ledger_every = 2;
        world.run(100);
        assert!((0..20).all(|_| world.record(1)));
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(3_000, |world| world.ledger(1).frozen.is_some() && world.ledger(0).links[1].as_ref().is_some_and(|(told, _)| told.frozen.is_some())));
        assert!(world.ledger(0).held[1] < 21 && places(&world, 0, 0, frame::DECLARE).is_empty(), "the leader knows that it froze, holds less, and declares nothing");
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1, 2])), "the epoch ends once the leader read the second machine's records");
        assert!(world.run_until(12_000, |world| (0..3).all(|node| world.ledger(node).sealed.is_some())));
        for node in 0..3 {
            assert_eq!(world.ledger(node).sealed, Some(vec![1, 21, 1]), "machine {node}: what the second machine held when it froze is inside");
            assert!(world.ledger(node).discarded.is_empty());
        }
    }

    /// The leader's operator resumes the epoch while its ledger is closed:
    /// the end is not written, the ledgers take records again, and a later
    /// close is under the later pause.
    #[test]
    fn a_resume_ends_the_close_and_nothing_is_sealed() {
        let mut world = world(46, 3);
        written(&mut world, &[1, 1, 1]);
        world.nodes[2].ledger.as_mut().unwrap().up = false;
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        world.run(2_000);
        assert!(world.ledger(0).frozen.is_some() && world.ledger(1).frozen.is_some());
        world.with(0, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert_eq!(refusals(&world, 0), vec![CloseFault::Resumed]);
        world.nodes[2].ledger.as_mut().unwrap().up = true;
        world.run(LEASE_MS + 2_000);
        assert_eq!(refusals(&world, 0).len(), 1, "it is refused once");
        assert!(places(&world, 0, 0, frame::DECLARE).is_empty() && world.member(0).state().ended().is_none());
        for node in 0..3 {
            assert!(world.ledger(node).frozen.is_none() && world.ledger(node).sealed.is_none());
            assert!(world.record(node), "machine {node} takes records again");
        }
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1, 2])));
        assert!(world.run_until(2_000, |world| (0..3).all(|node| world.ledger(node).sealed == Some(vec![2, 2, 2]))));
        let pauses = places(&world, 0, 0, frame::PAUSE);
        assert_eq!(pauses.len(), 2);
        assert_eq!(world.ledger(0).labels, vec![ledger::pause_label(1, pauses[0]), ledger::pause_label(1, pauses[1])]);
    }

    /// The lead passes while the ledger is closed: the machine that led
    /// gives the close up, and writes no end. A leader that counts no
    /// majority begins none.
    #[test]
    fn a_close_is_given_up_when_the_lead_passes_and_not_begun_by_a_leader_that_counts_no_majority() {
        let mut world = world(58, 3);
        written(&mut world, &[1, 1, 1]);
        world.nodes[2].ledger.as_mut().unwrap().up = false;
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        world.run(1_000);
        world.with(1, |member, wall, outs| member.promote(wall, outs)).unwrap();
        assert!(world.run_until(5_000, |world| world.member(0).state().term() == 2), "the first machine follows the claim");
        world.run(200);
        assert_eq!(refusals(&world, 0), vec![CloseFault::NotLeading]);
        assert!(!world.member(0).is_closing());
        world.run(LEASE_MS + 1_000);
        assert_eq!(refusals(&world, 0).len(), 1);
        assert!(places(&world, 1, 0, frame::DECLARE).is_empty() && world.member(1).state().ended().is_none());

        let mut world = self::world(59, 3);
        world.isolate(0);
        world.run(HEARD_WITHIN_MS + LEASE_MS + 2_000);
        assert!(world.member(0).leads() && world.member(0).is_held());
        assert_eq!(
            close(&mut world, 0).unwrap_err(),
            "this instance leads and counts no majority of the members: it sends nothing a leader alone may send until it does"
        );
        assert!(!world.member(0).is_closing() && !world.nodes[0].events.contains(&Event::Closing));
        assert_eq!(world.with(0, |member, wall, outs| member.declare(wall, Outcome::Voided, "", outs)).unwrap_err(), "the leader declares an epoch satisfied or broken");

        // A leader that is cut off as it begins: no majority holds its
        // pause, and it gives the close up at its lease's end.
        let mut world = self::world(60, 3);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        world.isolate(0);
        world.run(LEASE_MS - 500);
        assert!(world.member(0).is_closing());
        world.run(1_000);
        assert_eq!(refusals(&world, 0), vec![CloseFault::NoMajority]);
        assert_eq!(places(&world, 0, 0, frame::PAUSE).len(), 1, "the pause was written once");
    }

    /// Nothing the leader wrote and that is not applied yet lies between
    /// the pause a ledger was gathered under and the `declare`: a close
    /// asked for right after a resume waits for the resume, pauses anew
    /// and gathers under that pause. (Gathered under the first pause, the
    /// members would open their ledgers at the resume and seal at heads
    /// that were counted before.)
    #[test]
    fn a_close_asked_for_after_a_resume_is_under_a_pause_of_its_own() {
        let mut world = world(47, 3);
        written(&mut world, &[1, 1, 1]);
        world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).frozen.is_some())));
        world.run(500);
        // Every ledger is frozen under the first pause, and the leader's
        // database has read that: a close would be gathered at once.
        world.with(0, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(places(&world, 0, 0, frame::DECLARE).is_empty());
        assert!(world.run_until(3_000, |world| world.ledger(1).takes_records()), "the resume is applied first");
        assert!(world.record(1), "a record between the resume and the next pause");
        assert!(world.run_until(8_000, |world| ended(world, &[0, 1, 2])));
        assert!(world.run_until(2_000, |world| (0..3).all(|node| world.ledger(node).sealed.is_some())));
        let (pauses, resumes, declares) = (places(&world, 0, 0, frame::PAUSE), places(&world, 0, 0, frame::RESUME), places(&world, 0, 0, frame::DECLARE));
        assert_eq!((pauses.len(), resumes.len(), declares.len()), (2, 1, 1));
        assert!(pauses[0] < resumes[0] && resumes[0] < pauses[1] && pauses[1] < declares[0], "pause, resume, pause, declare");
        for node in 0..3 {
            assert_eq!(world.ledger(node).sealed, Some(vec![1, 2, 1]), "machine {node}: the record written in between is inside");
            assert_eq!(world.ledger(node).labels, vec![ledger::pause_label(1, pauses[0]), ledger::pause_label(1, pauses[1])]);
            assert_eq!(world.ledger(node).thaws, 1);
        }
    }

    /// A service that starts again knows less than it knew, until its
    /// leader's pulses tell it again how far the log is settled: its state
    /// says the epoch runs, and its ledger stays frozen as the pause it
    /// has not reached again left it. (Opened, it would tell more than it
    /// froze with while a close under that pause can still be written.)
    #[test]
    fn a_service_that_starts_again_knowing_less_leaves_its_ledger_frozen() {
        let mut world = world(48, 3);
        written(&mut world, &[1, 1, 1]);
        let before = world.nodes[1].kept;
        assert!(before.is_some_and(|(term, mark)| term == 1 && mark >= 1), "something was settled before the pause");
        world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).frozen.is_some())));
        let label = ledger::pause_label(1, places(&world, 0, 0, frame::PAUSE)[0]);
        // The second machine stops with what its store kept before the
        // pause was settled, and starts where nobody reaches it.
        world.crash(1, true);
        world.nodes[1].kept = before;
        world.isolate(1);
        world.start(1);
        world.run(5_000);
        assert!(world.member(1).state_is_final(), "what it knows is final, and is less than it knew");
        assert_eq!(world.member(1).ledger_stand(), Stand::Open, "by what it knows now, the epoch runs");
        assert_eq!(world.ledger(1).frozen, Some((label.clone(), vec![1, 1, 1])), "its ledger stays frozen");
        assert_eq!(world.ledger(1).thaws, 0);
        assert!(!world.record(1));
        // Back among the members it knows the pause again: nothing changes.
        world.heal_all();
        assert!(world.run_until(10_000, |world| world.member(1).ledger_stand() == Stand::Frozen(label.clone())));
        world.run(LEDGER_AGAIN_MS * 2);
        assert_eq!((world.ledger(1).thaws, world.ledger(1).labels.len()), (0, 1), "frozen once, and never opened");
        // The leader resumes the epoch: a state that reached the pause
        // opens the ledger.
        world.with(0, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).takes_records())));
        assert_eq!(world.ledger(1).thaws, 1);
    }

    /// A seal that waits for its changes is given up for no other stand: a
    /// service that starts again knowing less leaves it waiting, and it is
    /// taken once the changes are here.
    #[test]
    fn a_seal_that_waits_is_not_given_up_by_a_service_that_starts_again_knowing_less() {
        let mut world = world(49, 3);
        written(&mut world, &[1, 1, 1]);
        // The third machine is cut off while the first writes a record and
        // the epoch ends.
        world.isolate(2);
        assert!(world.record(0));
        world.run(HEARD_WITHIN_MS + 500);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1])));
        // It is back, and learns the end before its database read the
        // others': the seal names a record it does not hold.
        world.ledger_every = 1_000_000;
        world.heal_all();
        assert!(world.run_until(20_000, |world| world.member(2).state().ended().is_some()));
        world.run(500);
        assert_eq!(world.ledger(2).sealing, Some(vec![2, 1, 1]), "it waits for the record it does not hold");
        assert_eq!(world.ledger(2).held, vec![1, 1, 1]);
        world.crash(2, true);
        world.nodes[2].kept = None;
        world.isolate(2);
        world.start(2);
        world.run(5_000);
        assert_eq!(world.member(2).state().ended_at(), None, "by what its logs say now, the epoch runs");
        assert_eq!(world.member(2).state().ended(), Some(Outcome::Satisfied), "the seal its own database waits with says the end: it holds the epoch as over");
        assert_eq!((world.ledger(2).sealing.clone(), world.ledger(2).thaws), (Some(vec![2, 1, 1]), 0), "the seal still waits");
        world.heal_all();
        world.ledger_every = 1;
        assert!(world.run_until(20_000, |world| world.ledger(2).sealed == Some(vec![2, 1, 1])), "the changes come, and the seal is taken");
        assert_eq!(world.ledger(2).thaws, 0);
    }

    /// A `declare` that only its author held is in effect nowhere and
    /// seals nothing: the members that take over find the epoch paused,
    /// and their leader resumes it or ends it with a `declare` of its own.
    #[test]
    fn a_close_that_only_its_leader_held_seals_nothing() {
        let mut world = World::with_ledgers(50, 3);
        world.bus = false;
        let mut world = met_without_a_bus(world);
        written(&mut world, &[1, 1, 1]);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        // The moment the declare is in the leader's log, the leader is cut off.
        assert!(world.run_until(5_000, |world| !world.member(0).is_closing()), "the leader wrote its declare");
        world.isolate(0);
        assert!(refusals(&world, 0).is_empty());
        let label = world.ledger(1).frozen.clone().expect("the pause froze it").0;
        world.run(FAILOVER_AFTER_MS + 10_000);
        assert_eq!(world.member(1).state().term(), 2, "the second machine leads the next term");
        assert!(world.member(1).leads() && world.member(2).state().term() == 2);
        for node in 0..3 {
            assert!(world.member(node).state().ended().is_none(), "machine {node}: the epoch has not ended");
            assert!(world.ledger(node).sealed.is_none() && world.ledger(node).sealing.is_none(), "machine {node}: nothing is sealed");
            assert_eq!(world.ledger(node).frozen.as_ref().map(|(under, _)| under.clone()), Some(label.clone()), "the pause is in effect");
        }
        // The new leader resumes: records are written again.
        world.with(1, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert!(world.run_until(3_000, |world| world.ledger(1).takes_records() && world.ledger(2).takes_records()));
        assert!(world.record(1) && world.record(2));
        // The former leader is back: its declare is no entry in effect, its
        // ledger opens with the others' and takes what they wrote.
        world.heal_all();
        assert!(world.run_until(20_000, |world| world.member(0).state().term() == 2 && world.ledger(0).takes_records()));
        assert!(world.run_until(3_000, |world| world.ledger(0).held == vec![1, 2, 2]));
        assert!(world.member(0).state().ended().is_none() && world.ledger(0).sealed.is_none());
        // The new leader ends the epoch: every member seals at its heads.
        assert_eq!(close(&mut world, 1), Ok(Declared::Closing));
        assert!(world.run_until(8_000, |world| ended(world, &[0, 1, 2])));
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).sealed == Some(vec![1, 2, 2]))));
        let stands: Vec<Stand> = (0..3).map(|node| world.member(node).ledger_stand()).collect();
        assert!(matches!(&stands[0], Stand::Sealed { .. }) && stands.iter().all(|stand| *stand == stands[0]));
    }

    fn met_without_a_bus(mut world: World) -> World {
        let ready = world.run_until(20_000, |world| world.agree() && world.up().iter().all(|node| !world.member(*node).state().rekey_owed()));
        assert!(ready, "the members meet over their links");
        world
    }

    /// A `declare` that a majority holds ends the epoch though its leader
    /// stops before it says so: the member that takes over has it in its
    /// claim, and every member seals at its heads.
    #[test]
    fn a_close_that_a_majority_held_outlives_its_leader() {
        let mut world = World::with_ledgers(51, 3);
        world.bus = false;
        let mut world = met_without_a_bus(world);
        written(&mut world, &[2, 1, 1]);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        // The declare is on the second machine's disk, and the leader stops.
        assert!(world.run_until(5_000, |world| !places(world, 1, 0, frame::DECLARE).is_empty()), "the second machine holds the declare");
        world.crash(0, true);
        assert!(world.run_until(FAILOVER_AFTER_MS + 20_000, |world| ended(world, &[1, 2])), "the epoch ends without its leader");
        assert!(world.run_until(3_000, |world| world.ledger(1).sealed == Some(vec![2, 1, 1]) && world.ledger(2).sealed == Some(vec![2, 1, 1])));
        world.start(0);
        assert!(world.run_until(20_000, |world| ended(world, &[0]) && world.ledger(0).sealed == Some(vec![2, 1, 1])), "the former leader seals as they did");
    }

    /// An end that came to a machine inside a claim nobody else took is no
    /// end yet: a later claim passes that one by, and the epoch goes on
    /// from the term before. The machine seals nothing on it, and seals
    /// with the others when the epoch does end. (Sealed on the first end,
    /// its ledger could take no other seal: a database does not take one
    /// back.)
    #[test]
    fn an_end_that_came_with_a_claim_nobody_took_seals_nothing() {
        let mut world = World::with_ledgers(57, 5);
        world.bus = false;
        let mut world = met_without_a_bus(world);
        written(&mut world, &[1, 1, 1, 1, 1]);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        // The declare is in the leader's log: the second machine alone is
        // handed it, and is cut off with it as the leader stops.
        assert!(world.run_until(5_000, |world| !world.member(0).is_closing()), "the leader wrote its declare");
        for other in 2..5 {
            world.cut(0, other);
            world.cut(1, other);
        }
        assert!(world.run_until(3_000, |world| !places(world, 1, 0, frame::DECLARE).is_empty()), "the second machine holds the declare");
        world.crash(0, true);
        world.isolate(1);
        let label = world.ledger(1).frozen.clone().expect("the pause froze it").0;
        // Its operator makes it the leader: a claim of the next term, with
        // the declare inside its fence, that nobody else holds.
        world.with(1, |member, wall, outs| member.promote(wall, outs)).unwrap();
        world.run(1_000);
        assert_eq!((world.member(1).state().term(), world.member(1).state().ended()), (2, Some(Outcome::Satisfied)), "by its own claim, the epoch is over there");
        assert!(!world.member(1).state_is_final(), "nobody took its claim");
        assert!(matches!(world.member(1).ledger_stand(), Stand::Sealed { .. }));
        world.run(LEDGER_AGAIN_MS * 2);
        assert!(world.ledger(1).sealed.is_none() && world.ledger(1).sealing.is_none(), "it seals nothing on that");
        assert_eq!(world.ledger(1).frozen.as_ref().map(|(under, _)| under.clone()), Some(label.clone()), "its ledger stays as the pause froze it");

        // The other three take the term after, from the term before that
        // claim: the pause is in effect and the end is not.
        assert!(world.run_until(120_000, |world| (2..5).all(|node| world.member(node).state().term() == 3)), "the third machine leads the term after");
        assert!((2..5).all(|node| world.member(node).state().ended().is_none() && world.member(node).state().current().paused));
        world.with(2, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (2..5).all(|node| world.ledger(node).takes_records())));
        assert!(world.record(2) && world.record(3));
        world.run(1_000);
        assert_eq!(close(&mut world, 2), Ok(Declared::Closing));
        assert!(world.run_until(8_000, |world| ended(world, &[2, 3, 4])));
        assert!(world.run_until(3_000, |world| (2..5).all(|node| world.ledger(node).sealed == Some(vec![1, 1, 2, 2, 1]))));

        // The second machine is back: its claim was passed by, it judges
        // every entry again, and seals where the others did.
        world.heal_all();
        world.start(0);
        assert!(world.run_until(60_000, |world| ended(world, &[0, 1]) && world.member(1).state().term() == 3), "the two follow the term that was taken");
        assert!(world.nodes[1].events.contains(&Event::Rebuilt), "the second machine judged every entry again");
        assert!(world.run_until(5_000, |world| (0..5).all(|node| world.ledger(node).sealed == Some(vec![1, 1, 2, 2, 1]))), "every machine seals at the same heads");
        assert_eq!(world.ledger(1).held, vec![1, 1, 2, 2, 1]);
    }

    /// An operator's promotion can pass an end by that a majority held:
    /// the operator's word is taken as it is, and the epoch goes on. The
    /// ledgers that were sealed stay sealed, whatever the state says then;
    /// a database takes no seal back. The epoch that goes on cannot close
    /// its ledger with them: its leader's word names them, and an
    /// operator's void ends it.
    #[test]
    fn a_promotion_that_passes_a_settled_end_by_leaves_the_sealed_ledgers_sealed() {
        let mut world = world(61, 3);
        written(&mut world, &[1, 1, 1]);
        world.isolate(2);
        world.run(HEARD_WITHIN_MS + 500);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1])));
        assert!(world.run_until(2_000, |world| world.ledger(0).sealed.is_some() && world.ledger(1).sealed.is_some()));
        // The third machine's operator makes it the leader. It holds
        // nothing of the end, and its claim's fence is before it.
        world.with(2, |member, wall, outs| member.promote(wall, outs)).unwrap();
        world.heal_all();
        assert!(world.run_until(20_000, |world| (0..3).all(|node| world.member(node).state().term() == 3)), "every machine follows the operator's claim");
        world.run(LEDGER_AGAIN_MS * 3);
        for node in 0..2 {
            assert!(world.member(node).state().ended().is_none() && world.member(node).state_is_final(), "machine {node}: the epoch goes on");
            assert!(!matches!(world.member(node).ledger_stand(), Stand::Sealed { .. }));
            assert_eq!(world.ledger(node).sealed, Some(vec![1, 1, 1]), "machine {node}: its ledger stays sealed");
            assert!(!world.record(node));
        }
        assert!(world.ledger(2).sealed.is_none() && world.ledger(2).sealing.is_none());
        // The new leader's close waits for the two, and names them.
        if world.member(2).state().current().paused {
            world.with(2, |member, wall, outs| member.pause(wall, false, outs)).unwrap();
            world.run(2_000);
        }
        assert_eq!(close(&mut world, 2), Ok(Declared::Closing));
        world.run(LEASE_MS + 1_000);
        assert_eq!(refusals(&world, 2), vec![CloseFault::Waits(vec![0, 1])]);
        assert!(world.member(2).state().ended().is_none() && world.ledger(2).sealed.is_none());
    }

    /// A machine was away while the epoch ended, and the members that were
    /// left put the epoch away: nobody tells it the end. Its ledger
    /// database reads the seal at one of theirs, and its service takes the
    /// end from what the seal says: the leader's `declare`, as it was
    /// signed. It seals where they sealed and sets its late record aside.
    /// It waits a takeover's time first: a member that is there tells it
    /// sooner, by the logs.
    #[test]
    fn a_machine_that_was_away_takes_the_end_from_a_sealed_ledger_when_no_member_tells_it() {
        let mut world = world(62, 3);
        written(&mut world, &[1, 1, 1]);
        world.isolate(2);
        assert!(world.record(2));
        world.run(HEARD_WITHIN_MS + 500);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1])));
        assert!(world.run_until(2_000, |world| world.ledger(0).sealed.is_some() && world.ledger(1).sealed.is_some()));
        // The two put the epoch away: their services say nothing more of
        // it, and their databases still hold its ledger. The machine that
        // was away starts again without what its store kept of what is
        // settled: by its logs, nothing is final.
        world.crash(0, true);
        world.crash(1, true);
        world.crash(2, true);
        world.nodes[2].kept = None;
        world.start(2);
        world.heal_all();
        world.run(5_000);
        assert!(!world.member(2).state_is_final());
        assert!(world.member(2).state().ended().is_none(), "not at once: a member that is there would tell it");
        assert!(world.ledger(2).sealed.is_none() && world.ledger(2).sealing.is_none());
        assert!(world.run_until(FAILOVER_AFTER_MS + 5_000, |world| world.member(2).state().ended() == Some(Outcome::Satisfied)), "it takes the end from the seal");
        assert_eq!(world.member(2).state().ended_at(), None, "its logs say nothing of the end");
        let closed = world.member(2).ended_by_statement().expect("the end it took").clone();
        assert_eq!((closed.outcome, closed.note.as_str(), closed.author, closed.term), (Outcome::Satisfied, "the archives agree", 0, 1));
        assert_eq!(world.nodes[2].events.iter().filter(|event| matches!(event, Event::Ended(_))).count(), 1);
        assert!(world.run_until(3_000, |world| world.ledger(2).sealed == Some(vec![1, 1, 1])), "and seals where the others sealed");
        assert_eq!((world.ledger(2).discarded.clone(), world.ledger(2).thaws), (vec![(2, 2)], 0), "its late record is set aside");
        assert_eq!(world.send(2, frame::FINDING, &[], b"after the end").unwrap_err(), "the epoch has ended (satisfied)");

        // Its service starts again: the seal in its own database says the
        // end at once.
        world.crash(2, true);
        world.start(2);
        world.run(500);
        assert_eq!(world.member(2).state().ended(), Some(Outcome::Satisfied), "over from its start");
        assert!(matches!(world.member(2).ledger_stand(), Stand::Sealed { .. }));
    }

    /// Every machine starts again without what its store kept of what is
    /// settled, after the epoch ended and its ledgers were sealed. Each
    /// holds the epoch as over at once, by the seal in its own database;
    /// nobody leads any more, and the leader still reads its own log to the
    /// end, so that every machine's logs say the end again.
    #[test]
    fn machines_that_all_start_again_knowing_less_hold_the_epoch_as_over_and_read_their_logs_to_the_end() {
        let mut world = world(66, 3);
        written(&mut world, &[1, 1, 1]);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1, 2])));
        assert!(world.run_until(2_000, |world| (0..3).all(|node| world.ledger(node).sealed.is_some())));
        for node in 0..3 {
            world.crash(node, true);
            world.nodes[node].kept = None;
        }
        for node in 0..3 {
            world.start(node);
        }
        // Each service's first look at its database.
        world.run(1);
        for node in 0..3 {
            assert_eq!(world.member(node).state().ended(), Some(Outcome::Satisfied), "machine {node}: over at once");
            assert_eq!(world.member(node).state().ended_at(), None, "machine {node}: by its database's seal, its logs say nothing yet");
            assert!(!world.member(node).leads());
        }
        assert!(world.run_until(20_000, |world| (0..3).all(|node| world.member(node).state().ended_at().is_some())), "the logs are read to the end again");
        assert!(world.agree(), "and the machines hold one state");
        for node in 0..3 {
            assert!(world.member(node).ended_by_statement().is_none() && world.member(node).state() == &world.member(node).state().fold());
            assert_eq!((world.ledger(node).sealed.clone(), world.ledger(node).thaws), (Some(vec![1, 1, 1]), 0));
        }
    }

    /// A statement is taken at once only where this machine's own
    /// database holds a seal at the heads the statement names: it took
    /// that end before. A seal at other heads, or none, is no such word,
    /// and the statement waits like any that is shown.
    #[test]
    fn a_seal_at_other_heads_is_not_this_machines_own() {
        let mut world = World::with_ledgers(68, 3);
        world.bus = false;
        let mut world = met_without_a_bus(world);
        written(&mut world, &[2, 1, 1]);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(5_000, |world| !world.member(0).is_closing()), "the leader wrote its declare");
        world.isolate(0);
        world.run(100);
        let declare = world.member(0).entry(0, places(&world, 0, 0, frame::DECLARE)[0]).unwrap().envelope.clone();
        let key = world.member(0).entry(0, 1).unwrap().envelope.clone();
        let statement = LedgerStatement { epoch_id: world.sealed.view.epoch.0.to_vec(), declare: Some(declare), key: Some(key) };
        let named = ledger::read_statement(&world.sealed, &FakeTrust, &statement).unwrap().heads;
        assert_eq!(named, vec![ledger_head(0, 2), ledger_head(1, 1), ledger_head(2, 1)]);
        let now = world.time();
        let shown = |world: &mut World, seal: Option<Vec<Head>>| {
            world.with(0, |member, _, outs| {
                member.ledger_seen(Seen { own: Some(Own { frozen: None, heads: named.clone(), seal, unsure: false }), members: vec![None; 3] });
                member.end_by_statement(&statement, false, now, outs)
            })
        };
        assert_eq!(shown(&mut world, None), Ok(false), "no seal in its own database: it waits");
        assert_eq!(shown(&mut world, Some(vec![ledger_head(0, 1)])), Ok(false), "a seal at other heads: it waits");
        assert_eq!(shown(&mut world, Some(Vec::new())), Ok(false));
        assert!(world.member(0).state().ended().is_none());
        assert_eq!(shown(&mut world, Some(named.clone())), Ok(true), "its own database is sealed at those heads: taken at once");
        assert_eq!(world.member(0).state().ended(), Some(Outcome::Satisfied));
    }

    /// A machine took the end from a sealed ledger. Then a member is back
    /// that holds the logs of a term the machine never saw, and nobody
    /// who could say how far that term's log was settled. The machine
    /// follows the term's claim, and the epoch stays over there: the end
    /// it took is no part of the state the claim rebuilds, and is not
    /// lost with it.
    #[test]
    fn an_end_taken_from_a_sealed_ledger_stays_when_a_later_term_is_followed() {
        let mut world = world(67, 5);
        written(&mut world, &[1, 1, 1, 1, 1]);
        world.isolate(4);
        world.run(HEARD_WITHIN_MS + 500);
        // The lead passes while the fifth machine is away, and the new
        // leader ends the epoch.
        world.crash(0, true);
        assert!(world.run_until(FAILOVER_AFTER_MS + 30_000, |world| (1..4).all(|node| world.member(node).state().term() == 2 && world.member(node).state().leader() == 1)), "the second machine leads term 2");
        world.run(2_000);
        assert_eq!(close(&mut world, 1), Ok(Declared::Closing));
        assert!(world.run_until(8_000, |world| ended(world, &[1, 2, 3])));
        assert!(world.run_until(3_000, |world| (1..4).all(|node| world.ledger(node).sealed.is_some())));
        // Every one of them stops; the fifth machine is back and alone.
        for node in 1..4 {
            world.crash(node, true);
        }
        world.heal_all();
        assert!(world.run_until(FAILOVER_AFTER_MS + 5_000, |world| world.member(4).state().ended() == Some(Outcome::Satisfied)), "it takes the end from the seal");
        assert_eq!((world.member(4).state().term(), world.member(4).state().ended_at()), (1, None), "of a term it never saw");
        // The third machine starts again, without what its store kept of
        // what is settled: it holds the logs, and is no leader.
        world.nodes[2].kept = None;
        world.start(2);
        assert!(world.run_until(20_000, |world| world.member(4).state().term() == 2), "the fifth machine follows the claim of term 2");
        world.run(5_000);
        assert_eq!(world.member(4).state().ended(), Some(Outcome::Satisfied), "the epoch stays over there");
        assert_eq!(world.nodes[4].events.iter().filter(|event| matches!(event, Event::Ended(_))).count(), 1, "and was said to end once");
        assert_eq!(world.ledger(4).sealed, world.ledger(2).sealed);
    }

    /// A member that is there tells the end by the logs, well before a
    /// sealed ledger's statement is taken.
    #[test]
    fn a_member_that_is_there_tells_the_end_before_a_sealed_ledger_does() {
        let mut world = world(63, 3);
        written(&mut world, &[1, 1, 1]);
        world.isolate(2);
        world.run(HEARD_WITHIN_MS + 500);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1])));
        world.crash(0, true);
        world.heal_all();
        assert!(world.run_until(10_000, |world| world.member(2).state().ended() == Some(Outcome::Satisfied)), "the second machine tells it");
        assert!(world.member(2).state().ended_at().is_some() && world.member(2).ended_by_statement().is_none(), "by the logs");
        assert!(world.run_until(3_000, |world| world.ledger(2).sealed == Some(vec![1, 1, 1])));
    }

    /// The statement of an end this machine's logs say was passed by is
    /// refused, and so is one that does not read: a machine ends no epoch
    /// on them, however long they are shown.
    #[test]
    fn a_statement_of_an_end_that_was_passed_by_ends_nothing() {
        let mut world = World::with_ledgers(64, 3);
        world.bus = false;
        let mut world = met_without_a_bus(world);
        written(&mut world, &[1, 1, 1]);
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(5_000, |world| !world.member(0).is_closing()), "the leader wrote its declare");
        world.isolate(0);
        world.run(100);
        // The leader's declare, which nobody else holds, as a seal's statement.
        let declare = world.member(0).entry(0, places(&world, 0, 0, frame::DECLARE)[0]).unwrap().envelope.clone();
        let key = world.member(0).entry(0, 1).unwrap().envelope.clone();
        let statement = LedgerStatement { epoch_id: world.sealed.view.epoch.0.to_vec(), declare: Some(declare), key: Some(key) };
        assert!(ledger::read_statement(&world.sealed, &FakeTrust, &statement).is_ok(), "it reads: the leader signed it");
        world.run(FAILOVER_AFTER_MS + 10_000);
        assert!(world.member(1).state().term() == 2 && world.member(1).state().ended().is_none());
        let now = world.time();
        for kept in [false, true] {
            assert_eq!(
                world.with(1, |member, _, outs| member.end_by_statement(&statement, kept, now, outs)).unwrap_err(),
                "this machine's logs say that end was passed by: term 1 ended for the epoch before it"
            );
        }
        assert!(world.member(1).state().ended().is_none());
        // A declare the leader signed at a place where this machine holds
        // another entry of its log.
        let pause = world.member(1).entry(0, places(&world, 1, 0, frame::PAUSE)[0]).unwrap().clone();
        let leaders_start = world.member(1).entry(0, 1).unwrap().body.start_id;
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&leaders_start.to_le_bytes());
        seed[8..16].copy_from_slice(&world.seed.to_le_bytes());
        let mut body = pause.body.clone();
        body.kind = frame::DECLARE.to_string();
        body.payload = ledger::declare_with(Outcome::Satisfied, "another end", &[]).encode_to_vec();
        let body = body.encode_to_vec();
        let forged = crate::proto::Envelope { signature: BusKey::from_seed(&seed).sign(crate::wire::CTX_ENTRY, &body), body };
        let elsewhere = LedgerStatement { declare: Some(forged), ..statement.clone() };
        assert!(ledger::read_statement(&world.sealed, &FakeTrust, &elsewhere).is_ok(), "it reads: the leader's key signed it");
        assert_eq!(world.with(1, |member, _, outs| member.end_by_statement(&elsewhere, true, now, outs)).unwrap_err(), "this machine holds another entry at that place of its author's log");
        // One that does not read, and one of a service that keeps no ledger.
        let unread = LedgerStatement { key: None, ..statement.clone() };
        assert_eq!(world.with(1, |member, _, outs| member.end_by_statement(&unread, true, now, outs)).unwrap_err(), "it carries no declare, or no key entry");
        let mut plain = met(World::new(65, 3));
        let now = plain.time();
        assert_eq!(plain.with(1, |member, _, outs| member.end_by_statement(&statement, true, now, outs)).unwrap_err(), "this instance's service keeps no ledger");
        // The leader itself, cut off with its own declare: the statement is
        // its own entry, and is shown to it by nobody. Shown, it waits.
        assert_eq!(world.with(0, |member, _, outs| member.end_by_statement(&statement, false, now, outs)), Ok(false));
    }

    /// A leader whose service keeps no ledger ends the epoch at once, as
    /// before, and names no end of a ledger: the members' ledgers take
    /// nothing more and are not closed.
    #[test]
    fn a_leader_that_keeps_no_ledger_ends_the_epoch_and_closes_none() {
        let mut world = met(World::made(52, 3, &[false, true, true]));
        assert!(world.record(1) && world.record(2) && !world.record(0));
        world.run(1_000);
        assert!(matches!(close(&mut world, 0), Ok(Declared::Written(_))));
        assert!(world.run_until(3_000, |world| ended(world, &[0, 1, 2])));
        world.run(1_000);
        assert!(places(&world, 0, 0, frame::PAUSE).is_empty(), "the epoch was not paused for it");
        for node in [1, 2] {
            assert_eq!(world.member(node).ledger_stand(), Stand::Frozen(ledger::ENDED.to_string()));
            let db = world.ledger(node);
            assert_eq!(db.frozen.as_ref().map(|(label, _)| label.as_str()), Some(ledger::ENDED));
            assert!(db.sealed.is_none() && db.sealing.is_none() && !world.record(node));
        }
    }

    /// An operator's void freezes the ledgers and seals none; a ledger
    /// that a pause froze keeps what it froze with.
    #[test]
    fn a_voided_epochs_ledgers_are_frozen_and_not_closed() {
        let mut world = world(53, 3);
        written(&mut world, &[1, 1, 1]);
        world.with(2, |member, wall, outs| member.void(wall, "enough", outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.member(node).state().ended() == Some(Outcome::Voided))));
        world.run(1_000);
        for node in 0..3 {
            assert_eq!(world.ledger(node).frozen, Some((ledger::VOIDED.to_string(), vec![1, 1, 1])));
            assert!(world.ledger(node).sealed.is_none() && world.ledger(node).sealing.is_none() && !world.record(node));
        }

        let mut world = self::world(54, 3);
        written(&mut world, &[1, 1, 1]);
        world.with(0, |member, wall, outs| member.pause(wall, true, outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).frozen.is_some())));
        let label = ledger::pause_label(1, places(&world, 0, 0, frame::PAUSE)[0]);
        world.with(1, |member, wall, outs| member.void(wall, "enough", outs)).unwrap();
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.member(node).state().ended() == Some(Outcome::Voided))));
        world.run(LEDGER_AGAIN_MS * 2);
        for node in 0..3 {
            assert_eq!(world.member(node).ledger_stand(), Stand::Frozen(ledger::VOIDED.to_string()));
            assert_eq!(world.ledger(node).labels, vec![label.clone()], "machine {node}: frozen by the pause, and not anew");
        }
    }

    /// A machine that is removed keeps its ledger frozen and is no part of
    /// the close: the members in effect seal without it.
    #[test]
    fn a_machine_that_was_removed_is_no_part_of_the_close() {
        let mut world = world(55, 4);
        written(&mut world, &[1, 1, 1, 1]);
        world.with(0, |member, _, _| member.expel(3, "the operator's word")).unwrap();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| !world.member(node).state().current().is_member(3))), "the removal is settled");
        assert!(world.run_until(10_000, |world| world.ledger(3).frozen.is_some()), "the machine learns that it is removed");
        assert_eq!(world.ledger(3).frozen.as_ref().map(|(label, _)| label.as_str()), Some(ledger::REMOVED));
        assert!(!world.record(3));
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(6_000, |world| ended(world, &[0, 1, 2])));
        assert!(world.run_until(3_000, |world| (0..3).all(|node| world.ledger(node).sealed == Some(vec![1, 1, 1, 1]))));
        assert!(world.ledger(3).sealed.is_none() && world.ledger(3).sealing.is_none());
        assert_eq!(world.ledger(3).labels, vec![ledger::REMOVED.to_string()]);
    }

    /// A `declare` of `author`'s for `term`, signed with the key of its
    /// start, as a sealed ledger would carry it; `reader` holds its log.
    fn stray_end(world: &World, reader: usize, author: usize, term: u64) -> LedgerStatement {
        let key = world.member(reader).entry(author, 1).unwrap().envelope.clone();
        let mut body = crate::proto::EnvelopeBody::decode(key.body.as_slice()).unwrap();
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&body.start_id.to_le_bytes());
        seed[8..16].copy_from_slice(&world.seed.to_le_bytes());
        (body.kind, body.term, body.seq) = (frame::DECLARE.to_string(), term, 99);
        body.payload = ledger::declare_with(Outcome::Broken, "its own words", &[ledger_head(author, 1)]).encode_to_vec();
        let body = body.encode_to_vec();
        let declare = crate::proto::Envelope { signature: BusKey::from_seed(&seed).sign(crate::wire::CTX_ENTRY, &body), body };
        LedgerStatement { epoch_id: world.sealed.view.epoch.0.to_vec(), declare: Some(declare), key: Some(key) }
    }

    /// A machine the charter names and that did not join the epoch has no
    /// word in its ledger: none of the epoch's end, and none of a stream.
    #[test]
    fn a_machine_that_did_not_join_has_no_word_in_the_ledger() {
        let mut world = world(73, 4);
        written(&mut world, &[1, 1, 1, 1]);
        let term = (1..=4).find(|term| world.sealed.view.leader_of(*term) == 3).unwrap();
        let statement = stray_end(&world, 1, 3, term);
        let key = world.member(1).entry(3, 1).unwrap().clone();
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&key.body.start_id.to_le_bytes());
        seed[8..16].copy_from_slice(&world.seed.to_le_bytes());
        let binding = ledger::bind(&key, &BusKey::from_seed(&seed), &[7; 32]);
        assert!(ledger::read_statement(&world.sealed, &FakeTrust, &statement).is_ok() && ledger::read_binding(&world.sealed, &FakeTrust, &binding, &[7; 32]).is_ok(), "a member's");
        let mut declined = world.sealed.clone();
        declined.answers[3].as_mut().unwrap().accepted = false;
        let mut silent = world.sealed.clone();
        silent.answers[3] = None;
        for sealed in [declined, silent] {
            assert_eq!(ledger::read_statement(&sealed, &FakeTrust, &statement).unwrap_err(), "its author did not join this epoch");
            assert_eq!(ledger::read_binding(&sealed, &FakeTrust, &binding, &[7; 32]).unwrap_err(), "its author did not join this epoch");
        }
    }

    /// A machine the leader removed ends no epoch: its database can show a
    /// seal of its own making, and the statement in it names a term that it
    /// could have led.
    #[test]
    fn a_statement_of_a_machine_that_was_removed_ends_nothing() {
        let mut world = world(71, 4);
        written(&mut world, &[1, 1, 1, 1]);
        world.with(0, |member, _, _| member.expel(3, "the operator's word")).unwrap();
        assert!(world.run_until(10_000, |world| (0..3).all(|node| !world.member(node).state().current().is_member(3))), "the removal is settled");
        let term = (1..=4).find(|term| world.sealed.view.leader_of(*term) == 3).unwrap();
        let statement = stray_end(&world, 1, 3, term);
        assert!(ledger::read_statement(&world.sealed, &FakeTrust, &statement).is_ok(), "the charter alone does not know of the removal");
        for (node, kept) in [(1, false), (1, true), (0, false)] {
            let now = world.time();
            assert_eq!(world.with(node, |member, _, outs| member.end_by_statement(&statement, kept, now, outs)).unwrap_err(), "its author is no member of this epoch any more");
        }
        assert!((0..3).all(|node| world.member(node).state().ended().is_none()));
    }

    /// While a majority of the members is heard, their logs say the end: a
    /// statement one of them made alone is not taken, however long it is
    /// shown, by the leader or by another. It is what a machine has that
    /// hears nobody.
    #[test]
    fn a_statement_is_taken_by_a_machine_that_does_not_hear_the_members() {
        let mut world = world(72, 4);
        written(&mut world, &[1, 1, 1, 1]);
        let term = (2..=4).find(|term| world.sealed.view.leader_of(*term) == 3).unwrap();
        let statement = stray_end(&world, 1, 3, term);
        let shown = |world: &mut World, node: usize| {
            let now = world.time();
            world.with(node, |member, _, outs| member.end_by_statement(&statement, false, now, outs))
        };
        for _ in 0..(3 * FAILOVER_AFTER_MS / 1_000) {
            assert_eq!((shown(&mut world, 0), shown(&mut world, 1)), (Ok(false), Ok(false)));
            world.run(1_000);
        }
        assert!((0..4).all(|node| world.member(node).state().ended().is_none()));
        // Alone, it waits from then on, and takes it.
        world.isolate(1);
        world.run(HEARD_WITHIN_MS + 500);
        assert_eq!(shown(&mut world, 1), Ok(false), "the wait begins when nobody is heard");
        world.run(FAILOVER_AFTER_MS + 100);
        assert_eq!(shown(&mut world, 1), Ok(true));
        assert_eq!(world.member(1).state().ended(), Some(Outcome::Broken));
    }

    /// What a sealed ledger says of its end is read with the charter
    /// alone, and so is a member's word that a stream is its own. Neither
    /// reads when it was changed, is of another machine, or is a
    /// `declare` of a machine that could not lead the term it names.
    #[test]
    fn a_seals_statement_and_a_streams_binding_are_read_with_the_charter_alone() {
        let mut world = world(56, 3);
        written(&mut world, &[2, 1, 3]);
        let origin = [9u8; ledger::NAME_LEN];
        let binding = world.member(1).ledger_binding(&origin).expect("its key is written");
        let stray = world.with(1, |member, wall, outs| member.write_unchecked(frame::DECLARE, &[], ledger::declare_with(Outcome::Satisfied, "mine", &[]).encode_to_vec(), wall, outs)).unwrap();
        assert_eq!(close(&mut world, 0), Ok(Declared::Closing));
        assert!(world.run_until(5_000, |world| ended(world, &[0, 1, 2])));
        let Stand::Sealed { heads, statement } = world.member(2).ledger_stand() else { panic!("the ledger is sealed") };
        let sealed = &world.sealed;
        let closed = ledger::read_statement(sealed, &FakeTrust, &statement).unwrap();
        assert_eq!((closed.outcome, closed.note.as_str(), closed.author, closed.term), (Outcome::Satisfied, "the archives agree", 0, 1));
        assert_eq!(closed.heads, heads);
        assert_eq!(heads, vec![ledger_head(0, 2), ledger_head(1, 1), ledger_head(2, 3)]);
        assert!(closed.wall_ms >= WALL0);

        let refused = |statement: &LedgerStatement| ledger::read_statement(sealed, &FakeTrust, statement).unwrap_err();
        // Another epoch's, and one with a part missing.
        assert_eq!(refused(&LedgerStatement { epoch_id: vec![7; 16], ..statement.clone() }), "it is of another epoch");
        assert_eq!(refused(&LedgerStatement { key: None, ..statement.clone() }), "it carries no declare, or no key entry");
        assert_eq!(refused(&LedgerStatement { declare: None, ..statement.clone() }), "it carries no declare, or no key entry");
        // A declare whose body was changed after it was signed.
        let mut changed = statement.clone();
        let envelope = changed.declare.as_mut().unwrap();
        let mut body = crate::proto::EnvelopeBody::decode(envelope.body.as_slice()).unwrap();
        body.payload = ledger::declare_with(Outcome::Satisfied, "the archives agree", &[ledger_head(0, 9)]).encode_to_vec();
        envelope.body = body.encode_to_vec();
        assert_eq!(refused(&changed), "its declare is not signed with its author's key");
        // The key entry of another machine's start, and of another start
        // of the same machine.
        let first_keys: Vec<crate::proto::Envelope> = (0..3).map(|node| world.member(2).entry(node, 1).unwrap().envelope.clone()).collect();
        let key_of = |node: usize| first_keys[node].clone();
        assert_eq!(refused(&LedgerStatement { key: Some(key_of(1)), ..statement.clone() }), "its key entry is of another start than its declare");
        // A declare signed with the leader's key that names another start
        // than the key entry's, or another machine as its author.
        let leaders_start = first_keys[0].clone();
        let leaders_start = Entry::read(leaders_start).unwrap().body.start_id;
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&leaders_start.to_le_bytes());
        seed[8..16].copy_from_slice(&world.seed.to_le_bytes());
        let leaders_key = BusKey::from_seed(&seed);
        let resigned = |change: &dyn Fn(&mut crate::proto::EnvelopeBody)| {
            let mut body = crate::proto::EnvelopeBody::decode(statement.declare.as_ref().unwrap().body.as_slice()).unwrap();
            change(&mut body);
            let body = body.encode_to_vec();
            LedgerStatement { declare: Some(crate::proto::Envelope { signature: leaders_key.sign(crate::wire::CTX_ENTRY, &body), body }), ..statement.clone() }
        };
        assert!(ledger::read_statement(sealed, &FakeTrust, &resigned(&|_| {})).is_ok(), "signed again as it was, it reads");
        assert_eq!(refused(&resigned(&|body| body.start_id += 1)), "its key entry is of another start than its declare");
        assert_eq!(refused(&resigned(&|body| body.author = 1)), "its key entry is of another start than its declare");
        // A key entry that is no key entry, and parts that do not read.
        assert_eq!(refused(&LedgerStatement { key: statement.declare.clone(), ..statement.clone() }), "its key entry is no start's key");
        let unread = crate::proto::Envelope { body: vec![1, 2, 3], signature: Vec::new() };
        assert_eq!(refused(&LedgerStatement { key: Some(unread.clone()), ..statement.clone() }), "its key entry does not read");
        assert_eq!(refused(&LedgerStatement { declare: Some(unread), ..statement.clone() }), "its declare does not read");
        // An entry of the leader's that is no declare.
        let pause = world.member(2).entry(0, places(&world, 2, 0, frame::PAUSE)[0]).unwrap().envelope.clone();
        assert_eq!(refused(&LedgerStatement { declare: Some(pause), ..statement.clone() }), "its declare is no declare of this epoch");
        // A declare that its author signed and could not lead the term of.
        let strays = world.member(2).entry(1, stray.seq).expect("the stray declare is held").envelope.clone();
        assert_eq!(
            refused(&LedgerStatement { epoch_id: statement.epoch_id.clone(), declare: Some(strays), key: Some(key_of(1)) }),
            "its declare was written by a machine that cannot lead term 1"
        );
        // A declare of the leader's own that says no end, or names no end
        // of the ledger: what a service that misbehaves would write.
        let mut world = world;
        let sealed = world.sealed.clone();
        let refused = |statement: &LedgerStatement| ledger::read_statement(&sealed, &FakeTrust, statement).unwrap_err();
        let voided = Declare { outcome: Outcome::Voided as i32, ledger_sealed: true, ..Default::default() };
        let no_end = Declare { outcome: Outcome::Satisfied as i32, ..Default::default() };
        let strays: Vec<EntryRef> = [voided, no_end].iter().map(|said| world.with(0, |member, wall, outs| member.write_unchecked(frame::DECLARE, &[], said.encode_to_vec(), wall, outs)).unwrap()).collect();
        world.run(100);
        let leaders = |world: &World, at: EntryRef| LedgerStatement { declare: Some(world.member(0).entry(0, at.seq).expect("it is on the leader's disk").envelope.clone()), ..statement.clone() };
        assert_eq!(refused(&leaders(&world, strays[0])), "its declare says neither satisfied nor broken");
        assert_eq!(refused(&leaders(&world, strays[1])), "its declare names no end of the ledger");

        // A key entry is its start's when its certificate vouches for it:
        // one that names another start or another charter, whose
        // certificate is another machine's, whose voucher is over another
        // key, or that is not signed with the key it brings, is none.
        let whole = crate::proto::KeyRecord::decode(world.member(1).entry(1, 1).unwrap().body.payload.as_slice()).unwrap();
        let start = whole.start_id;
        let another = crate::crypto::BusKey::from_seed(&[5; 32]).public().to_vec();
        let others_leaf = fake::leaf(NAMES[2], start);
        let not_keys = [
            crate::proto::KeyRecord { start_id: start + 1, ..whole.clone() },
            crate::proto::KeyRecord { charter_sha256: vec![7; 32], ..whole.clone() },
            crate::proto::KeyRecord { voucher: fake::sign(&others_leaf, &voucher_message(&sealed.view.epoch, StartId(start), &whole.bus_public_key)), leaf_certificate: others_leaf, ..whole.clone() },
            crate::proto::KeyRecord { voucher: fake::sign(&whole.leaf_certificate, &voucher_message(&sealed.view.epoch, StartId(start), &another)), ..whole.clone() },
            crate::proto::KeyRecord { voucher: fake::sign(&whole.leaf_certificate, &voucher_message(&sealed.view.epoch, StartId(start), &another)), bus_public_key: another.clone(), ..whole.clone() },
        ];
        for (case, record) in not_keys.iter().enumerate() {
            let at = world.with(1, |member, wall, outs| member.write_unchecked(frame::KEY, &[], record.encode_to_vec(), wall, outs)).unwrap();
            world.run(50);
            let key = world.member(1).entry(1, at.seq).expect("it is on its author's disk").envelope.clone();
            let binding = crate::proto::LedgerBinding { key: Some(key.clone()), ..binding.clone() };
            assert_eq!(ledger::read_binding(&sealed, &FakeTrust, &binding, &origin).unwrap_err(), "its key entry is not vouched for by a certificate of a machine of this epoch", "case {case}");
            assert_eq!(refused(&LedgerStatement { key: Some(key), ..statement.clone() }), "its key entry is not vouched for by a certificate of a machine of this epoch", "case {case}");
            assert!(world.member(2).heads()[1] < at.seq, "case {case}: no member takes it into its log");
        }
        // The same record, whole, is one: the cases above fail for what
        // each of them changed.
        let again = world.with(1, |member, wall, outs| member.write_unchecked(frame::KEY, &[], whole.encode_to_vec(), wall, outs)).unwrap();
        world.run(50);
        let key = world.member(1).entry(1, again.seq).unwrap().envelope.clone();
        assert_eq!(ledger::read_binding(&sealed, &FakeTrust, &crate::proto::LedgerBinding { key: Some(key), ..binding.clone() }, &origin), Ok(1));
        let sealed = &sealed;

        // The binding: the second machine's word for a stream.
        assert_eq!(ledger::read_binding(sealed, &FakeTrust, &binding, &origin), Ok(1));
        // It binds the stream it stands in: a member may sign the name of
        // another's stream, and can write that word in its own alone.
        assert_eq!(ledger::read_binding(sealed, &FakeTrust, &binding, &[7; ledger::NAME_LEN]).unwrap_err(), "it names another stream than the one it stands in");
        let not = |binding: &crate::proto::LedgerBinding| ledger::read_binding(sealed, &FakeTrust, binding, &<[u8; ledger::NAME_LEN]>::try_from(binding.origin.as_slice()).unwrap_or(origin)).unwrap_err();
        assert_eq!(not(&crate::proto::LedgerBinding { member: 2, ..binding.clone() }), "it names another member than its key entry's author");
        assert_eq!(not(&crate::proto::LedgerBinding { origin: vec![8; ledger::NAME_LEN], ..binding.clone() }), "it is not signed with its member's key");
        assert_eq!(not(&crate::proto::LedgerBinding { origin: vec![9; 31], ..binding.clone() }), "it names no stream");
        assert_eq!(not(&crate::proto::LedgerBinding { epoch_id: vec![7; 16], ..binding.clone() }), "it is of another epoch");
        assert_eq!(not(&crate::proto::LedgerBinding { key: None, ..binding.clone() }), "it carries no key entry");
        assert_eq!(not(&crate::proto::LedgerBinding { key: Some(key_of(0)), ..binding.clone() }), "it names another member than its key entry's author");
        let mut resigned = binding.clone();
        resigned.signature[0] ^= 1;
        assert_eq!(not(&resigned), "it is not signed with its member's key");
        // A declare's signature is no binding's, and a binding's no entry's.
        let Stand::Sealed { statement, .. } = world.member(2).ledger_stand() else { unreachable!() };
        let declare = statement.declare.unwrap();
        assert_eq!(not(&crate::proto::LedgerBinding { signature: declare.signature.clone(), ..binding.clone() }), "it is not signed with its member's key");
    }
}
