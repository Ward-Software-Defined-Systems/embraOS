//! mDNS's sockets (experimental): one a card and a family, as the bus's are
//! (`bus.rs`, whose plan of the cards and whose sockets these share), on
//! mDNS's groups and port with a hop limit of 255 (RFC 6762 11). The
//! responder (`responder.rs`) decides what is sent; this is its I/O. QEMU's
//! user-network card is not answered on: the name would be announced where
//! no other machine can reach it.
//!
//! The resolver's I/O is here too ([`ask`]): a question for another
//! machine's name on every one of those cards, each from a socket of its
//! own on any port but mDNS's, which joins no group and hears its answers
//! alone.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use embra_boot::net::{self, LinkLocal};
use embra_boot::net_lease::{self, Lease};
use embra_swarm::time::Time;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use super::resolver;
use super::responder::{Card, Console, Responder, Send, State, To};
use super::wire::{self, Name};
use socket2::{Domain, Protocol, Socket, Type};
use crate::bus::{self, Family, Groups, Plan};
use crate::config::{BusCards, Mdns};

/// How often the responder is handed the time: finer than every wait it
/// keeps (a shared answer waits 20 ms at least).
const TICK_MS: u64 = 10;

/// What the responder says of itself, for the service's health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Says {
    pub state: State,
    pub name: String,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Probing => "probing",
            State::Running => "running",
            State::Conflict => "conflict",
            State::Stopped => "stopped",
        }
    }
}

/// The cards mDNS answers on, the bus's own (`bus::cards_in`), and each
/// with its addresses: its lease's IPv4 address and its ready link-local
/// ones. A card QEMU's user network leased is left out.
pub(crate) fn answering_cards(planned: Vec<bus::Card>, leases: &[Lease], link_locals: &[LinkLocal]) -> (Vec<bus::Card>, Vec<Card>) {
    let qemus: Vec<&str> = leases.iter().filter(|lease| lease.ip == net_lease::QEMU_USER_IP).map(|lease| lease.interface.as_str()).collect();
    let planned: Vec<bus::Card> = planned.into_iter().filter(|card| !qemus.contains(&card.name.as_str())).collect();
    let mut cards: Vec<Card> = Vec::new();
    for card in &planned {
        if cards.iter().any(|held| held.index == card.index) {
            continue;
        }
        let v4 = leases.iter().filter(|lease| lease.interface == card.name).filter_map(|lease| lease.ip.parse().ok()).collect();
        let v6 = link_locals.iter().filter(|address| address.index == card.index).map(|address| address.address).collect();
        cards.push(Card { index: card.index, v4, v6 });
    }
    (planned, cards)
}

fn look(which: &BusCards) -> Looked {
    if *which == BusCards::Off {
        return Looked::default();
    }
    let (leases, link_locals) = (net_lease::read(), net::link_locals(Path::new(net::PROC_NET_IF_INET6)));
    let planned = bus::cards_in(which, Path::new(net::SYS_CLASS_NET), &leases, &link_locals);
    let networks = networks_of(&planned, &leases);
    let (planned, cards) = answering_cards(planned, &leases, &link_locals);
    Looked { planned, cards, networks }
}

/// What a look found: the cards to have sockets on, what each answers with,
/// and the IPv4 networks of each.
#[derive(Default)]
struct Looked {
    planned: Vec<bus::Card>,
    cards: Vec<Card>,
    networks: Networks,
}

/// The IPv4 networks of a card, by its index: an address of each with the
/// length of its prefix.
type Networks = BTreeMap<u32, Vec<(Ipv4Addr, u8)>>;

fn networks_of(planned: &[bus::Card], leases: &[Lease]) -> Networks {
    let mut networks = Networks::new();
    for card in planned.iter().filter(|card| card.family == Family::V4) {
        let held = leases.iter().filter(|lease| lease.interface == card.name).filter_map(|lease| Some((lease.ip.parse().ok()?, lease.prefix.parse().ok()?)));
        networks.entry(card.index).or_default().extend(held);
    }
    networks
}

