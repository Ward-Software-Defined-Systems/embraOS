//! The bus: one multicast group, on every card that has an address.
//!
//! One socket a card, for receiving and for sending: bound to the card by
//! its index (never its name), told to take the group only where it joined
//! it, with a hop limit of 1 so that nothing leaves the link, and bound to
//! the group's own address so that no unicast and no other group arrives.
//! Neither needs root.
//!
//! The cards are looked at every few seconds: a card that came gets a
//! socket, one that went loses it. Every minute each membership is left
//! and joined again. The kernel says that it is a member only when a
//! card's membership goes from none to one, and a switch that snoops
//! memberships with nobody on the network asking for them forgets one
//! after a few minutes: the leave has to come first for the join to be
//! said.
//!
//! The bus is the fast path and never the only one: a network that drops
//! multicast between its stations (many wireless access points do) leaves
//! the links, which carry everything.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use embra_boot::{net, net_lease};
use embra_swarm::proto::Endpoint;
use embra_swarm::wire::DATAGRAM_MAX;
use socket2::{Domain, InterfaceIndexOrAddress, Protocol, SockRef, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::config::BusCards;

/// How often the cards are looked at, and how often a membership is left
/// and joined again.
pub const LOOK_EVERY_MS: u64 = 5_000;
pub const REJOIN_EVERY_MS: u64 = 60_000;

// A switch that snoops memberships forgets a member after 260 s (RFC 3376,
// 8.4): the membership is said again in well under half of that.
const _: () = assert!(REJOIN_EVERY_MS * 2 < 260_000 && LOOK_EVERY_MS < REJOIN_EVERY_MS);

/// A card the bus can be on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub name: String,
    pub index: u32,
}

/// What is to be done to the bus's sockets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A card that came: open a socket on it and join the group.
    Open(Card),
    /// A card that went, by its index: its socket is dropped.
    Close(u32),
    /// Leave the group on this card and join it again.
    Rejoin(u32),
}

/// Which cards the bus is on, and when each was last joined.
#[derive(Default)]
pub struct Plan {
    joined: BTreeMap<u32, u64>,
}

impl Plan {
    /// What is to be done now, with these cards there.
    pub fn step(&mut self, now_ms: u64, cards: &[Card]) -> Vec<Step> {
        let mut steps = Vec::new();
        let gone: Vec<u32> = self.joined.keys().copied().filter(|index| cards.iter().all(|card| card.index != *index)).collect();
        for index in gone {
            self.joined.remove(&index);
            steps.push(Step::Close(index));
        }
        for card in cards {
            match self.joined.get_mut(&card.index) {
                None => {
                    self.joined.insert(card.index, now_ms);
                    steps.push(Step::Open(card.clone()));
                }
                Some(at) if now_ms.saturating_sub(*at) >= REJOIN_EVERY_MS => {
                    *at = now_ms;
                    steps.push(Step::Rejoin(card.index));
                }
                Some(_) => {}
            }
        }
        steps
    }

    /// A card whose socket could not be opened is tried again at the next
    /// look.
    pub fn failed(&mut self, index: u32) {
        self.joined.remove(&index);
    }
}

/// The cards the bus is on, as the flag says: the machine's own that have
/// an address and a link, the ones named, or none.
pub fn cards(which: &BusCards) -> Vec<Card> {
    let sys = Path::new(net::SYS_CLASS_NET);
    match which {
        BusCards::Off => Vec::new(),
        BusCards::Named(names) => names
            .iter()
            .filter_map(|name| {
                let index = std::fs::read_to_string(sys.join(name).join("ifindex")).ok()?.trim().parse().ok()?;
                Some(Card { name: name.clone(), index })
            })
            .collect(),
        BusCards::Leased => {
            let leases = net_lease::read();
            net::cards(sys)
                .into_iter()
                .filter(|card| leases.iter().any(|lease| lease.interface == card.name && !lease.ip.is_empty()) && net::carrier(sys, &card.name) == Some(true))
                .map(|card| Card { name: card.name, index: card.index })
                .collect()
        }
    }
}

