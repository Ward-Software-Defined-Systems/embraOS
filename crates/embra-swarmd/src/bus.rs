//! The bus: one multicast group a family, on every card that can carry it.
//! On IPv4, a card that has a link and an address; on IPv6, a card that
//! has a link and a link-local address, which the kernel gives every card
//! with a link: two machines on one cable find each other with no address
//! given.
//!
//! One socket a card and a family, for receiving and for sending: bound to
//! the card by its index (never its name), told to take the group only
//! where it joined it, with a hop limit of 1 so that nothing leaves the
//! link, and bound to the group's own address (on IPv6 with the card's
//! scope) so that no unicast and no other group arrives. Neither needs
//! root.
//!
//! The cards are looked at every few seconds: a card that came gets a
//! socket, one that went loses it. Every minute each membership is left
//! and joined again. The kernel says that it is a member only when a
//! card's membership goes from none to one (IGMP and MLD alike), and a
//! switch that snoops memberships with nobody on the network asking for
//! them forgets one after a few minutes: the leave has to come first for
//! the join to be said.
//!
//! The bus is the fast path and never the only one: a network that drops
//! multicast between its stations (many wireless access points do) leaves
//! the links, which carry everything.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use embra_boot::net::{self, LinkLocal};
use embra_boot::net_lease::{self, Lease};
use embra_swarm::proto::Endpoint;
use embra_swarm::wire::DATAGRAM_MAX;
use socket2::{Domain, InterfaceIndexOrAddress, Protocol, SockRef, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use crate::config::BusCards;

/// How often the cards are looked at, and how often a membership is left
/// and joined again.
pub const LOOK_EVERY_MS: u64 = 5_000;
pub const REJOIN_EVERY_MS: u64 = 60_000;

// A switch that snoops memberships forgets a member after 260 s (IGMP:
// RFC 3376, 8.4; MLD: RFC 3810, 9.4): the membership is said again in well
// under half of that.
const _: () = assert!(REJOIN_EVERY_MS * 2 < 260_000 && LOOK_EVERY_MS < REJOIN_EVERY_MS);

/// The bus's two families: a card is on each by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Family::V4 => "IPv4",
            Family::V6 => "IPv6",
        }
    }
}

/// A card the bus can be on, on one family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub name: String,
    pub index: u32,
    pub family: Family,
}

/// The groups the bus speaks on, one a family, its port, and the hop limit
/// of what it sends: 1, so that nothing leaves the link. mDNS's sockets are
/// the bus's with mDNS's groups and port and its hop limit, 255 (RFC 6762
/// 11).
#[derive(Clone, Copy, Debug)]
pub struct Groups {
    pub v4: Ipv4Addr,
    pub v6: Ipv6Addr,
    pub port: u16,
    pub hops: u32,
}

/// What is to be done to the bus's sockets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A card that came on a family: open a socket on it and join the group.
    Open(Card),
    /// A card that went from a family, by its index: its socket is dropped.
    Close(u32, Family),
    /// Leave the group on this card and family and join it again.
    Rejoin(u32, Family),
}

/// Which cards the bus is on, on which family, and when each was last
/// joined.
#[derive(Default)]
pub struct Plan {
    joined: BTreeMap<(u32, Family), u64>,
}

impl Plan {
    /// What is to be done now, with these cards there.
    pub fn step(&mut self, now_ms: u64, cards: &[Card]) -> Vec<Step> {
        let mut steps = Vec::new();
        let gone: Vec<(u32, Family)> = self.joined.keys().copied().filter(|key| cards.iter().all(|card| (card.index, card.family) != *key)).collect();
        for (index, family) in gone {
            self.joined.remove(&(index, family));
            steps.push(Step::Close(index, family));
        }
        for card in cards {
            match self.joined.get_mut(&(card.index, card.family)) {
                None => {
                    self.joined.insert((card.index, card.family), now_ms);
                    steps.push(Step::Open(card.clone()));
                }
                Some(at) if now_ms.saturating_sub(*at) >= REJOIN_EVERY_MS => {
                    *at = now_ms;
                    steps.push(Step::Rejoin(card.index, card.family));
                }
                Some(_) => {}
            }
        }
        steps
    }