/// Whether a machine at `to` is on the network of the card `card`: at an
/// address of one of its IPv4 networks, or at a link-local one. mDNS is a
/// link's own, and a question's source is written by who sends it: an answer
/// by unicast to anywhere else goes to somebody who asked nothing.
fn on_the_link(networks: &Networks, card: u32, to: IpAddr) -> bool {
    match to.to_canonical() {
        IpAddr::V4(to) => networks.get(&card).into_iter().flatten().any(|(own, prefix)| {
            let mask = u32::MAX.checked_shl(32 - u32::from((*prefix).min(32))).unwrap_or(0);
            u32::from(*own) & mask == u32::from(to) & mask
        }),
        IpAddr::V6(to) => to.is_unicast_link_local(),
    }
}

/// The responder's consoles: `<machine> <word>` each.
fn consoles(mdns: &Mdns) -> Vec<Console> {
    let label = mdns.name.trim_end_matches(".local");
    mdns.consoles.iter().map(|console| Console { instance: format!("{label} {}", console.word), port: console.port, path: console.path.clone() }).collect()
}

type Sockets = BTreeMap<(u32, Family), (Arc<UdpSocket>, tokio::task::JoinHandle<()>)>;

async fn receive(socket: Arc<UdpSocket>, card: u32, heard: mpsc::Sender<(u32, SocketAddr, Vec<u8>)>) {
    let mut buffer = vec![0u8; wire::MESSAGE_MAX + 1];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((len, from)) if len <= wire::MESSAGE_MAX => {
                let _ = heard.try_send((card, from, buffer[..len].to_vec()));
            }
            Ok(_) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

fn send(sockets: &Sockets, networks: &Networks, groups: Groups, sends: Vec<Send>) {
    for out in sends {
        let bytes = wire::write(&out.message);
        match out.to {
            To::Group => {
                for family in [Family::V4, Family::V6] {
                    if let Some((socket, _)) = sockets.get(&(out.card, family)) {
                        let _ = socket.try_send_to(&bytes, bus::group_of(out.card, family, groups));
                    }
                }
            }
            To::Unicast(to) if !on_the_link(networks, out.card, to.ip()) => {}
            To::Unicast(to) => {
                let family = if matches!(to.ip(), IpAddr::V4(_)) { Family::V4 } else { Family::V6 };
                if let Some((socket, _)) = sockets.get(&(out.card, family)) {
                    let _ = socket.try_send_to(&bytes, to);
                }
            }
        }
    }
}

/// Runs the responder on the cards the bus would be on, until `stop` says
/// so: then its records are taken back and it returns. What it says of
/// itself goes to `says`.
pub async fn run(mdns: Mdns, which: BusCards, says: watch::Sender<Option<Says>>, mut stop: watch::Receiver<bool>, random: u64) {
    let Some(host) = Name::dotted(&mdns.name) else { return };
    let groups = Groups { v4: embra_boot::mdns::GROUP_V4, v6: embra_boot::mdns::GROUP_V6, port: mdns.port, hops: 255 };
    let (heard_tx, mut heard) = mpsc::channel(256);
    let mut plan = Plan::default();
    let mut sockets: Sockets = BTreeMap::new();
    let mut networks = Networks::new();
    let mut responder: Option<Responder> = None;
    let started = tokio::time::Instant::now();
    let now = || Time(started.elapsed().as_millis() as u64);
    let mut looks = tokio::time::interval(Duration::from_millis(bus::LOOK_EVERY_MS));
    let mut ticks = tokio::time::interval(Duration::from_millis(TICK_MS));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = looks.tick() => {
                let which = which.clone();
                let Looked { planned, cards, networks: now_on } = tokio::task::spawn_blocking(move || look(&which)).await.unwrap_or_default();
                networks = now_on;
                for step in plan.step(now().0, &planned) {
                    match step {
                        bus::Step::Open(card) => match bus::open(&card, groups) {
                            Ok(socket) => {
                                tracing::info!(card = %card.name, family = card.family.as_str(), "mDNS answers on this card");
                                let socket = Arc::new(socket);
                                let task = tokio::spawn(receive(socket.clone(), card.index, heard_tx.clone()));
                                sockets.insert((card.index, card.family), (socket, task));
                            }
                            Err(e) => {
                                tracing::warn!(card = %card.name, family = card.family.as_str(), error = %e, "no socket for mDNS on this card; tried again at the next look");
                                plan.failed(card.index, card.family);
                            }
                        },
                        bus::Step::Close(index, family) => {
                            if let Some((_, task)) = sockets.remove(&(index, family)) {
                                task.abort();
                            }
                        }
                        bus::Step::Rejoin(index, family) => {
                            if let Some((socket, _)) = sockets.get(&(index, family)) {
                                let _ = bus::rejoin(socket, index, family, groups);
                            }
                        }
                    }
                }
                match &mut responder {
                    Some(responder) => responder.set_cards(now(), cards),
                    None => responder = Some(Responder::new(host.clone(), consoles(&mdns), cards, now(), random)),
                }
            }
            _ = ticks.tick() => {
                if let Some(responder) = &mut responder {
                    send(&sockets, &networks, groups, responder.tick(now()));
                }
            }
            Some((card, from, bytes)) = heard.recv() => {
                if let Some(responder) = &mut responder {
                    send(&sockets, &networks, groups, responder.arrived(now(), card, from, &bytes));
                }
            }
            _ = stop.changed() => {
                if let Some(responder) = &mut responder {
                    send(&sockets, &networks, groups, responder.stop());
                }
                for (_, (_, task)) in std::mem::take(&mut sockets) {
                    task.abort();
                }
                return;
            }
        }
        let said = responder.as_ref().map(|responder| Says { state: responder.state(), name: mdns.name.clone() });
        says.send_if_modified(|held| {
            let changed = *held != said;
            if changed {
                if let Some(said) = &said {
                    tracing::info!(name = %said.name, state = said.state.word(), "mDNS");
                }
                held.clone_from(&said);
            }
            changed
        });
    }
}

