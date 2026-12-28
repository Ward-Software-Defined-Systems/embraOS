//! The responder (RFC 6762, with DNS-SD's records, RFC 6763), with no I/O:
//! it is handed the time, random bytes, what arrived on which card and the
//! cards' addresses, and hands back what to send where. Its sockets are
//! `sockets.rs`'s.
//!
//! It answers for one host name under `.local`: with the addresses of the
//! card a question came on alone (IPv4, and the card's link-local IPv6
//! address, where the console's doors answer), and for the consoles it
//! announces (`_https._tcp`, the path in TXT, never the access token). It
//! probes before it answers, announces twice, honours a question's unicast
//! bit and a question from a port other than mDNS's, leaves out what the
//! asker holds already, says "no such record" for a type the name does not
//! have, sends no record twice within a second on a card, settles two
//! simultaneous probes by their records, ignores its own packets, stops and
//! says so on a conflict, and takes its records back at its stop.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use embra_swarm::time::Time;

use super::wire::{self, CLASS_IN, Message, Name, Question, Rdata, Record, TYPE_A, TYPE_AAAA, TYPE_ANY, TYPE_NSEC, TYPE_SRV, TYPE_TXT};

/// How long a record of the host's name is kept, and any other (RFC 6762 10).
const HOST_TTL: u32 = 120;
const OTHER_TTL: u32 = 4500;
/// A record answered to a question from another port is kept no longer
/// than this (RFC 6762 6.7).
const LEGACY_TTL: u32 = 10;
/// How many questions of one message are read. A resolver asks a few at a
/// time; one message has room for many hundreds.
const QUESTIONS_READ: usize = 32;
/// Probes, a quarter second apart, three of them (8.1); two announcements
/// a second apart (8.3); the wait after a lost tiebreak (8.2).
const PROBE_EVERY_MS: u64 = 250;
const PROBES: u32 = 3;
const ANNOUNCE_EVERY_MS: u64 = 1_000;
const ANNOUNCEMENTS: u32 = 2;
const LOST_TIEBREAK_WAIT_MS: u64 = 1_000;
/// No record is multicast on a card twice within this (6).
const ONCE_A_SECOND_MS: u64 = 1_000;
/// A shared record's answer waits 20 to 120 ms (6).
const SHARED_DELAY_MS: (u64, u64) = (20, 120);

/// A card the responder answers on: its index, and its addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub index: u32,
    pub v4: Vec<Ipv4Addr>,
    pub v6: Vec<Ipv6Addr>,
}

impl Card {
    fn holds(&self, ip: IpAddr) -> bool {
        match ip.to_canonical() {
            IpAddr::V4(v4) => self.v4.contains(&v4),
            IpAddr::V6(v6) => self.v6.contains(&v6),
        }
    }
}

/// A console announced by DNS-SD: its instance's name, its port, its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Console {
    pub instance: String,
    pub port: u16,
    pub path: String,
}