/// A socket for the bus on one card.
fn open(card: &Card, group: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Every card's socket binds the same address.
    socket.set_reuse_address(true)?;
    socket.bind_device_by_index_v4(NonZeroU32::new(card.index))?;
    // The group arrives on the card this socket joined it on, and on no other.
    socket.set_multicast_all_v4(false)?;
    socket.set_multicast_ttl_v4(1)?;
    // Its own datagrams are dropped by their header; two services on one machine hear each other.
    socket.set_multicast_loop_v4(true)?;
    socket.bind(&SocketAddr::from((group, port)).into())?;
    socket.join_multicast_v4_n(&group, &InterfaceIndexOrAddress::Index(card.index))?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

fn rejoin(socket: &UdpSocket, index: u32, group: Ipv4Addr) -> io::Result<()> {
    let socket = SockRef::from(socket);
    let on = InterfaceIndexOrAddress::Index(index);
    // The leave first: a second join only raises a count, and nothing is said.
    let _ = socket.leave_multicast_v4_n(&group, &on);
    socket.join_multicast_v4_n(&group, &on)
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
/// and hands on what arrives.
pub async fn run(which: BusCards, group: Ipv4Addr, port: u16, mut send: mpsc::Receiver<Vec<u8>>, heard: mpsc::Sender<(Endpoint, Vec<u8>)>) {
    let mut plan = Plan::default();
    let mut sockets: BTreeMap<u32, (Arc<UdpSocket>, tokio::task::JoinHandle<()>)> = BTreeMap::new();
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
                        Step::Open(card) => match open(&card, group, port) {
                            Ok(socket) => {
                                tracing::info!(card = %card.name, "the bus is on this card");
                                let socket = Arc::new(socket);
                                let task = tokio::spawn(receive(socket.clone(), heard.clone()));
                                sockets.insert(card.index, (socket, task));
                            }
                            Err(e) => {
                                tracing::warn!(card = %card.name, error = %e, "no socket for the bus on this card; tried again at the next look");
                                plan.failed(card.index);
                            }
                        },
                        Step::Close(index) => {
                            if let Some((_, task)) = sockets.remove(&index) {
                                task.abort();
                            }
                        }
                        Step::Rejoin(index) => {
                            if let Some((socket, _)) = sockets.get(&index)
                                && let Err(e) = rejoin(socket, index, group)
                            {
                                tracing::warn!(error = %e, "the bus's group could not be joined again on a card");
                            }
                        }
                    }
                }
            }
            datagram = send.recv() => {
                let Some(datagram) = datagram else { break };
                for (socket, _) in sockets.values() {
                    // A card that cannot send now does not hold the others up.
                    let _ = socket.try_send_to(&datagram, SocketAddr::from((group, port)));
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

    fn card(name: &str, index: u32) -> Card {
        Card { name: name.to_string(), index }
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
        assert_eq!(plan.step(2 * LOOK_EVERY_MS, &[card("eth0", 2)]), [Step::Close(3)], "the wireless card lost its address");
        assert_eq!(plan.step(3 * LOOK_EVERY_MS, &[card("eth0", 2), card("wlan0", 7)]), [Step::Open(card("wlan0", 7))], "back, as another card");
        assert_eq!(plan.step(4 * LOOK_EVERY_MS, &[]), [Step::Close(2), Step::Close(7)]);

        // A socket that could not be opened is tried again at the next look.
        assert_eq!(plan.step(5 * LOOK_EVERY_MS, &[card("eth0", 2)]), [Step::Open(card("eth0", 2))]);
        plan.failed(2);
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
        assert_eq!(plan.step(REJOIN_EVERY_MS, &both), [Step::Rejoin(2)]);
        assert_eq!(plan.step(REJOIN_EVERY_MS + LOOK_EVERY_MS, &both), []);
        assert_eq!(plan.step(REJOIN_EVERY_MS + 20_000, &both), [Step::Rejoin(4)]);
        assert_eq!(plan.step(2 * REJOIN_EVERY_MS, &both), [Step::Rejoin(2)]);
    }

    /// No card is named for a bus that is off, and a card that is named
    /// and not there is none.
    #[test]
    fn the_cards_are_the_ones_the_flag_says() {
        assert_eq!(cards(&BusCards::Off), []);
        assert_eq!(cards(&BusCards::Named(vec!["no-such-card-here".to_string()])), []);
        let named = cards(&BusCards::Named(vec!["lo".to_string()]));
        assert!(named.len() <= 1 && named.iter().all(|card| card.name == "lo" && card.index > 0));
    }

    /// Two sockets on one card hear each other on the group. Run by hand
    /// on a machine with a card that carries multicast: `EMBRA_BUS_CARD`
    /// names it.
    #[tokio::test]
    #[ignore = "needs a card that carries multicast; EMBRA_BUS_CARD names it"]
    async fn two_sockets_on_one_card_hear_each_other_on_the_group() {
        let name = std::env::var("EMBRA_BUS_CARD").expect("EMBRA_BUS_CARD names a card");
        let card = cards(&BusCards::Named(vec![name])).pop().expect("the card is there");
        let (group, port) = (Ipv4Addr::new(239, 255, 33, 46), 43_346);
        let first = open(&card, group, port).unwrap();
        let second = open(&card, group, port).unwrap();
        rejoin(&second, card.index, group).unwrap();
        first.send_to(b"ESW1 from the first", SocketAddr::from((group, port))).await.unwrap();
        let mut buffer = [0u8; 64];
        let (len, _) = tokio::time::timeout(Duration::from_secs(5), second.recv_from(&mut buffer)).await.expect("heard within five seconds").unwrap();
        assert_eq!(&buffer[..len], b"ESW1 from the first");
    }
}