/// What one question for a name came to: each address heard for it with
/// the card it was heard on, in the order heard, and the cards it was asked
/// on, as `eth1 over IPv4`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Heard {
    pub addresses: Vec<(IpAddr, u32)>,
    pub asked: Vec<String>,
}

/// Where a name's question goes from each card the bus is on: mDNS's group
/// of the card's family on `port`, an IPv6 group with the card's scope.
pub(crate) fn destinations(planned: &[bus::Card], port: u16) -> Vec<(bus::Card, SocketAddr)> {
    let groups = Groups { v4: embra_boot::mdns::GROUP_V4, v6: embra_boot::mdns::GROUP_V6, port, hops: 255 };
    planned.iter().map(|card| (card.clone(), bus::group_of(card.index, card.family, groups))).collect()
}

/// A socket for one question on one card: bound to the card, on a port the
/// kernel gives, so that a responder answers it by unicast (RFC 6762 5.1);
/// it joins no group.
fn one_shot(card: &bus::Card) -> io::Result<UdpSocket> {
    let socket = match card.family {
        Family::V4 => {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.bind_device_by_index_v4(NonZeroU32::new(card.index))?;
            socket.set_multicast_ttl_v4(255)?;
            socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into())?;
            socket
        }
        Family::V6 => {
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_only_v6(true)?;
            socket.bind_device_by_index_v6(NonZeroU32::new(card.index))?;
            socket.set_multicast_hops_v6(255)?;
            socket.set_multicast_if_v6(card.index)?;
            socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
            socket
        }
    };
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