    /// A card whose socket could not be opened is tried again at the next
    /// look.
    pub fn failed(&mut self, index: u32, family: Family) {
        self.joined.remove(&(index, family));
    }
}

/// The cards the bus is on, as the flag says: the machine's own, the ones
/// named, or none.
pub fn cards(which: &BusCards) -> Vec<Card> {
    match which {
        BusCards::Off => Vec::new(),
        _ => cards_in(which, Path::new(net::SYS_CLASS_NET), &net_lease::read(), &net::link_locals(Path::new(net::PROC_NET_IF_INET6))),
    }
}

/// The cards the bus is on, from the interfaces under `sys`, the lease
/// records embrad's network keeps and the link-local addresses that are
/// ready. The machine's own: on IPv4 a card that has a link and an
/// address, on IPv6 a card that has a link and a ready link-local address.
/// Cards named: each on IPv4, and on IPv6 with a ready link-local address.
pub(crate) fn cards_in(which: &BusCards, sys: &Path, leases: &[Lease], link_locals: &[LinkLocal]) -> Vec<Card> {
    let ready = |index: u32| link_locals.iter().any(|address| address.index == index);
    let mut cards = Vec::new();
    let mut add = |name: &str, index: u32, family: Family| cards.push(Card { name: name.to_string(), index, family });
    match which {
        BusCards::Off => {}
        BusCards::Named(names) => {
            for name in names {
                let Some(index) = std::fs::read_to_string(sys.join(name).join("ifindex")).ok().and_then(|text| text.trim().parse().ok()) else { continue };
                add(name, index, Family::V4);
                if ready(index) {
                    add(name, index, Family::V6);
                }
            }
        }
        BusCards::Leased => {
            for card in net::cards(sys).into_iter().filter(|card| net::carrier(sys, &card.name) == Some(true)) {
                if leases.iter().any(|lease| lease.interface == card.name && !lease.ip.is_empty()) {
                    add(&card.name, card.index, Family::V4);
                }
                if ready(card.index) {
                    add(&card.name, card.index, Family::V6);
                }
            }
        }
    }
    cards
}

/// A socket for the bus on one card, on IPv4.
fn open_v4(card: &Card, group: Ipv4Addr, port: u16, hops: u32) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Every card's socket binds the same address.
    socket.set_reuse_address(true)?;
    socket.bind_device_by_index_v4(NonZeroU32::new(card.index))?;
    // The group arrives on the card this socket joined it on, and on no other.
    socket.set_multicast_all_v4(false)?;
    hop_limits(&socket, Family::V4, hops)?;
    // Its own datagrams are dropped by their header; two services on one machine hear each other.
    socket.set_multicast_loop_v4(true)?;
    socket.bind(&SocketAddr::from((group, port)).into())?;
    socket.join_multicast_v4_n(&group, &InterfaceIndexOrAddress::Index(card.index))?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

/// A socket for the bus on one card, on IPv6: the same, for the IPv6
/// group, which is bound and sent to with the card's scope (a group of
/// link scope is one a link).
fn open_v6(card: &Card, group: Ipv6Addr, port: u16, hops: u32) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    // IPv6 alone: the IPv4 group has its own socket.
    socket.set_only_v6(true)?;
    socket.set_reuse_address(true)?;
    socket.bind_device_by_index_v6(NonZeroU32::new(card.index))?;
    socket.set_multicast_all_v6(false)?;
    hop_limits(&socket, Family::V6, hops)?;
    socket.set_multicast_loop_v6(true)?;
    socket.set_multicast_if_v6(card.index)?;
    socket.bind(&SocketAddr::V6(SocketAddrV6::new(group, port, 0, card.index)).into())?;
    socket.join_multicast_v6(&group, card.index)?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

/// The hop limit of what a socket sends, to its group and by unicast alike:
/// mDNS answers some questions by unicast, with 255 as RFC 6762 11 has
/// every response; the bus sends to its group alone.
fn hop_limits(socket: &Socket, family: Family, hops: u32) -> io::Result<()> {
    match family {
        Family::V4 => {
            socket.set_multicast_ttl_v4(hops)?;
            socket.set_ttl_v4(hops)
        }
        Family::V6 => {
            socket.set_multicast_hops_v6(hops)?;
            socket.set_unicast_hops_v6(hops)
        }
    }
}