/// Where a message goes: mDNS's group on the card (on each family it has
/// there), or one address by unicast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum To {
    Group,
    Unicast(SocketAddr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Send {
    pub card: u32,
    pub to: To,
    pub message: Message,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Probing,
    Running,
    /// Another machine answers to the name: nothing is answered.
    Conflict,
    Stopped,
}

/// A small generator of the waits, seeded with random bytes it is handed.
struct Jitter(u64);

impl Jitter {
    fn next(&mut self, low: u64, high: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        low + self.0 % (high - low + 1)
    }
}

pub struct Responder {
    host: Name,
    consoles: Vec<Console>,
    cards: Vec<Card>,
    state: State,
    probes: u32,
    announcements: u32,
    next: Option<Time>,
    /// When each record was last multicast on a card: the card, the name,
    /// the type and the data.
    multicast_at: HashMap<(u32, Vec<u8>), Time>,
    pending: Vec<(Time, Send)>,
    jitter: Jitter,
}

/// The name a DNS-SD instance is under.
fn instance_name(instance: &str) -> Option<Name> {
    Name::of(&[instance, "_https", "_tcp", "local"])
}

fn service_type() -> Name {
    Name::of(&["_https", "_tcp", "local"]).expect("a fixed name")
}

fn services() -> Name {
    Name::of(&["_services", "_dns-sd", "_udp", "local"]).expect("a fixed name")
}

fn key(card: u32, record: &Record) -> (u32, Vec<u8>) {
    let mut bytes = record.name.text().to_ascii_lowercase().into_bytes();
    bytes.extend_from_slice(&record.data.rtype().to_be_bytes());
    bytes.extend_from_slice(&record.data.canonical());
    (card, bytes)
}

fn record(name: &Name, flush: bool, ttl: u32, data: Rdata) -> Record {
    Record { name: name.clone(), class: CLASS_IN, flush, ttl, data }
}

impl Responder {
    /// A responder for `host` (`<name>.local`) and these consoles, on these
    /// cards: it begins probing at a random moment within a quarter second.
    pub fn new(host: Name, consoles: Vec<Console>, cards: Vec<Card>, now: Time, random: u64) -> Responder {
        let mut jitter = Jitter(random | 1);
        let first = now.after(jitter.next(0, PROBE_EVERY_MS));
        let consoles = consoles.into_iter().filter(|console| instance_name(&console.instance).is_some()).collect();
        Responder { host, consoles, cards, state: State::Probing, probes: 0, announcements: 0, next: Some(first), multicast_at: HashMap::new(), pending: Vec::new(), jitter }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// The unique records of a card: the host's addresses on it, each
    /// console's SRV and TXT, and the NSEC that says which types the host's
    /// name has.
    fn unique(&self, card: &Card) -> Vec<Record> {
        let mut out: Vec<Record> = card.v4.iter().map(|ip| record(&self.host, true, HOST_TTL, Rdata::A(*ip))).collect();
        out.extend(card.v6.iter().filter(|ip| ip.is_unicast_link_local()).map(|ip| record(&self.host, true, HOST_TTL, Rdata::Aaaa(*ip))));
        for console in &self.consoles {
            let Some(name) = instance_name(&console.instance) else { continue };
            out.push(record(&name, true, HOST_TTL, Rdata::Srv { priority: 0, weight: 0, port: console.port, target: self.host.clone() }));
            out.push(record(&name, true, OTHER_TTL, Rdata::Txt(vec![format!("path={}", console.path).into_bytes()])));
        }
        out
    }

    /// The shared records: the service type's instances, and the service
    /// type among the services (RFC 6763 9).
    fn shared(&self) -> Vec<Record> {
        let mut out: Vec<Record> = self.consoles.iter().filter_map(|console| instance_name(&console.instance)).map(|name| record(&service_type(), false, OTHER_TTL, Rdata::Ptr(name))).collect();
        if !out.is_empty() {
            out.push(record(&services(), false, OTHER_TTL, Rdata::Ptr(service_type())));
        }
        out
    }

    /// The types each of the names it answers for has, for an NSEC.
    fn types_of(&self, card: &Card, name: &Name) -> Vec<u16> {
        let mut types: Vec<u16> = self.unique(card).iter().chain(&self.shared()).filter(|r| r.name == *name).map(|r| r.data.rtype()).collect();
        types.push(TYPE_NSEC);
        types.sort_unstable();
        types.dedup();
        types
    }

    fn nsec(&self, card: &Card, name: &Name) -> Record {
        record(name, true, HOST_TTL, Rdata::Nsec { next: name.clone(), types: self.types_of(card, name) })
    }

    /// The names it must be the one machine to hold: the host's, and each
    /// console's instance.
    fn unique_names(&self) -> Vec<Name> {
        let mut names = vec![self.host.clone()];
        names.extend(self.consoles.iter().filter_map(|console| instance_name(&console.instance)));
        names
    }

    fn probe(&self, card: &Card) -> Message {
        let questions = self.unique_names().into_iter().map(|name| Question { name, qtype: TYPE_ANY, class: CLASS_IN, unicast: false }).collect();
        Message { questions, authority: self.unique(card), ..Message::default() }
    }

    fn announcement(&self, card: &Card, ttl: Option<u32>) -> Message {
        let mut answers: Vec<Record> = self.unique(card).into_iter().chain(self.shared()).collect();
        if let Some(ttl) = ttl {
            for answer in &mut answers {
                answer.ttl = ttl;
            }
        }
        Message { response: true, authoritative: true, answers, ..Message::default() }
    }

    /// A multicast of these records on a card, each left out that was
    /// multicast there within the second.
    fn multicast(&mut self, now: Time, card: u32, mut message: Message) -> Option<Send> {
        for section in [&mut message.answers, &mut message.additional] {
            section.retain(|r| self.multicast_at.get(&key(card, r)).is_none_or(|at| now.since(*at) >= ONCE_A_SECOND_MS));
        }
        if message.answers.is_empty() {
            return None;
        }
        for r in message.answers.iter().chain(&message.additional) {
            self.multicast_at.insert(key(card, r), now);
        }
        Some(Send { card, to: To::Group, message })
    }

    /// What is due now: a probe, an announcement, an answer that waited.
    pub fn tick(&mut self, now: Time) -> Vec<Send> {
        let mut out = Vec::new();
        if self.next.is_some_and(|at| now >= at) {
            match self.state {
                State::Probing if self.probes < PROBES => {
                    self.probes += 1;
                    self.next = Some(now.after(PROBE_EVERY_MS));
                    for card in &self.cards {
                        out.push(Send { card: card.index, to: To::Group, message: self.probe(card) });
                    }
                }
                State::Probing => {
                    self.state = State::Running;
                    self.announce(now, &mut out);
                }
                State::Running if self.announcements < ANNOUNCEMENTS => self.announce(now, &mut out),
                _ => self.next = None,
            }
        }
        if self.state == State::Running {
            let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending).into_iter().partition(|(at, _)| now >= *at);
            self.pending = later;
            for (_, send) in due {
                if let Some(send) = self.multicast(now, send.card, send.message) {
                    out.push(send);
                }
            }
        }
        out
    }

    fn announce(&mut self, now: Time, out: &mut Vec<Send>) {
        self.announcements += 1;
        self.next = (self.announcements < ANNOUNCEMENTS).then(|| now.after(ANNOUNCE_EVERY_MS));
        for card in self.cards.clone() {
            let message = self.announcement(&card, None);
            out.extend(self.multicast(now, card.index, message));
        }
    }

    /// The cards and their addresses changed. A card that came, or whose
    /// addresses changed, never heard this machine ask for its names as it
    /// holds them now: the responder goes back to its start, asks three
    /// times on every card after a random moment within a quarter second,
    /// and announces when nobody answered (RFC 6762, 8: at a change of a
    /// link the two startup steps are taken again). Until then it answers
    /// for nothing, as at its start. An announcement carries the flush bit:
    /// sent unasked on a link where another machine holds the name, it put
    /// that machine's records out of its neighbours' caches, and a
    /// responder that started before the machine had a card had asked
    /// nobody at all. A card that left changes nothing.
    pub fn set_cards(&mut self, now: Time, cards: Vec<Card>) {
        let changed = cards.iter().any(|card| !self.cards.contains(card));
        self.cards = cards;
        if changed && matches!(self.state, State::Probing | State::Running) {
            self.state = State::Probing;
            self.probes = 0;
            self.announcements = 0;
            self.next = Some(now.after(self.jitter.next(0, PROBE_EVERY_MS)));
            self.multicast_at.clear();
            self.pending.clear();
        }
    }

    /// What arrived on a card from `from`.
    pub fn arrived(&mut self, now: Time, card: u32, from: SocketAddr, bytes: &[u8]) -> Vec<Send> {
        if matches!(self.state, State::Conflict | State::Stopped) {
            return Vec::new();
        }
        // Its own packets, heard on another card or reflected, are its own.
        if self.cards.iter().any(|held| held.holds(from.ip())) {
            return Vec::new();
        }
        let Ok(message) = wire::read(bytes) else { return Vec::new() };
        if message.opcode != 0 || message.rcode != 0 {
            return Vec::new();
        }
        let Some(card) = self.cards.iter().find(|held| held.index == card).cloned() else { return Vec::new() };
        if message.response {
            self.heard_answers(&message, &card);
            return Vec::new();
        }
        if self.state == State::Probing {
            self.heard_probe(now, &message, &card);
            return Vec::new();
        }
        self.answer(now, &message, &card, from)
    }

    /// A response that holds a record of one of its unique names with other
    /// data is another machine's claim to the name: a conflict. Records
    /// that are its own data are no conflict.
    fn heard_answers(&mut self, message: &Message, card: &Card) {
        let names = self.unique_names();
        let ours = self.unique(card);
        let claims = message.answers.iter().chain(&message.additional).filter(|r| r.class == CLASS_IN && names.contains(&r.name) && matches!(r.data.rtype(), TYPE_A | TYPE_AAAA | TYPE_SRV | TYPE_TXT));
        for claim in claims {
            let same_name_and_type: Vec<&Record> = ours.iter().filter(|r| r.name == claim.name && r.data.rtype() == claim.data.rtype()).collect();
            if !same_name_and_type.iter().any(|r| r.data.canonical() == claim.data.canonical()) {
                self.state = State::Conflict;
                self.pending.clear();
                return;
            }
        }
    }

    /// A probe of another machine for one of its names while it probes:
    /// the two settle it by their records (RFC 6762 8.2). The machine whose
    /// records compare the later wins; the other waits a second and probes
    /// again. Records that are the same are no conflict.
    fn heard_probe(&mut self, now: Time, message: &Message, card: &Card) {
        for name in self.unique_names() {
            if !message.questions.iter().any(|q| q.name == name) {
                continue;
            }
            let sorted = |records: Vec<&Record>| {
                let mut out: Vec<(u16, u16, Vec<u8>)> = records.into_iter().map(|r| (r.class, r.data.rtype(), r.data.canonical())).collect();
                out.sort();
                out
            };
            let theirs = sorted(message.authority.iter().filter(|r| r.name == name).collect());
            if theirs.is_empty() {
                continue;
            }
            let ours = sorted(self.unique(card).iter().filter(|r| r.name == name).collect::<Vec<_>>().into_iter().collect());
            if ours < theirs {
                self.probes = 0;
                self.next = Some(now.after(LOST_TIEBREAK_WAIT_MS));
                return;
            }
        }
    }

    /// The answer to a question: by multicast, or by unicast to an asker
    /// that set the unicast bit or asked from another port than mDNS's.
    fn answer(&mut self, now: Time, message: &Message, card: &Card, from: SocketAddr) -> Vec<Send> {
        let legacy = from.port() != embra_boot::mdns::PORT;
        let unique = self.unique(card);
        let shared = self.shared();
        let mut answers: Vec<Record> = Vec::new();
        let mut additional: Vec<Record> = Vec::new();
        let mut any_shared = false;
        let mut unicast = legacy;
        let mut answered = Vec::new();
        for question in message.questions.iter().take(QUESTIONS_READ).filter(|q| q.class == CLASS_IN) {
            let matching = |r: &&Record| r.name == question.name && (question.qtype == TYPE_ANY || question.qtype == r.data.rtype());
            let from_unique: Vec<Record> = unique.iter().filter(matching).cloned().collect();
            let from_shared: Vec<Record> = shared.iter().filter(matching).cloned().collect();
            if from_unique.is_empty() && from_shared.is_empty() {
                // A name it holds, a type it does not have: no such record.
                if self.unique_names().contains(&question.name) && question.qtype != TYPE_NSEC {
                    answers.push(self.nsec(card, &question.name));
                    answered.push(question.clone());
                }
                continue;
            }
            answered.push(question.clone());
            unicast |= question.unicast;
            any_shared |= !from_shared.is_empty();
            for found in from_shared.iter().chain(&from_unique) {
                // What a PTR points at, and an SRV's target's addresses (RFC 6763 12).
                match &found.data {
                    Rdata::Ptr(target) => additional.extend(unique.iter().filter(|r| r.name == *target).cloned()),
                    Rdata::Srv { target, .. } => additional.extend(unique.iter().filter(|r| r.name == *target).cloned()),
                    _ => {}
                }
                if let Rdata::Ptr(target) = &found.data {
                    let host = self.host.clone();
                    if unique.iter().any(|r| r.name == *target && matches!(r.data, Rdata::Srv { .. })) {
                        additional.extend(unique.iter().filter(|r| r.name == host).cloned());
                    }
                }
            }
            answers.extend(from_shared);
            answers.extend(from_unique);
        }
        // What the asker says it holds, with at least half the time to
        // live, is not sent again (7.1).
        answers.retain(|ours| !message.answers.iter().any(|known| known.name == ours.name && known.data.canonical() == ours.data.canonical() && known.ttl >= ours.ttl / 2));
        once(&mut answers);
        additional.retain(|r| !answers.contains(r));
        once(&mut additional);
        if answers.is_empty() {
            return Vec::new();
        }
        if legacy {
            // A question from another port: its id and its question back, no
            // flush bit, a short life (6.7). What was asked beside it and is
            // answered by nobody here is not repeated.
            for r in answers.iter_mut().chain(additional.iter_mut()) {
                r.flush = false;
                r.ttl = r.ttl.min(LEGACY_TTL);
            }
            let reply = Message { id: message.id, response: true, authoritative: true, questions: answered, answers, additional, ..Message::default() };
            return vec![Send { card: card.index, to: To::Unicast(from), message: reply }];
        }
        let reply = Message { response: true, authoritative: true, answers, additional, ..Message::default() };
        if unicast {
            return vec![Send { card: card.index, to: To::Unicast(from), message: reply }];
        }
        if any_shared {
            let wait = self.jitter.next(SHARED_DELAY_MS.0, SHARED_DELAY_MS.1);
            self.pending.push((now.after(wait), Send { card: card.index, to: To::Group, message: reply }));
            return Vec::new();
        }
        self.multicast(now, card.index, reply).into_iter().collect()
    }

    /// At its stop: every record it announced, with no time to live left
    /// (a goodbye, 10.1), on every card. Nothing after.
    pub fn stop(&mut self) -> Vec<Send> {
        let said = self.state == State::Running;
        self.state = State::Stopped;
        if !said {
            return Vec::new();
        }
        self.cards.iter().map(|card| Send { card: card.index, to: To::Group, message: self.announcement(card, Some(0)) }).collect()
    }
}

/// Keeps the first of each record: two services that point at the host
/// bring its addresses twice, and two questions can find one record twice.
fn once(records: &mut Vec<Record>) {
    let mut kept: Vec<Record> = Vec::with_capacity(records.len());
    records.retain(|record| {
        let first = !kept.contains(record);
        if first {
            kept.push(record.clone());
        }
        first
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mdns::wire::TYPE_PTR;

    fn host() -> Name {
        Name::dotted("orrery.local").unwrap()
    }

    fn cards() -> Vec<Card> {
        vec![
            Card { index: 2, v4: vec![Ipv4Addr::new(192, 0, 2, 17)], v6: vec!["fe80::200:5eff:fe00:5317".parse().unwrap(), "2001:db8::17".parse().unwrap()] },
            Card { index: 3, v4: vec![], v6: vec!["fe80::200:5eff:fe00:5318".parse().unwrap()] },
        ]
    }

    fn consoles() -> Vec<Console> {
        vec![Console { instance: "orrery console".into(), port: 3345, path: "/embraOS".into() }, Console { instance: "orrery swarm page".into(), port: 3346, path: "/embraOS_Epoch_Swarm".into() }]
    }

    fn responder() -> Responder {
        Responder::new(host(), consoles(), cards(), Time(0), 0x5eed)
    }

    /// Ticks every 10 ms from `from` to `to`, gathering what is sent.
    fn run(r: &mut Responder, from: u64, to: u64) -> Vec<(u64, Send)> {
        let mut out = Vec::new();
        let mut now = from;
        while now <= to {
            out.extend(r.tick(Time(now)).into_iter().map(|send| (now, send)));
            now += 10;
        }
        out
    }

    fn running() -> Responder {
        let mut r = responder();
        run(&mut r, 0, 3_000);
        assert_eq!(r.state(), State::Running);
        r
    }

    fn query(questions: Vec<(Name, u16, bool)>) -> Vec<u8> {
        wire::write(&Message { id: 77, questions: questions.into_iter().map(|(name, qtype, unicast)| Question { name, qtype, class: CLASS_IN, unicast }).collect(), ..Message::default() })
    }

    fn asker(port: u16) -> SocketAddr {
        SocketAddr::new("192.0.2.40".parse().unwrap(), port)
    }

    #[test]
    fn a_name_is_probed_three_times_a_quarter_second_apart_before_it_is_answered_for() {
        let mut r = responder();
        let sent = run(&mut r, 0, 1_000);
        let probes: Vec<u64> = sent.iter().filter(|(_, s)| !s.message.response && s.card == 2).map(|(at, _)| *at).collect();
        assert_eq!(probes.len(), 3, "{probes:?}");
        assert!(probes[0] <= PROBE_EVERY_MS);
        assert!(probes.windows(2).all(|pair| pair[1] - pair[0] == PROBE_EVERY_MS), "{probes:?}");
        let first = &sent.iter().find(|(_, s)| !s.message.response).unwrap().1.message;
        assert!(first.questions.iter().all(|q| q.qtype == TYPE_ANY && !q.unicast));
        assert_eq!(first.questions.len(), 3, "the host's name and both consoles' instances");
        assert!(first.authority.iter().any(|r| r.data == Rdata::A(Ipv4Addr::new(192, 0, 2, 17))), "the records it proposes");
        // Asked while it probes: nothing is answered yet.
        let mut early = responder();
        early.tick(Time(0));
        assert!(early.arrived(Time(10), 2, asker(5353), &query(vec![(host(), TYPE_A, false)])).is_empty());
        let answered = sent.iter().position(|(_, s)| s.message.response).unwrap();
        assert!(sent[answered].0 >= probes[2] + PROBE_EVERY_MS, "the first answer comes a quarter second after the third probe");
    }

    #[test]
    fn a_name_that_was_probed_is_announced_twice_a_second_apart() {
        let mut r = responder();
        let sent = run(&mut r, 0, 5_000);
        let announced: Vec<u64> = sent.iter().filter(|(_, s)| s.message.response && s.card == 2).map(|(at, _)| *at).collect();
        assert_eq!(announced.len(), ANNOUNCEMENTS as usize, "{announced:?}");
        assert_eq!(announced[1] - announced[0], ANNOUNCE_EVERY_MS);
        let first = &sent.iter().find(|(_, s)| s.message.response && s.card == 2).unwrap().1.message;
        assert!(first.answers.iter().filter(|r| r.name == host()).all(|r| r.flush), "the host's records are unique: the flush bit");
        assert!(first.answers.iter().filter(|r| matches!(r.data, Rdata::Ptr(_))).all(|r| !r.flush), "a shared record has no flush bit");
    }

    #[test]
    fn a_question_is_answered_with_the_cards_own_addresses_and_no_other_cards() {
        let mut r = running();
        let on_two = r.arrived(Time(4_000), 2, asker(5353), &query(vec![(host(), TYPE_ANY, false)]));
        assert_eq!(on_two.len(), 1);
        let addresses: Vec<&Rdata> = on_two[0].message.answers.iter().map(|r| &r.data).filter(|d| matches!(d, Rdata::A(_) | Rdata::Aaaa(_))).collect();
        assert_eq!(addresses, [&Rdata::A(Ipv4Addr::new(192, 0, 2, 17)), &Rdata::Aaaa("fe80::200:5eff:fe00:5317".parse().unwrap())], "card 2's own, its link-local IPv6 alone");
        let on_three = r.arrived(Time(4_000), 3, asker(5353), &query(vec![(host(), TYPE_AAAA, false)]));
        assert_eq!(on_three[0].message.answers.iter().map(|r| &r.data).collect::<Vec<_>>(), [&Rdata::Aaaa("fe80::200:5eff:fe00:5318".parse().unwrap())]);
        assert_eq!((on_two[0].card, on_three[0].card), (2, 3));
        // A name it does not hold: nothing.
        assert!(r.arrived(Time(4_100), 2, asker(5353), &query(vec![(Name::dotted("other.local").unwrap(), TYPE_A, false)])).is_empty());
    }

    /// A message of another opcode, or with an error code, is ignored
    /// (RFC 6762 18.3, 18.11), and a question of another class than IN
    /// is answered by nothing.
    #[test]
    fn a_message_mdns_does_not_take_is_ignored() {
        let mut r = running();
        let asked = |opcode: u8, rcode: u8, class: u16| {
            wire::write(&Message { opcode, rcode, questions: vec![Question { name: host(), qtype: TYPE_A, class, unicast: false }], ..Message::default() })
        };
        assert!(r.arrived(Time(4_000), 2, asker(5353), &asked(1, 0, CLASS_IN)).is_empty(), "another opcode");
        assert!(r.arrived(Time(4_000), 2, asker(5353), &asked(0, 3, CLASS_IN)).is_empty(), "an error code");
        assert!(r.arrived(Time(4_000), 2, asker(5353), &asked(0, 0, 3)).is_empty(), "another class");
        assert!(r.arrived(Time(4_000), 2, asker(5353), &[1, 2, 3]).is_empty(), "no message");
        assert_eq!(r.arrived(Time(4_000), 2, asker(5353), &asked(0, 0, CLASS_IN)).len(), 1);
        assert!(r.arrived(Time(4_000), 9, asker(5353), &asked(0, 0, CLASS_IN)).is_empty(), "a card it does not answer on");
    }

    #[test]
    fn a_question_from_another_port_gets_its_id_and_its_question_back_by_unicast() {
        let mut r = running();
        let sent = r.arrived(Time(4_000), 2, asker(40_000), &query(vec![(host(), TYPE_A, false)]));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, To::Unicast(asker(40_000)));
        let reply = &sent[0].message;
        assert_eq!((reply.id, reply.questions.len()), (77, 1));
        assert!(reply.answers.iter().all(|r| r.ttl <= LEGACY_TTL && !r.flush));
        // The unicast bit on a question from mDNS's port: unicast as well, with its id unset.
        let sent = r.arrived(Time(4_100), 2, asker(5353), &query(vec![(host(), TYPE_A, true)]));
        assert_eq!(sent[0].to, To::Unicast(asker(5353)));
    }

    /// A message has room for many hundreds of questions. The first few are
    /// read, and an answer by unicast repeats the ones it answers: it is no
    /// longer than what was asked for, whatever stood beside it.
    #[test]
    fn an_answer_repeats_the_questions_it_answers_and_no_others() {
        let mut r = running();
        let other = |n: usize| (Name::dotted(&format!("sextant{n}.local")).unwrap(), TYPE_A, false);
        let mut asked: Vec<_> = (0..QUESTIONS_READ - 1).map(other).collect();
        asked.push((host(), TYPE_A, false));
        asked.extend((0..400).map(|n| other(1_000 + n)));
        let sent = r.arrived(Time(4_000), 2, asker(40_000), &query(asked));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].message.questions, [Question { name: host(), qtype: TYPE_A, class: CLASS_IN, unicast: false }]);
        // A question past the ones that are read is not answered.
        let mut asked: Vec<_> = (0..QUESTIONS_READ).map(other).collect();
        asked.push((host(), TYPE_A, false));
        assert!(r.arrived(Time(4_100), 2, asker(40_000), &query(asked)).is_empty());
    }

    #[test]
    fn an_answer_the_asker_already_holds_is_not_sent_again() {
        let mut r = running();
        let known = Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(Ipv4Addr::new(192, 0, 2, 17)) };
        let mut message = Message { id: 0, questions: vec![Question { name: host(), qtype: TYPE_A, class: CLASS_IN, unicast: false }], answers: vec![known.clone()], ..Message::default() };
        assert!(r.arrived(Time(4_000), 2, asker(5353), &wire::write(&message)).is_empty(), "it holds the answer");
        message.answers[0].ttl = HOST_TTL / 2 - 1;
        assert_eq!(r.arrived(Time(5_100), 2, asker(5353), &wire::write(&message)).len(), 1, "with less than half its life left, it is sent");
    }

    #[test]
    fn a_type_the_name_does_not_have_is_answered_as_not_there() {
        let mut r = running();
        let sent = r.arrived(Time(4_000), 3, asker(5353), &query(vec![(host(), TYPE_A, false)]));
        assert_eq!(sent.len(), 1, "card 3 has no IPv4 address");
        let nsec = &sent[0].message.answers[0];
        assert_eq!(nsec.name, host());
        assert!(matches!(&nsec.data, Rdata::Nsec { types, .. } if types.contains(&TYPE_AAAA) && !types.contains(&TYPE_A)), "{nsec:?}");
    }

    #[test]
    fn a_name_another_machine_holds_stops_the_responder_and_is_said() {
        let theirs = Message { response: true, answers: vec![Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(Ipv4Addr::new(192, 0, 2, 99)) }], ..Message::default() };
        // While it probes.
        let mut r = responder();
        r.tick(Time(0));
        r.arrived(Time(100), 2, asker(5353), &wire::write(&theirs));
        assert_eq!(r.state(), State::Conflict);
        assert!(run(&mut r, 100, 3_000).is_empty(), "nothing more is sent");
        // While it runs.
        let mut r = running();
        r.arrived(Time(4_000), 2, asker(5353), &wire::write(&theirs));
        assert_eq!(r.state(), State::Conflict);
        assert!(r.arrived(Time(4_100), 2, asker(5353), &query(vec![(host(), TYPE_A, false)])).is_empty());
        // Its own data heard from another machine (a cache's answer) is no conflict.
        let mut r = running();
        let same = Message { response: true, answers: vec![Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(Ipv4Addr::new(192, 0, 2, 17)) }], ..Message::default() };
        r.arrived(Time(4_000), 2, asker(5353), &wire::write(&same));
        assert_eq!(r.state(), State::Running);
    }

    #[test]
    fn two_machines_that_probe_one_name_at_once_settle_it_by_their_records() {
        let probe_of = |ip: Ipv4Addr| {
            wire::write(&Message {
                questions: vec![Question { name: host(), qtype: TYPE_ANY, class: CLASS_IN, unicast: false }],
                authority: vec![Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(ip) }],
                ..Message::default()
            })
        };
        // A later address wins (192.0.2.99 > 192.0.2.17): this one waits a second and probes again.
        let mut r = responder();
        r.tick(Time(0));
        r.arrived(Time(50), 2, asker(5353), &probe_of(Ipv4Addr::new(192, 0, 2, 99)));
        let sent = run(&mut r, 60, 1_000);
        assert!(sent.iter().all(|(at, s)| s.message.response || *at >= 1_050), "no probe before the second is over");
        assert_eq!(r.state(), State::Probing);
        // An earlier one loses: this one goes on.
        let mut r = responder();
        r.tick(Time(0));
        r.arrived(Time(50), 2, asker(5353), &probe_of(Ipv4Addr::new(192, 0, 2, 1)));
        run(&mut r, 60, 3_000);
        assert_eq!(r.state(), State::Running);
    }

    #[test]
    fn this_machines_own_packets_heard_on_another_card_are_no_conflict() {
        let mut r = running();
        let own = Message { response: true, answers: vec![Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(Ipv4Addr::new(192, 0, 2, 50)) }], ..Message::default() };
        let from_itself = SocketAddr::new("fe80::200:5eff:fe00:5318".parse().unwrap(), 5353);
        r.arrived(Time(4_000), 2, from_itself, &wire::write(&own));
        assert_eq!(r.state(), State::Running, "a packet from one of its own addresses is its own");
        assert!(r.arrived(Time(4_000), 2, from_itself, &query(vec![(host(), TYPE_A, false)])).is_empty());
    }

    #[test]
    fn at_its_stop_the_responder_takes_its_records_back() {
        let mut r = running();
        let goodbye = r.stop();
        assert_eq!(goodbye.len(), 2, "on each card");
        assert!(goodbye.iter().all(|s| s.message.response && s.message.answers.iter().all(|r| r.ttl == 0)));
        assert!(goodbye[0].message.answers.iter().any(|r| matches!(r.data, Rdata::Ptr(_))));
        assert_eq!(r.state(), State::Stopped);
        assert!(r.stop().is_empty() && run(&mut r, 4_000, 6_000).is_empty());
        // One that never ran says nothing.
        assert!(responder().stop().is_empty());
    }

    #[test]
    fn the_consoles_are_announced_with_their_port_and_path_and_never_with_the_token() {
        let mut r = running();
        let sent = r.arrived(Time(4_000), 2, asker(5353), &query(vec![(service_type(), TYPE_PTR, false)]));
        assert!(sent.is_empty(), "a shared record waits 20 to 120 ms");
        let sent = run(&mut r, 4_000, 4_200);
        assert_eq!(sent.len(), 1);
        let reply = &sent[0].1.message;
        let instances: Vec<&Rdata> = reply.answers.iter().map(|r| &r.data).collect();
        assert!(instances.contains(&&Rdata::Ptr(instance_name("orrery console").unwrap())) && instances.contains(&&Rdata::Ptr(instance_name("orrery swarm page").unwrap())));
        assert!(reply.additional.iter().any(|r| r.data == Rdata::Srv { priority: 0, weight: 0, port: 3345, target: host() }));
        assert!(reply.additional.iter().any(|r| r.data == Rdata::Txt(vec![b"path=/embraOS".to_vec()])));
        assert!(reply.additional.iter().any(|r| matches!(r.data, Rdata::A(_))), "the target's addresses with it");
        let bytes = wire::write(reply);
        assert!(!String::from_utf8_lossy(&bytes).contains("token"), "no access token");
        // The service types are listed (RFC 6763 9).
        let listed = r.arrived(Time(5_000), 2, asker(40_000), &query(vec![(services(), TYPE_PTR, false)]));
        assert_eq!(listed[0].message.answers[0].data, Rdata::Ptr(service_type()));
    }

    /// An answer names each record once: the host's addresses that both
    /// consoles' records bring along, and a record two questions find.
    #[test]
    fn an_answer_names_each_record_once() {
        let mut r = running();
        r.arrived(Time(4_000), 2, asker(5353), &query(vec![(service_type(), TYPE_PTR, false)]));
        let reply = &run(&mut r, 4_000, 4_200)[0].1.message;
        for record in reply.answers.iter().chain(&reply.additional) {
            assert_eq!(reply.answers.iter().chain(&reply.additional).filter(|other| *other == record).count(), 1, "{record:?} in {reply:?}");
        }
        assert!(reply.additional.iter().any(|r| matches!(r.data, Rdata::A(_))), "the host's address is there, once");
        let both = r.arrived(Time(6_000), 2, asker(40_000), &query(vec![(host(), TYPE_A, false), (host(), TYPE_AAAA, false), (host(), TYPE_ANY, false)]));
        let answers = &both[0].message.answers;
        for record in answers {
            assert_eq!(answers.iter().filter(|other| *other == record).count(), 1, "{record:?} in {answers:?}");
        }
    }

    #[test]
    fn no_record_is_multicast_twice_within_a_second() {
        let mut r = running();
        let first = r.arrived(Time(10_000), 2, asker(5353), &query(vec![(host(), TYPE_A, false)]));
        assert_eq!(first.len(), 1);
        assert!(r.arrived(Time(10_500), 2, asker(5353), &query(vec![(host(), TYPE_A, false)])).is_empty(), "within the second");
        assert_eq!(r.arrived(Time(11_000), 2, asker(5353), &query(vec![(host(), TYPE_A, false)])).len(), 1);
        // On another card, its own second.
        assert_eq!(r.arrived(Time(11_000), 3, asker(5353), &query(vec![(host(), TYPE_AAAA, false)])).len(), 1);
        // Unicast is not held to it.
        assert_eq!(r.arrived(Time(11_100), 2, asker(40_000), &query(vec![(host(), TYPE_A, false)])).len(), 1);
    }

    /// A card whose addresses changed is probed on again, with the records
    /// as they are now, and then announced to twice; the same cards again
    /// change nothing.
    #[test]
    fn a_card_that_changed_is_probed_again_and_then_announced_to() {
        let mut r = running();
        let mut changed = cards();
        changed[1].v4.push(Ipv4Addr::new(192, 0, 2, 18));
        r.set_cards(Time(5_000), changed);
        let sent = run(&mut r, 5_000, 8_000);
        let on_three: Vec<&(u64, Send)> = sent.iter().filter(|(_, s)| s.card == 3).collect();
        let probes: Vec<&&(u64, Send)> = on_three.iter().filter(|(_, s)| !s.message.response).collect();
        assert_eq!(probes.len(), PROBES as usize);
        assert!(probes[0].1.message.authority.iter().any(|r| r.data == Rdata::A(Ipv4Addr::new(192, 0, 2, 18))), "the records it proposes now");
        let announced: Vec<&&(u64, Send)> = on_three.iter().filter(|(_, s)| s.message.response).collect();
        assert_eq!(announced.len(), ANNOUNCEMENTS as usize);
        assert!(announced[0].0 >= probes[2].0 + PROBE_EVERY_MS, "after the third probe went unanswered");
        assert!(announced[0].1.message.answers.iter().any(|r| r.data == Rdata::A(Ipv4Addr::new(192, 0, 2, 18))));
        // The same cards again: nothing.
        let mut r = running();
        r.set_cards(Time(5_000), cards());
        assert_eq!(r.state(), State::Running);
        assert!(run(&mut r, 5_000, 7_000).is_empty());
        // A card that left: nothing either.
        let mut r = running();
        r.set_cards(Time(5_000), cards()[..1].to_vec());
        assert_eq!(r.state(), State::Running);
        assert!(run(&mut r, 5_000, 7_000).is_empty());
    }

    /// A card that comes after the responder started never heard this
    /// machine ask for its names: the responder goes back to its start,
    /// asks three times on every card and announces when nobody answered
    /// (RFC 6762, 8: at a change of a link the two startup steps are taken
    /// again). An announcement carries the flush bit: sent unasked on a
    /// link where another machine holds the name, it put that machine's
    /// records out of its neighbours' caches. A responder that started
    /// before the machine had a card had asked nobody at all.
    #[test]
    fn a_card_that_comes_later_is_probed_before_anything_is_announced_on_it() {
        // Started with no card: it runs, and nothing was sent.
        let mut r = Responder::new(host(), consoles(), Vec::new(), Time(0), 0x5eed);
        assert!(run(&mut r, 0, 3_000).is_empty());
        assert_eq!(r.state(), State::Running);
        r.set_cards(Time(5_000), cards());
        assert_eq!(r.state(), State::Probing, "back at its start");
        assert!(r.arrived(Time(5_000), 2, asker(5353), &query(vec![(host(), TYPE_A, false)])).is_empty(), "asked meanwhile: not answered yet");
        let sent = run(&mut r, 5_000, 8_000);
        for card in [2, 3] {
            let on: Vec<&(u64, Send)> = sent.iter().filter(|(_, s)| s.card == card).collect();
            let probes: Vec<u64> = on.iter().filter(|(_, s)| !s.message.response).map(|(at, _)| *at).collect();
            assert_eq!(probes.len(), PROBES as usize, "card {card}: {probes:?}");
            assert!(probes[0] <= 5_000 + PROBE_EVERY_MS && probes.windows(2).all(|pair| pair[1] - pair[0] == PROBE_EVERY_MS), "card {card}: {probes:?}");
            let announced: Vec<u64> = on.iter().filter(|(_, s)| s.message.response).map(|(at, _)| *at).collect();
            assert_eq!(announced.len(), ANNOUNCEMENTS as usize, "card {card}: {announced:?}");
            assert!(announced[0] >= probes[2] + PROBE_EVERY_MS, "card {card}: nothing is announced before the third probe went unanswered");
        }
        assert_eq!(r.state(), State::Running);
        assert_eq!(r.arrived(Time(9_000), 2, asker(5353), &query(vec![(host(), TYPE_A, false)])).len(), 1, "and answered for from then on");

        // Another machine holds the name on the card that came: it answers
        // the probe, and nothing was announced there.
        let mut r = running();
        let mut more = cards();
        more.push(Card { index: 4, v4: vec![Ipv4Addr::new(192, 0, 2, 33)], v6: vec![] });
        r.set_cards(Time(5_000), more);
        let mut sent = run(&mut r, 5_000, 5_300);
        let theirs = Message { response: true, answers: vec![Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(Ipv4Addr::new(192, 0, 2, 99)) }], ..Message::default() };
        r.arrived(Time(5_310), 4, asker(5353), &wire::write(&theirs));
        assert_eq!(r.state(), State::Conflict);
        sent.extend(run(&mut r, 5_310, 9_000));
        assert!(sent.iter().any(|(_, s)| s.card == 4 && !s.message.response), "it asked on the card that came");
        assert!(!sent.iter().any(|(_, s)| s.card == 4 && s.message.response), "and announced nothing there");
    }

    /// A responder that met a conflict, or was stopped, stays so when a
    /// card comes: the name is another machine's until the operator names
    /// this one, and nothing is asked or announced meanwhile.
    #[test]
    fn a_card_that_comes_starts_nothing_after_a_conflict_or_a_stop() {
        let theirs = Message { response: true, answers: vec![Record { name: host(), class: CLASS_IN, flush: true, ttl: HOST_TTL, data: Rdata::A(Ipv4Addr::new(192, 0, 2, 99)) }], ..Message::default() };
        let mut more = cards();
        more.push(Card { index: 4, v4: vec![Ipv4Addr::new(192, 0, 2, 33)], v6: vec![] });
        let mut r = running();
        r.arrived(Time(4_000), 2, asker(5353), &wire::write(&theirs));
        assert_eq!(r.state(), State::Conflict);
        r.set_cards(Time(5_000), more.clone());
        assert_eq!(r.state(), State::Conflict);
        assert!(run(&mut r, 5_000, 8_000).is_empty());
        let mut r = running();
        r.stop();
        assert_eq!(r.state(), State::Stopped);
        r.set_cards(Time(5_000), more);
        assert_eq!(r.state(), State::Stopped);
        assert!(run(&mut r, 5_000, 8_000).is_empty());
    }

    /// A card that comes while the name is being probed hears three probes
    /// of its own before the name is announced on it.
    #[test]
    fn a_card_that_comes_while_the_name_is_probed_hears_three_probes_too() {
        let mut r = Responder::new(host(), consoles(), cards()[..1].to_vec(), Time(0), 0x5eed);
        let mut sent = run(&mut r, 0, 400);
        assert!(sent.iter().any(|(_, s)| s.card == 2 && !s.message.response), "the first card was asked on");
        r.set_cards(Time(410), cards());
        sent.extend(run(&mut r, 410, 4_000));
        let on_three: Vec<&(u64, Send)> = sent.iter().filter(|(_, s)| s.card == 3).collect();
        let probes: Vec<u64> = on_three.iter().filter(|(_, s)| !s.message.response).map(|(at, _)| *at).collect();
        assert_eq!(probes.len(), PROBES as usize, "{probes:?}");
        let announced: Vec<u64> = on_three.iter().filter(|(_, s)| s.message.response).map(|(at, _)| *at).collect();
        assert!(!announced.is_empty() && announced[0] >= probes[2] + PROBE_EVERY_MS, "{probes:?} {announced:?}");
        assert_eq!(r.state(), State::Running);
    }
}