/// Asks for `name` once on every card the bus would be on (QEMU's
/// user-network card left out) and gathers the answers for `within`: the
/// first IPv4 address heard ends the wait, since nothing heard later is
/// taken before it. This machine's own mDNS may be off.
pub async fn ask(name: &Name, which: &BusCards, port: u16, within: Duration, id: u16) -> Heard {
    let planned = {
        let which = which.clone();
        tokio::task::spawn_blocking(move || look(&which)).await.unwrap_or_default().planned
    };
    let question = wire::write(&resolver::question(name, id));
    let (heard_tx, mut heard_rx) = mpsc::channel::<(u32, Vec<u8>)>(64);
    let mut asked = Vec::new();
    let mut listening = Vec::new();
    for (card, to) in destinations(&planned, port) {
        let socket = match one_shot(&card) {
            Ok(socket) => socket,
            Err(e) => {
                tracing::warn!(card = %card.name, family = card.family.as_str(), error = %e, "no socket to ask for a name on this card");
                continue;
            }
        };
        if let Err(e) = socket.send_to(&question, to).await {
            tracing::warn!(card = %card.name, family = card.family.as_str(), error = %e, "a name could not be asked for on this card");
            continue;
        }
        asked.push(format!("{} over {}", card.name, card.family.as_str()));
        let heard = heard_tx.clone();
        listening.push(tokio::spawn(async move {
            let mut buffer = vec![0u8; wire::MESSAGE_MAX + 1];
            while let Ok((len, _)) = socket.recv_from(&mut buffer).await {
                if len <= wire::MESSAGE_MAX && heard.send((card.index, buffer[..len].to_vec())).await.is_err() {
                    return;
                }
            }
        }));
    }
    drop(heard_tx);
    let mut addresses: Vec<(IpAddr, u32)> = Vec::new();
    let deadline = tokio::time::sleep(within);
    tokio::pin!(deadline);
    while !addresses.iter().any(|(address, _)| address.is_ipv4()) {
        tokio::select! {
            () = &mut deadline => break,
            got = heard_rx.recv() => {
                let Some((card, bytes)) = got else { break };
                let Ok(message) = wire::read(&bytes) else { continue };
                for address in resolver::answers(&message, name, id) {
                    if !addresses.contains(&(address, card)) {
                        addresses.push((address, card));
                    }
                }
            }
        }
    }
    for task in listening {
        task.abort();
    }
    Heard { addresses, asked }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(card: &str, ip: &str) -> Lease {
        net_lease::parse(&format!("interface={card}\nip={ip}\nmask=24\nmetric=100\nsource=dhcp\n")).unwrap()
    }

    /// mDNS answers on the cards the bus is on, each with its own
    /// addresses, and not on the card QEMU's user network leased.
    #[test]
    fn the_cards_mdns_answers_on_are_the_buses_but_qemus_own() {
        let planned = vec![
            bus::Card { name: "eth0".into(), index: 2, family: Family::V4 },
            bus::Card { name: "eth0".into(), index: 2, family: Family::V6 },
            bus::Card { name: "eth1".into(), index: 3, family: Family::V4 },
            bus::Card { name: "eth1".into(), index: 3, family: Family::V6 },
            bus::Card { name: "eth2".into(), index: 4, family: Family::V6 },
        ];
        let leases = [lease("eth0", net_lease::QEMU_USER_IP), lease("eth1", "192.0.2.17")];
        let ll = |index: u32, last: u16| LinkLocal { card: String::new(), index, address: std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5300 + last) };
        let (sockets, cards) = answering_cards(planned, &leases, &[ll(2, 1), ll(3, 2), ll(4, 3)]);
        assert_eq!(sockets.iter().map(|card| (card.index, card.family)).collect::<Vec<_>>(), [(3, Family::V4), (3, Family::V6), (4, Family::V6)], "QEMU's card is left out on both families");
        assert_eq!(cards, [
            Card { index: 3, v4: vec!["192.0.2.17".parse().unwrap()], v6: vec![ll(3, 2).address] },
            Card { index: 4, v4: vec![], v6: vec![ll(4, 3).address] },
        ]);
    }

    /// An answer by unicast goes to the card's own network and nowhere else:
    /// the source of a question is what its sender wrote.
    #[test]
    fn an_answer_by_unicast_goes_to_the_cards_own_network_alone() {
        let planned = [bus::Card { name: "eth1".into(), index: 3, family: Family::V4 }, bus::Card { name: "eth1".into(), index: 3, family: Family::V6 }];
        let networks = networks_of(&planned, &[lease("eth1", "192.0.2.17"), lease("eth2", "198.51.100.7")]);
        assert_eq!(networks, BTreeMap::from([(3, vec![("192.0.2.17".parse().unwrap(), 24)])]));
        let near = |to: &str| on_the_link(&networks, 3, to.parse().unwrap());
        assert!(near("192.0.2.200") && near("::ffff:192.0.2.200") && near("fe80::200:5eff:fe00:5301"));
        assert!(!near("192.0.3.1") && !near("198.51.100.7") && !near("2001:db8::1"));
        assert!(!on_the_link(&networks, 4, "192.0.2.200".parse().unwrap()), "a card with no network of its own");
        assert!(on_the_link(&BTreeMap::from([(3, vec![("192.0.2.17".parse().unwrap(), 32)])]), 3, "192.0.2.17".parse().unwrap()));
    }

    /// A name's question goes once to each card and family the bus is on:
    /// mDNS's IPv4 group, and its IPv6 group with the card's scope.
    #[test]
    fn a_names_question_goes_once_to_each_card_and_family() {
        let planned = vec![
            bus::Card { name: "eth1".into(), index: 3, family: Family::V4 },
            bus::Card { name: "eth1".into(), index: 3, family: Family::V6 },
            bus::Card { name: "eth2".into(), index: 4, family: Family::V6 },
        ];
        let to: Vec<(String, SocketAddr)> = destinations(&planned, 5353).into_iter().map(|(card, to)| (card.name, to)).collect();
        assert_eq!(
            to,
            [
                ("eth1".to_string(), "224.0.0.251:5353".parse().unwrap()),
                ("eth1".to_string(), "[ff02::fb%3]:5353".parse().unwrap()),
                ("eth2".to_string(), "[ff02::fb%4]:5353".parse().unwrap()),
            ]
        );
    }

    /// A question for a name on a machine that is not on a network is
    /// asked nowhere and hears nothing.
    #[tokio::test]
    async fn a_name_is_asked_on_no_card_when_the_bus_is_on_none() {
        let heard = ask(&Name::dotted("orrery.local").unwrap(), &BusCards::Off, 5353, Duration::from_secs(5), 7).await;
        assert_eq!(heard, Heard::default());
    }

    /// Two responders on one card hear each other's probe. Run by hand on a
    /// machine with a card that carries multicast: `EMBRA_BUS_CARD` names
    /// it.
    #[tokio::test]
    #[ignore = "needs a card that carries multicast; EMBRA_BUS_CARD names it"]
    async fn two_responders_on_one_card_see_each_others_probe() {
        let name = std::env::var("EMBRA_BUS_CARD").expect("EMBRA_BUS_CARD names a card");
        let card = bus::cards(&BusCards::Named(vec![name])).into_iter().find(|card| card.family == Family::V4).expect("the card is there");
        let groups = Groups { v4: embra_boot::mdns::GROUP_V4, v6: embra_boot::mdns::GROUP_V6, port: 15_353, hops: 255 };
        let first = bus::open(&card, groups).unwrap();
        let second = bus::open(&card, groups).unwrap();
        let mut responder = Responder::new(Name::dotted("orrery.local").unwrap(), Vec::new(), vec![Card { index: card.index, v4: vec!["192.0.2.17".parse().unwrap()], v6: vec![] }], Time(0), 1);
        let probe = (0..300).step_by(10).flat_map(|at| responder.tick(Time(at))).next().expect("a probe within the quarter second");
        first.send_to(&wire::write(&probe.message), bus::group_of(card.index, Family::V4, groups)).await.unwrap();
        let mut buffer = [0u8; 1500];
        let (len, _) = tokio::time::timeout(Duration::from_secs(5), second.recv_from(&mut buffer)).await.expect("heard within five seconds").unwrap();
        assert_eq!(wire::read(&buffer[..len]).unwrap().questions[0].name, Name::dotted("orrery.local").unwrap());
    }

    /// A responder on a card answers a name's question asked on the same
    /// card. Run by hand on a machine with a card that carries multicast:
    /// `EMBRA_BUS_CARD` names it. The responder answers with the addresses
    /// embraOS records for a card (`answering_cards`): its lease's IPv4
    /// address (`net_lease::NET_DIR`) and its ready link-local ones. A host
    /// that is not embraOS has no lease, and the answer is the card's
    /// link-local address alone.
    #[tokio::test]
    #[ignore = "needs a card that carries multicast; EMBRA_BUS_CARD names it"]
    async fn a_responder_answers_a_names_question_on_its_card() {
        let name = std::env::var("EMBRA_BUS_CARD").expect("EMBRA_BUS_CARD names a card");
        let which = BusCards::Named(vec![name]);
        let card = bus::cards(&which).into_iter().find(|card| card.family == Family::V4).expect("the card is there");
        let leased = net_lease::read().iter().any(|lease| lease.interface == card.name);
        let (says, _) = watch::channel(None);
        let (_stop, stopped) = watch::channel(false);
        let mdns = Mdns { name: "orrery.local".into(), port: 15_353, consoles: Vec::new() };
        tokio::spawn(run(mdns, which.clone(), says, stopped, 1));
        tokio::time::sleep(Duration::from_secs(4)).await;
        let heard = ask(&Name::dotted("orrery.local").unwrap(), &which, 15_353, Duration::from_secs(2), 0x4242).await;
        assert_eq!(heard.asked.len(), 2, "asked over both families: {heard:?}");
        assert!(heard.addresses.iter().any(|(address, at)| *at == card.index && address.is_ipv4() == leased), "{heard:?}");
    }
}