pub(crate) fn open(card: &Card, groups: Groups) -> io::Result<UdpSocket> {
    match card.family {
        Family::V4 => open_v4(card, groups.v4, groups.port, groups.hops),
        Family::V6 => open_v6(card, groups.v6, groups.port, groups.hops),
    }
}

pub(crate) fn rejoin(socket: &UdpSocket, index: u32, family: Family, groups: Groups) -> io::Result<()> {
    let socket = SockRef::from(socket);
    // The leave first: a second join only raises a count, and nothing is said.
    match family {
        Family::V4 => {
            let on = InterfaceIndexOrAddress::Index(index);
            let _ = socket.leave_multicast_v4_n(&groups.v4, &on);
            socket.join_multicast_v4_n(&groups.v4, &on)
        }
        Family::V6 => {
            let _ = socket.leave_multicast_v6(&groups.v6, index);
            socket.join_multicast_v6(&groups.v6, index)
        }
    }
}

/// Where a datagram for the bus goes from a card's socket.
pub(crate) fn group_of(index: u32, family: Family, groups: Groups) -> SocketAddr {
    match family {
        Family::V4 => SocketAddr::from((groups.v4, groups.port)),
        Family::V6 => SocketAddr::V6(SocketAddrV6::new(groups.v6, groups.port, 0, index)),
    }
}

fn endpoint_of(from: SocketAddr) -> Endpoint {
    let (ip, scope) = match from.ip() {
        IpAddr::V4(ip) => (ip.octets().to_vec(), 0),
        IpAddr::V6(ip) => (ip.octets().to_vec(), if let SocketAddr::V6(v6) = from { v6.scope_id() } else { 0 }),
    };
    Endpoint { ip, scope, port: u32::from(from.port()) }
}

