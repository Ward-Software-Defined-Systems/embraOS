//! mDNS's sockets (experimental): one a card and a family, as the bus's are
//! (`bus.rs`, whose plan of the cards and whose sockets these share), on
//! mDNS's groups and port with a hop limit of 255 (RFC 6762 11). The
//! responder (`responder.rs`) decides what is sent; this is its I/O. QEMU's
//! user-network card is not answered on: the name would be announced where
//! no other machine can reach it.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use embra_boot::net::{self, LinkLocal};
use embra_boot::net_lease::{self, Lease};
use embra_swarm::time::Time;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use super::responder::{Card, Console, Responder, Send, State, To};
use super::wire::{self, Name};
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

fn look(which: &BusCards) -> (Vec<bus::Card>, Vec<Card>) {
    if *which == BusCards::Off {
        return (Vec::new(), Vec::new());
    }
    let (leases, link_locals) = (net_lease::read(), net::link_locals(Path::new(net::PROC_NET_IF_INET6)));
    let planned = bus::cards_in(which, Path::new(net::SYS_CLASS_NET), &leases, &link_locals);
    answering_cards(planned, &leases, &link_locals)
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

fn send(sockets: &Sockets, groups: Groups, sends: Vec<Send>) {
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
                let (planned, cards) = tokio::task::spawn_blocking(move || look(&which)).await.unwrap_or_default();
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
                    send(&sockets, groups, responder.tick(now()));
                }
            }
            Some((card, from, bytes)) = heard.recv() => {
                if let Some(responder) = &mut responder {
                    send(&sockets, groups, responder.arrived(now(), card, from, &bytes));
                }
            }
            _ = stop.changed() => {
                if let Some(responder) = &mut responder {
                    send(&sockets, groups, responder.stop());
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
}