/// One socket's receiving end: every datagram that is no larger than the
/// bus carries, with where it came from.
async fn receive(socket: Arc<UdpSocket>, heard: mpsc::Sender<(Endpoint, Vec<u8>)>) {
    let mut buffer = vec![0u8; DATAGRAM_MAX + 1];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((len, from)) if len <= DATAGRAM_MAX => {
                // A driver that is behind loses datagrams, as a network does.
                let _ = heard.try_send((endpoint_of(from), buffer[..len].to_vec()));
            }
            Ok(_) => {}
            // The card went: the socket is dropped with it at the next look.
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// Runs the bus: follows the cards, sends what it is handed on every card
/// and family and hands on what arrives. `on_v6` is told the cards it is
/// on over IPv6, by index: the links call a link-local place on them.
pub async fn run(which: BusCards, groups: Groups, mut send: mpsc::Receiver<Vec<u8>>, heard: mpsc::Sender<(Endpoint, Vec<u8>)>, on_v6: watch::Sender<Vec<u32>>) {
    let mut plan = Plan::default();
    let mut sockets: BTreeMap<(u32, Family), (Arc<UdpSocket>, tokio::task::JoinHandle<()>)> = BTreeMap::new();
    let started = tokio::time::Instant::now();
    let mut look = tokio::time::interval(Duration::from_millis(LOOK_EVERY_MS));
    loop {
        tokio::select! {
            _ = look.tick() => {
                // The cards are files under /sys and the lease records: read off the runtime's threads.
                let which = which.clone();
                let there = tokio::task::spawn_blocking(move || cards(&which)).await.unwrap_or_default();
                for step in plan.step(started.elapsed().as_millis() as u64, &there) {
                    match step {
                        Step::Open(card) => match open(&card, groups) {
                            Ok(socket) => {
                                tracing::info!(card = %card.name, family = card.family.as_str(), "the bus is on this card");
                                let socket = Arc::new(socket);
                                let task = tokio::spawn(receive(socket.clone(), heard.clone()));
                                sockets.insert((card.index, card.family), (socket, task));
                            }
                            Err(e) => {
                                tracing::warn!(card = %card.name, family = card.family.as_str(), error = %e, "no socket for the bus on this card; tried again at the next look");
                                plan.failed(card.index, card.family);
                            }
                        },
                        Step::Close(index, family) => {
                            if let Some((_, task)) = sockets.remove(&(index, family)) {
                                task.abort();
                            }
                        }
                        Step::Rejoin(index, family) => {
                            if let Some((socket, _)) = sockets.get(&(index, family))
                                && let Err(e) = rejoin(socket, index, family, groups)
                            {
                                tracing::warn!(family = family.as_str(), error = %e, "the bus's group could not be joined again on a card");
                            }
                        }
                    }
                }
                let v6: Vec<u32> = sockets.keys().filter(|(_, family)| *family == Family::V6).map(|(index, _)| *index).collect();
                on_v6.send_if_modified(|held| {
                    let changed = *held != v6;
                    if changed {
                        held.clone_from(&v6);
                    }
                    changed
                });
            }
            datagram = send.recv() => {
                let Some(datagram) = datagram else { break };
                for ((index, family), (socket, _)) in &sockets {
                    // A card that cannot send now does not hold the others up.
                    let _ = socket.try_send_to(&datagram, group_of(*index, *family, groups));
                }
            }
        }
    }
    for (_, (_, task)) in sockets {
        task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A socket's hop limit holds for unicast as well as for its group,
    /// on both families: mDNS's unicast answers leave with 255.
    #[test]
    fn the_hop_limit_holds_for_what_is_sent_by_unicast_too() {
        let v4 = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        hop_limits(&v4, Family::V4, 255).unwrap();
        assert_eq!((v4.multicast_ttl_v4().unwrap(), v4.ttl_v4().unwrap()), (255, 255));
        let v6 = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        hop_limits(&v6, Family::V6, 255).unwrap();
        assert_eq!((v6.multicast_hops_v6().unwrap(), v6.unicast_hops_v6().unwrap()), (255, 255));
        let bus = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        hop_limits(&bus, Family::V4, 1).unwrap();
        assert_eq!(bus.multicast_ttl_v4().unwrap(), 1, "the bus leaves no link");
    }

    fn card(name: &str, index: u32) -> Card {
        Card { name: name.to_string(), index, family: Family::V4 }
    }

    fn card_v6(name: &str, index: u32) -> Card {
        Card { name: name.to_string(), index, family: Family::V6 }
    }

    /// The bus is on every card that is there: a card that came is opened,
    /// one that went is closed, and a card that stays is left alone
    /// between its minutes. A card is its index: one that comes back under
    /// its name with another index is another card.
    #[test]
    fn the_bus_is_on_every_card_that_has_an_address_and_follows_the_cards_that_come_and_go() {
        let mut plan = Plan::default();
        assert_eq!(plan.step(0, &[]), []);
        assert_eq!(plan.step(0, &[card("eth0", 2), card("wlan0", 3)]), [Step::Open(card("eth0", 2)), Step::Open(card("wlan0", 3))]);
        assert_eq!(plan.step(LOOK_EVERY_MS, &[card("eth0", 2), card("wlan0", 3)]), [], "nothing changed");
        assert_eq!(plan.step(2 * LOOK_EVERY_MS, &[card("eth0", 2)]), [Step::Close(3, Family::V4)], "the wireless card lost its address");
        assert_eq!(plan.step(3 * LOOK_EVERY_MS, &[card("eth0", 2), card("wlan0", 7)]), [Step::Open(card("wlan0", 7))], "back, as another card");
        assert_eq!(plan.step(4 * LOOK_EVERY_MS, &[]), [Step::Close(2, Family::V4), Step::Close(7, Family::V4)]);

        // A socket that could not be opened is tried again at the next look.
        assert_eq!(plan.step(5 * LOOK_EVERY_MS, &[card("eth0", 2)]), [Step::Open(card("eth0", 2))]);
        plan.failed(2, Family::V4);
        assert_eq!(plan.step(6 * LOOK_EVERY_MS, &[card("eth0", 2)]), [Step::Open(card("eth0", 2))]);
    }

    /// Every minute a card's membership is left and joined again, each
    /// card by the time it was last joined.
    #[test]
    fn the_membership_is_left_and_joined_again_every_minute() {
        let mut plan = Plan::default();
        plan.step(0, &[card("eth0", 2)]);
        plan.step(20_000, &[card("eth0", 2), card("eth1", 4)]);
        let both = [card("eth0", 2), card("eth1", 4)];
        assert_eq!(plan.step(REJOIN_EVERY_MS - 1, &both), []);
        assert_eq!(plan.step(REJOIN_EVERY_MS, &both), [Step::Rejoin(2, Family::V4)]);
        assert_eq!(plan.step(REJOIN_EVERY_MS + LOOK_EVERY_MS, &both), []);
        assert_eq!(plan.step(REJOIN_EVERY_MS + 20_000, &both), [Step::Rejoin(4, Family::V4)]);
        assert_eq!(plan.step(2 * REJOIN_EVERY_MS, &both), [Step::Rejoin(2, Family::V4)]);
    }

    /// A card with a lease is on both families, each a socket of its own:
    /// the IPv6 one opened when its link-local address became ready, each
    /// joined again by its own minute, and each closed alone.
    #[test]
    fn a_card_with_a_lease_is_on_the_bus_over_both_families_each_joined_again_by_its_own_minute() {
        let mut plan = Plan::default();
        assert_eq!(plan.step(0, &[card("eth0", 2)]), [Step::Open(card("eth0", 2))]);
        let both = [card("eth0", 2), card_v6("eth0", 2)];
        assert_eq!(plan.step(LOOK_EVERY_MS, &both), [Step::Open(card_v6("eth0", 2))], "its link-local address is ready now");
        assert_eq!(plan.step(REJOIN_EVERY_MS, &both), [Step::Rejoin(2, Family::V4)]);
        assert_eq!(plan.step(REJOIN_EVERY_MS + LOOK_EVERY_MS, &both), [Step::Rejoin(2, Family::V6)]);
        assert_eq!(plan.step(REJOIN_EVERY_MS + 2 * LOOK_EVERY_MS, &[card_v6("eth0", 2)]), [Step::Close(2, Family::V4)], "its lease ended: IPv6 goes on");
        plan.failed(2, Family::V6);
        assert_eq!(plan.step(REJOIN_EVERY_MS + 3 * LOOK_EVERY_MS, &[card_v6("eth0", 2)]), [Step::Open(card_v6("eth0", 2))]);
        // Each family's datagrams go to its own group, IPv6's with the card.
        let groups = Groups { v4: embra_boot::swarm::BUS_GROUP_V4, v6: embra_boot::swarm::BUS_GROUP_V6, port: 3346, hops: 1 };
        assert_eq!(group_of(2, Family::V4, groups).to_string(), "239.255.33.46:3346");
        assert_eq!(group_of(2, Family::V6, groups).to_string(), "[ff12::8000:3346%2]:3346");
    }

    /// A tree of interfaces as sysfs shows them: each with a device behind
    /// it, its index and its link.
    fn interfaces(tag: &str, cards: &[(&str, u32, bool, bool)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("embra-swarmd-bus-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (name, index, link, wireless) in cards {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("device")).unwrap();
            std::fs::write(dir.join("type"), "1\n").unwrap();
            std::fs::write(dir.join("ifindex"), format!("{index}\n")).unwrap();
            std::fs::write(dir.join("operstate"), if *link { "up\n" } else { "down\n" }).unwrap();
            if *wireless {
                std::fs::create_dir_all(dir.join("wireless")).unwrap();
            }
        }
        root
    }

    fn lease(card: &str) -> Lease {
        Lease {
            interface: card.to_string(),
            ip: "192.0.2.10".to_string(),
            prefix: "24".to_string(),
            router: None,
            dns: Vec::new(),
            hostname: None,
            domain: None,
            ntp: Vec::new(),
            metric: 100,
            source: net_lease::Source::Dhcp,
        }
    }

    fn link_local(card: &str, index: u32) -> LinkLocal {
        LinkLocal { card: card.to_string(), index, address: Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5300 + index as u16) }
    }

    /// A card with a cable and no address from DHCP is on the bus over
    /// IPv6 once its link-local address is ready; a card with a lease is
    /// on both; a card without a link is on neither, whatever it holds.
    #[test]
    fn a_card_with_a_cable_and_no_lease_is_on_the_bus_over_ipv6_alone() {
        let sys = interfaces("cable", &[("eth0", 2, true, false), ("eth1", 3, true, false), ("eth2", 4, true, false), ("eth3", 5, false, false), ("wlan0", 6, true, true)]);
        let leases = [lease("eth0"), lease("eth3")];
        let ready = [link_local("eth0", 2), link_local("eth1", 3), link_local("eth3", 5), link_local("wlan0", 6)];
        assert_eq!(
            cards_in(&BusCards::Leased, &sys, &leases, &ready),
            [card("eth0", 2), card_v6("eth0", 2), card_v6("eth1", 3), card_v6("wlan0", 6)],
            "eth2's address is not ready (it is not in the list), eth3 has no link"
        );
        // Cards named: on IPv4 as named, on IPv6 with a ready address.
        let named = BusCards::Named(vec!["eth1".into(), "eth2".into(), "absent".into()]);
        assert_eq!(cards_in(&named, &sys, &[], &ready), [card("eth1", 3), card_v6("eth1", 3), card("eth2", 4)]);
        assert_eq!(cards_in(&BusCards::Off, &sys, &leases, &ready), []);
        std::fs::remove_dir_all(&sys).unwrap();
    }

    /// No card is named for a bus that is off, and a card that is named
    /// and not there is none.
    #[test]
    fn the_cards_are_the_ones_the_flag_says() {
        assert_eq!(cards(&BusCards::Off), []);
        assert_eq!(cards(&BusCards::Named(vec!["no-such-card-here".to_string()])), []);
        let named = cards(&BusCards::Named(vec!["lo".to_string()]));
        assert!(named.len() <= 1 && named.iter().all(|card| card.name == "lo" && card.index > 0 && card.family == Family::V4), "the loopback has no link-local address");
    }

    /// Two sockets on one card hear each other on the group. Run by hand
    /// on a machine with a card that carries multicast: `EMBRA_BUS_CARD`
    /// names it.
    #[tokio::test]
    #[ignore = "needs a card that carries multicast; EMBRA_BUS_CARD names it"]
    async fn two_sockets_on_one_card_hear_each_other_on_the_group() {
        let name = std::env::var("EMBRA_BUS_CARD").expect("EMBRA_BUS_CARD names a card");
        let card = cards(&BusCards::Named(vec![name])).into_iter().find(|card| card.family == Family::V4).expect("the card is there");
        let groups = Groups { v4: Ipv4Addr::new(239, 255, 33, 46), v6: embra_boot::swarm::BUS_GROUP_V6, port: 43_346, hops: 1 };
        let first = open(&card, groups).unwrap();
        let second = open(&card, groups).unwrap();
        rejoin(&second, card.index, card.family, groups).unwrap();
        first.send_to(b"ESW1 from the first", group_of(card.index, card.family, groups)).await.unwrap();
        let mut buffer = [0u8; 64];
        let (len, _) = tokio::time::timeout(Duration::from_secs(5), second.recv_from(&mut buffer)).await.expect("heard within five seconds").unwrap();
        assert_eq!(&buffer[..len], b"ESW1 from the first");
    }

    /// The same on the IPv6 group, bound and sent to with the card's scope:
    /// the card needs a link and a ready link-local address.
    #[tokio::test]
    #[ignore = "needs a card with a link and a link-local address; EMBRA_BUS_CARD names it"]
    async fn two_sockets_on_one_card_hear_each_other_on_the_ipv6_group() {
        let name = std::env::var("EMBRA_BUS_CARD").expect("EMBRA_BUS_CARD names a card");
        let card = cards(&BusCards::Named(vec![name])).into_iter().find(|card| card.family == Family::V6).expect("the card has a ready link-local address");
        let groups = Groups { v4: Ipv4Addr::new(239, 255, 33, 46), v6: embra_boot::swarm::BUS_GROUP_V6, port: 43_346, hops: 1 };
        let first = open(&card, groups).unwrap();
        let second = open(&card, groups).unwrap();
        rejoin(&second, card.index, card.family, groups).unwrap();
        first.send_to(b"ESW1 from the first", group_of(card.index, card.family, groups)).await.unwrap();
        let mut buffer = [0u8; 64];
        let (len, from) = tokio::time::timeout(Duration::from_secs(5), second.recv_from(&mut buffer)).await.expect("heard within five seconds").unwrap();
        assert_eq!(&buffer[..len], b"ESW1 from the first");
        assert!(matches!(from, SocketAddr::V6(v6) if v6.ip().is_unicast_link_local() && v6.scope_id() == card.index), "from the card's link-local address, with its scope: {from}");
    }
}
