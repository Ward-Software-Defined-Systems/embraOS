//! The network: every card of the machine, for as long as the machine runs.
//!
//! embrad used to ask for `eth0` once, wait ten seconds for a lease, kill
//! the client and put QEMU's static address on the card. On a machine with
//! two ports the cable was in the other one; a USB card that the kernel
//! names `usb0`, or that appeared a moment later, was never looked at; a
//! switch port that took longer than ten seconds was never asked again.
//!
//! Now a card is whatever the kernel says is one (`embra_boot::net::cards`),
//! and each gets a DHCP client of its own that embrad keeps: BusyBox
//! `udhcpc` in the foreground, which repeats its discovers for as long as
//! the card is there. The boot goes on at the first address on any card and
//! waits ten seconds for one at most. A keeper then looks every two seconds:
//! a card that appears gets its client, a card that goes loses it, a link
//! that returns is asked again, and the resolver file follows the card with
//! the best route. A Wi-Fi card comes after the wired ones and is brought
//! up by its supplicant (`wifi.rs`): no look waits for a radio, whose
//! driver takes seconds to load and to start and holds the kernel's network
//! lock while it starts. The operator's settings (`/network`, the file on STATE)
//! are read at boot and whenever they change: a card with an address of its
//! own gets it and no client, and the machine takes its name from them, from
//! a lease, or `embraos`. The keeper is a plain thread, not a task of the runtime:
//! a maintenance boot does its job and restarts before the runtime exists,
//! and needs a late lease and the resolver file all the same.
//!
//! The machine sits behind [`Host`], so the logic is tested without one. A
//! panic on any thread of PID 1 halts the machine, and this code reads what
//! a DHCP server sends for as long as the machine runs: nothing here indexes
//! or unwraps.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use embra_boot::net::{self as cards, Card, Kind};
use embra_boot::net_lease::{self, CardStatus, Lease, Mode};
use embra_boot::net_settings::{Settings, StaticCard};
use tracing::{info, warn};

/// How long the boot waits for a first address. A DHCP server on the
/// segment answers within a second; a link takes a few to come up.
pub(crate) const BOOT_WAIT: Duration = Duration::from_secs(10);
/// How long the boot waits for a card when the kernel shows none yet (a USB
/// card is found a moment after the controller it hangs on).
pub(crate) const CARD_WAIT: Duration = Duration::from_secs(5);
/// How long the boot waits for a first address when Wi-Fi is the way to
/// one: a network is stored, a Wi-Fi card or its driver is there, and no
/// wired card has a link. A driver's load, the scan, the join and the lease
/// take longer than a cable's lease.
pub(crate) const WIFI_WAIT: Duration = Duration::from_secs(25);
/// How long a wired card with a link is given to get its first address
/// before a Wi-Fi card is brought up: a radio's start holds the kernel's
/// network lock, and no address is set on any card meanwhile. Its address
/// ends the wait at once.
pub(crate) const WIRED_FIRST: Duration = Duration::from_secs(5);
/// How long a wired card without a link is given for one to come up (a
/// cable's negotiation takes a second or two) before it is taken to have
/// none and a Wi-Fi card is brought up.
pub(crate) const LINK_GRACE: Duration = Duration::from_secs(3);
/// How often the boot looks while it waits.
const BOOT_TICK: Duration = Duration::from_millis(100);
/// How often the keeper looks.
pub(crate) const KEEPER_TICK: Duration = Duration::from_secs(2);
/// A link that was down for less than this is renewed in place, so the
/// connections stay; after a longer break the network may be another one,
/// and the lease is given up and asked for again.
const SHORT_BREAK: Duration = Duration::from_secs(10);
/// A client that exited is not started again sooner than this.
const RESTART_PAUSE: Duration = Duration::from_secs(5);
/// The operator's address on a card that could not be given it, or not
/// whole, is tried again this often: a neighbour may hold the address for a
/// moment, and one that answers for good is said in the card's status.
const STATIC_AGAIN: Duration = Duration::from_secs(60);
/// The machine's name when nobody gave it one, which a DHCP request then
/// carries; the certificate authority admits it by the same constant.
pub(crate) use embra_boot::names::DEFAULT_HOSTNAME;

/// The helpers embrad starts beside its services: a DHCP client a card. The
/// reaper (`reconcile::reap_orphans`) takes every exited child that is not
/// on a list; these are on this one, so their exits stay for the owner to
/// collect. A helper is started with the lock held and the reaper sweeps
/// with it held, so no exit is taken between the two.
static HELPERS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub(crate) fn helpers() -> MutexGuard<'static, Vec<u32>> {
    // A poisoned lock means a thread panicked, and a panic halts PID 1; in
    // a test the list is still the list.
    HELPERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the clock's keeper checks the time on (`clock.rs`), counted since
/// the boot: the network arrived (a card got an address it did not have),
/// it returned (the link back on a card that holds an address), or the
/// operator named other time servers. [`Net::events`] is the count; the
/// boot's wait and the keeper publish it here after each look.
static EVENTS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn events() -> u64 {
    EVENTS.load(Ordering::Relaxed)
}

/// Runs `sweep` with the helpers' pids and the lock held.
pub(crate) fn with_helpers<R>(sweep: impl FnOnce(&[u32]) -> R) -> R {
    let list = helpers();
    sweep(&list)
}

/// The machine as this module needs it; what Wi-Fi needs of it before a
/// card has joined a network is [`crate::wifi::Radio`].
pub(crate) trait Host: crate::wifi::Radio {
    /// The cards the kernel has now.
    fn cards(&mut self) -> Vec<Card>;
    /// Whether the card has a link, as the kernel says it without its
    /// network lock (`embra_boot::net::carrier`): a look never stands
    /// still behind a card whose driver is starting.
    fn carrier(&mut self, card: &str) -> Option<bool>;
    /// The interface up (the DHCP client does not raise it). For a wired
    /// card: a Wi-Fi card is brought up by its supplicant.
    fn raise(&mut self, card: &str) -> bool;
    /// A DHCP client on the card; its pid.
    fn start_client(&mut self, card: &Card, hostname: &str) -> Option<u32>;
    /// Whether that client has exited (and collects it when it has).
    fn client_gone(&mut self, pid: u32) -> bool;
    /// The client renews its lease in place.
    fn renew(&mut self, pid: u32);
    /// The client gives its lease up and asks again.
    fn release_and_ask(&mut self, pid: u32);
    /// The client is stopped and collected.
    fn stop_client(&mut self, pid: u32);
    /// Every record, best route first.
    fn leases(&mut self) -> Vec<Lease>;
    /// What a DHCP server offered the card and the lease script did not take.
    fn refused(&mut self, card: &str) -> Option<String>;
    /// A card's record and addresses are removed.
    fn forget(&mut self, card: &str);
    /// The operator's settings, when they changed since this was last asked
    /// (the first time: as they stand).
    fn settings(&mut self) -> Option<Settings>;
    /// Whether the address already answers on the card's network.
    fn in_use(&mut self, card: &str, ip: Ipv4Addr) -> bool;
    /// The address, the record and the route of a card the operator gave an
    /// address, whatever of them is there already. The error is a sentence
    /// for the card's status; a card whose route alone could not be set has
    /// its address and its record.
    fn apply_static(&mut self, card: &Card, setting: &StaticCard) -> Result<(), String>;
    /// The machine's name: the kernel's and the files that carry it.
    fn set_hostname(&mut self, name: &str);
    fn write_resolver(&mut self, text: &str);
    fn write_status(&mut self, text: &str);
}

/// Time as the boot's wait needs it.
pub(crate) trait Pace {
    fn now(&mut self) -> Instant;
    fn sleep(&mut self, d: Duration);
}

/// What the network looks like after a look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    /// How many cards the kernel has.
    pub cards: usize,
    /// The addresses this machine holds, best route first.
    pub leases: Vec<Lease>,
    /// Whether any card has a link.
    pub any_link: bool,
    /// Whether every card is known to have none. A lease came over the wire,
    /// so its card had a link when it came, whatever the kernel says of the
    /// link yet: its word on it is a moment behind.
    pub no_link: bool,
    /// Whether a wired card has a link.
    pub wired_link: bool,
}

struct Slot {
    card: Card,
    client: Option<u32>,
    /// When a client was last started on this card.
    started: Option<Instant>,
    link: Option<bool>,
    down_since: Option<Instant>,
    lease: Option<Lease>,
    /// Since when this card has been asking (for the log's "after").
    asking_since: Instant,
    /// The address the operator gave this card: such a card has no client.
    fixed: Option<StaticCard>,
    /// When it was last tried on the card.
    tried: Option<Instant>,
    /// Whether its network was asked, over a link, and nobody answered for
    /// it: from then on it is this card's.
    asked: bool,
    /// Whether the last try gave the card all of it, the route included.
    stands: bool,
    /// What went wrong the last time this card was set up.
    note: Option<String>,
}

/// The cards and what embrad last wrote about them.
pub(crate) struct Net {
    /// The name the machine has when nobody gave it one.
    default_name: String,
    settings: Settings,
    slots: Vec<Slot>,
    resolver: Option<String>,
    status: Option<String>,
    /// The name the machine was last given.
    named: Option<String>,
    /// See [`EVENTS`].
    events: u64,
    /// The wireless drivers and the supplicants (`wifi.rs`).
    wifi: crate::wifi::Keeper,
}

impl Slot {
    /// The operator's address on this card, whose link is `link` now.
    ///
    /// It is tried when the setting is new, each time the card's link comes
    /// up (a card that was down has lost its route), when the operator
    /// stores the same setting again (`stored`), and every [`STATIC_AGAIN`]
    /// until the card has all of it. The first try waits for the link: a
    /// Wi-Fi card is brought up by its supplicant and has no network to ask
    /// before it has joined one, and a cable's negotiation takes a second or
    /// two, [`LINK_GRACE`] at most, after which a wired card gets its address
    /// without a link.
    fn keep_address(&mut self, setting: &StaticCard, link: Option<bool>, stored: bool, host: &mut dyn Host, now: Instant) {
        let up = link == Some(true);
        if self.card.kind == Kind::Wifi && !up {
            return;
        }
        let due = match self.tried {
            None => up || now.saturating_duration_since(self.asking_since) >= LINK_GRACE,
            Some(at) => (up && self.link != Some(true)) || (!self.stands && (stored || now.saturating_duration_since(at) >= STATIC_AGAIN)),
        };
        if !due {
            return;
        }
        self.tried = Some(now);
        let name = &self.card.name;
        // A link that was away for longer than a moment can be another
        // network's: the cable in another switch, the radio at another
        // router. The address can be another machine's there.
        if up && self.link != Some(true) && self.down_since.is_some_and(|down| now.saturating_duration_since(down) >= SHORT_BREAK) {
            self.asked = false;
        }
        // Whether another machine has the address is asked over a link, and
        // while this machine does not hold it: another card of its own on
        // the same network would answer for it.
        if up && !(self.asked && self.lease.is_some()) {
            if self.lease.is_some() {
                host.forget(name);
            }
            self.asked = !host.in_use(name, setting.ip);
        }
        let outcome = if up && !self.asked {
            Err(format!("{} already answers on this network; the address is not taken, and is asked for again every minute", setting.ip))
        } else {
            host.apply_static(&self.card, setting)
        };
        let stood = std::mem::replace(&mut self.stands, outcome.is_ok());
        let note = outcome.err();
        match &note {
            Some(reason) if self.note != note => warn!("{name}: {reason}"),
            None if !stood => info!("{name}: the address {}/{} the operator set", setting.ip, setting.prefix),
            _ => {}
        }
        self.note = note;
    }
}

fn same_card(a: &Card, b: &Card) -> bool {
    // A card that was pulled and put back has a new index: it is a new card.
    a.name == b.name && a.index == b.index
}

impl Net {
    pub(crate) fn new(hostname: &str) -> Self {
        Net { default_name: hostname.to_string(), settings: Settings::default(), slots: Vec::new(), resolver: None, status: None, named: None, events: 0, wifi: crate::wifi::Keeper::new(true) }
    }

    /// With `embra.wifi=0` on the kernel line: no wireless driver is loaded.
    pub(crate) fn without_wireless_drivers(mut self) -> Self {
        self.wifi = crate::wifi::Keeper::new(false);
        self
    }

    /// Whether Wi-Fi is the way to a first address the boot may wait for.
    fn waits_for_wifi(&self) -> bool {
        self.wifi.expects_a_network()
    }

    /// The name a DHCP request carries: the operator's, or the default. A
    /// name a lease assigned is not sent back: the client takes its options
    /// when it starts, and a restart would cost a second lease at every boot.
    fn request_name(&self) -> String {
        self.settings.hostname.clone().unwrap_or_else(|| self.default_name.clone())
    }

    /// See [`EVENTS`].
    pub(crate) fn events(&self) -> u64 {
        self.events
    }

    /// One look: the settings, the cards that went and came, each card's
    /// address or client and its link, the records, the resolver file, the
    /// machine's name, the status.
    pub(crate) fn tick(&mut self, host: &mut dyn Host, now: Instant) -> Summary {
        let changed = host.settings();
        let stored = changed.is_some();
        if let Some(settings) = changed {
            // Other time servers: the clock is checked against them now,
            // not at the next hour.
            if settings.time != self.settings.time {
                self.events += 1;
            }
            self.settings = settings;
        }
        // The driver a Wi-Fi card needs: its load is started here and not
        // waited for, and the card is counted at the look after it is there.
        self.wifi.load_drivers(&mut *host, now);
        let seen = host.cards();

        // The cards that went.
        let mut kept = Vec::with_capacity(self.slots.len());
        for slot in std::mem::take(&mut self.slots) {
            if seen.iter().any(|c| same_card(c, &slot.card)) {
                kept.push(slot);
            } else {
                info!("{}: the card is gone", slot.card.name);
                if let Some(pid) = slot.client {
                    host.stop_client(pid);
                }
                host.forget(&slot.card.name);
            }
        }
        self.slots = kept;

        // The cards that came: up, and nothing more yet. What a card gets
        // (the operator's address, or a client) is decided below, where a
        // changed setting is acted on too.
        for card in &seen {
            if self.slots.iter().any(|s| same_card(card, &s.card)) {
                continue;
            }
            info!("{}: a {} card ({})", card.name, card.kind.as_str(), card.mac);
            // A Wi-Fi card is brought up by its supplicant, in the
            // supplicant's own process: that runs the driver's start, which
            // on a USB adapter writes the chip over the bus and takes
            // seconds. This look, PID 1's own at boot, waits for no radio.
            if card.kind != Kind::Wifi && !host.raise(&card.name) {
                warn!("{}: the interface could not be brought up", card.name);
            }
            self.slots.push(Slot { card: card.clone(), client: None, started: None, link: None, down_since: None, lease: None, asking_since: now, fixed: None, tried: None, asked: false, stands: false, note: None });
        }

        // Each card: its address or its client, and its link.
        let request_name = self.request_name();
        for slot in self.slots.iter_mut() {
            let link = host.carrier(&slot.card.name);
            let wanted = self.settings.static_for(&slot.card.mac).cloned();
            if wanted != slot.fixed {
                // The setting changed: whatever the card had goes first. A
                // client that is stopped runs no `deconfig`, so the card is
                // cleared here.
                if let Some(pid) = slot.client.take() {
                    host.stop_client(pid);
                }
                if slot.fixed.is_some() || slot.lease.is_some() {
                    host.forget(&slot.card.name);
                }
                if wanted.is_none() {
                    info!("{}: back to DHCP", slot.card.name);
                }
                (slot.note, slot.lease) = (None, None);
                (slot.tried, slot.asked, slot.stands) = (None, false, false);
                slot.fixed = wanted;
                slot.started = None;
                slot.asking_since = now;
            }
            if let Some(setting) = slot.fixed.clone() {
                slot.keep_address(&setting, link, stored, &mut *host, now);
            } else {
                if let Some(pid) = slot.client
                    && host.client_gone(pid)
                {
                    warn!("{}: the DHCP client exited; it is started again", slot.card.name);
                    slot.client = None;
                }
                let rested = slot.started.is_none_or(|t| now.saturating_duration_since(t) >= RESTART_PAUSE);
                if slot.client.is_none() && rested {
                    if slot.started.is_none() {
                        info!("{}: asking for a DHCP lease", slot.card.name);
                    }
                    slot.client = host.start_client(&slot.card, &request_name);
                    slot.started = Some(now);
                }
                let note = host.refused(&slot.card.name).map(|offered| format!("the DHCP server offers {offered}, which no machine can have; it is not taken"));
                if let Some(reason) = note.as_ref().filter(|_| slot.note != note) {
                    warn!("{}: {reason}", slot.card.name);
                }
                slot.note = note;
            }
            let was_up = slot.link == Some(true);
            let is_up = link == Some(true);
            if was_up && !is_up {
                slot.down_since = Some(now);
                info!("{}: the link is down", slot.card.name);
            } else if !was_up && is_up {
                if let (Some(pid), Some(_), Some(down)) = (slot.client, slot.lease.as_ref(), slot.down_since) {
                    self.events += 1;
                    if now.saturating_duration_since(down) < SHORT_BREAK {
                        info!("{}: the link is back; the lease is renewed in place", slot.card.name);
                        host.renew(pid);
                    } else {
                        info!("{}: the link is back after a long break; the lease is asked for again", slot.card.name);
                        host.release_and_ask(pid);
                    }
                } else if let (Some(pid), None, Some(started)) = (slot.client, slot.lease.as_ref(), slot.started)
                    && now.saturating_duration_since(started) >= RESTART_PAUSE
                {
                    // A link that comes up on a card that is still asking
                    // (a cable plugged in, a Wi-Fi network joined): the
                    // client takes no signal while it discovers and may be
                    // in its pause, so it is started again and asks now.
                    info!("{}: the link is up; DHCP is asked at once", slot.card.name);
                    host.stop_client(pid);
                    slot.client = host.start_client(&slot.card, &request_name);
                    slot.started = Some(now);
                } else if slot.fixed.is_some() && slot.lease.is_some() {
                    // An address that was there before its link, or that
                    // stayed while the link was away: the network is back.
                    info!("{}: the link is up", slot.card.name);
                    self.events += 1;
                }
                slot.down_since = None;
            }
            slot.link = link;
        }

        // The records of the cards that are there.
        let leases: Vec<Lease> = host.leases().into_iter().filter(|l| self.slots.iter().any(|s| s.card.name == l.interface)).collect();
        for slot in self.slots.iter_mut() {
            let current = leases.iter().find(|l| l.interface == slot.card.name).cloned();
            if current != slot.lease {
                match (&current, &slot.lease) {
                    (Some(l), had) => {
                        info!("{}: {} after {:.1} s", slot.card.name, l.summary(), now.saturating_duration_since(slot.asking_since).as_secs_f32());
                        // An address on a card that had none: a network has
                        // arrived, and its lease may name a time server.
                        if had.is_none() {
                            self.events += 1;
                        }
                    }
                    (None, Some(_)) => {
                        info!("{}: its address is gone", slot.card.name);
                        slot.asking_since = now;
                    }
                    (None, None) => {}
                }
                slot.lease = current;
            }
        }

        // A supplicant on every Wi-Fi card, with the networks the operator
        // stored. A card that has joined one is then a card like any other.
        // The supplicant brings its card up, and for as long as the radio
        // takes to start the kernel sets no address on any card: so the
        // wired cards go first, with their links and records as this look
        // found them. No supplicant is started while a wired card without
        // an address is in its first seconds: [`WIRED_FIRST`] with a link,
        // [`LINK_GRACE`] while its link may still be coming up. The
        // operator's address is waited for until it was tried once.
        let wired_first = self.slots.iter().any(|s| {
            let asking = now.saturating_duration_since(s.asking_since);
            s.card.kind != Kind::Wifi && s.tried.is_none() && s.lease.is_none() && asking < if s.link == Some(true) { WIRED_FIRST } else { LINK_GRACE }
        });
        let radios: Vec<&str> = self.slots.iter().filter(|s| s.card.kind == Kind::Wifi).map(|s| s.card.name.as_str()).collect();
        self.wifi.keep_supplicants(&mut *host, &radios, now, wired_first);

        // The resolver file follows the card with the best route.
        let resolver = net_lease::resolv_text(&leases);
        if self.resolver.as_deref() != Some(resolver.as_str()) {
            let servers: Vec<&str> = resolver.lines().filter_map(|l| l.strip_prefix("nameserver ")).collect();
            info!("the resolver file: {}", if servers.is_empty() { "no resolver".to_string() } else { servers.join(" ") });
            host.write_resolver(&resolver);
            self.resolver = Some(resolver);
        }

        // The machine's name: the operator's, else the one a DHCP server
        // assigned (the card with the best route first), else the default.
        let name = self
            .settings
            .hostname
            .clone()
            .or_else(|| leases.iter().find_map(|l| l.hostname.clone()))
            .unwrap_or_else(|| self.default_name.clone());
        if self.named.as_deref() != Some(name.as_str()) {
            info!("the machine's name: {name}");
            host.set_hostname(&name);
            self.named = Some(name);
        }

        let status = net_lease::status_text(
            &self
                .slots
                .iter()
                .map(|s| CardStatus {
                    name: s.card.name.clone(),
                    kind: s.card.kind,
                    mac: s.card.mac.clone(),
                    link: s.link,
                    mode: if s.fixed.is_some() { Mode::Static } else { Mode::Dhcp },
                    note: s
                        .note
                        .clone()
                        .or_else(|| self.wifi.note(&s.card.name))
                        .or_else(|| (s.fixed.is_none() && s.client.is_none()).then(|| "the DHCP client is not running".to_string())),
                })
                .collect::<Vec<_>>(),
        );
        if self.status.as_deref() != Some(status.as_str()) {
            host.write_status(&status);
            self.status = Some(status);
        }

        Summary {
            cards: self.slots.len(),
            any_link: self.slots.iter().any(|s| s.link == Some(true)),
            no_link: self.slots.iter().all(|s| s.link == Some(false) && (s.fixed.is_some() || s.lease.is_none())),
            wired_link: self.slots.iter().any(|s| s.card.kind == Kind::Wired && s.link == Some(true)),
            leases,
        }
    }

    /// The names of the cards that are still asking.
    fn asking(&self) -> Vec<&str> {
        self.slots.iter().filter(|s| s.lease.is_none()).map(|s| s.card.name.as_str()).collect()
    }
}

/// The boot's wait: it goes on at the first address on any card, after
/// [`BOOT_WAIT`] without one, or after [`CARD_WAIT`] when the kernel has no
/// card at all. When Wi-Fi is the way to an address (a network is stored, a
/// Wi-Fi card or its driver is there, no wired card has a link) the wait is
/// [`WIFI_WAIT`]. Nothing is given up at the end of it: the clients go on
/// asking and the keeper takes up whatever comes.
pub(crate) fn boot(net: &mut Net, host: &mut dyn Host, pace: &mut dyn Pace) -> Summary {
    let started = pace.now();
    loop {
        let now = pace.now();
        let summary = net.tick(host, now);
        EVENTS.store(net.events(), Ordering::Relaxed);
        if !summary.leases.is_empty() {
            return summary;
        }
        let waited = now.saturating_duration_since(started);
        let for_wifi = net.waits_for_wifi() && !summary.wired_link;
        if summary.cards == 0 && waited >= CARD_WAIT && !for_wifi {
            warn!("no network card was found; one that appears later is brought up then");
            return summary;
        }
        let limit = if for_wifi { WIFI_WAIT } else { BOOT_WAIT };
        if waited >= limit {
            if summary.cards == 0 {
                warn!("no network card was found; one that appears later is brought up then");
            } else if for_wifi {
                warn!("no address after {} s; the Wi-Fi network is still being joined and an address asked for on {}", limit.as_secs(), net.asking().join(", "));
            } else {
                warn!("no address after {} s; one is still being asked for on {}", limit.as_secs(), net.asking().join(", "));
            }
            return summary;
        }
        pace.sleep(BOOT_TICK);
    }
}

/// Whether a card has a link, now or within `limit`. The boot goes on at an
/// address the operator set, which stands on a card before its link does,
/// and what it asks the network for next would find none there.
#[cfg(target_os = "linux")]
pub(crate) fn a_link_within(limit: Duration) -> bool {
    a_link_comes_up(&mut this_machine::ThisMachine::new(), &mut this_machine::Clock, limit)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn a_link_within(_limit: Duration) -> bool {
    false
}

fn a_link_comes_up(host: &mut dyn Host, pace: &mut dyn Pace, limit: Duration) -> bool {
    let started = pace.now();
    loop {
        if host.cards().iter().any(|card| host.carrier(&card.name) == Some(true)) {
            return true;
        }
        if pace.now().saturating_duration_since(started) >= limit {
            return false;
        }
        pace.sleep(BOOT_TICK);
    }
}

/// The keeper: one look every [`KEEPER_TICK`], for the life of the boot.
#[cfg(target_os = "linux")]
fn keep(mut net: Net, mut host: this_machine::ThisMachine) {
    let spawned = std::thread::Builder::new().name("net-keeper".into()).spawn(move || {
        loop {
            std::thread::sleep(KEEPER_TICK);
            net.tick(&mut host, Instant::now());
            EVENTS.store(net.events(), Ordering::Relaxed);
        }
    });
    if let Err(e) = spawned {
        warn!("no thread for the network's keeper ({e}): a card or a lease that comes later is not taken up this boot");
    }
}

/// The network at boot, for PID 1: every card asked, the boot's wait, then
/// the keeper. The environment is set by now (`main`), so a thread may run.
#[cfg(target_os = "linux")]
pub(crate) fn bring_up(wireless_drivers: bool) -> Summary {
    let mut host = this_machine::ThisMachine::new();
    let mut net = if wireless_drivers { Net::new(DEFAULT_HOSTNAME) } else { Net::new(DEFAULT_HOSTNAME).without_wireless_drivers() };
    let summary = boot(&mut net, &mut host, &mut this_machine::Clock);
    keep(net, host);
    summary
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn bring_up(_wireless_drivers: bool) -> Summary {
    warn!("network setup: not on Linux, skipping");
    Summary::default()
}

#[cfg(target_os = "linux")]
mod this_machine {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    /// BusyBox's DHCP client, the lease script it runs at every event, and
    /// `ip`. Absolute paths: PID 1 starts with no PATH in its environment.
    const UDHCPC: &str = "/sbin/udhcpc";
    const LEASE_SCRIPT: &str = "/usr/share/embra/udhcpc.script";
    const IP: &str = "/sbin/ip";
    const ARPING: &str = "/usr/sbin/arping";
    /// The supplicant, BusyBox's module loader, and the tool that switches
    /// a USB adapter out of its driver-disk mode with the data that names
    /// the adapters it knows.
    const WPA_SUPPLICANT: &str = "/usr/sbin/wpa_supplicant";
    const MODPROBE: &str = "/sbin/modprobe";
    const USB_MODESWITCH: &str = "/usr/sbin/usb_modeswitch";
    const MODESWITCH_DATA: &str = "/usr/share/usb_modeswitch";
    /// The machine's name as files: `/etc/hostname` and `/etc/hosts` on the
    /// read-only root are links to these (`post_build.sh`).
    const HOSTNAME_FILE: &str = "/embra/ephemeral/hostname";
    const HOSTS_FILE: &str = "/embra/ephemeral/hosts";

    pub(super) struct Clock;

    impl Pace for Clock {
        fn now(&mut self) -> Instant {
            Instant::now()
        }
        fn sleep(&mut self, d: Duration) {
            std::thread::sleep(d);
        }
    }

    /// What tells one state of the settings file from another: its inode
    /// (the brain writes a new file and renames it), its time and its size.
    type Stamp = Option<(u64, Option<std::time::SystemTime>, u64)>;

    /// A file of the operator's settings, read when it is another one than
    /// at the look before.
    pub(super) struct Watched {
        path: std::path::PathBuf,
        /// The file as it was when it was last read.
        seen: Option<Stamp>,
        /// It could not be read, and that was logged.
        unread: bool,
    }

    impl Watched {
        pub(super) fn new(path: impl Into<std::path::PathBuf>) -> Watched {
            Watched { path: path.into(), seen: None, unread: false }
        }

        /// What the file holds, when it changed; its lines that were not
        /// accepted are logged. A file that cannot be read changes nothing:
        /// what was applied from it stands, the reason is logged once, and
        /// the next look reads it again.
        pub(super) fn changed<T>(&mut self, read: impl FnOnce(&Path) -> std::io::Result<(T, Vec<String>)>) -> Option<T> {
            use std::os::unix::fs::MetadataExt;
            let stamp: Stamp = std::fs::metadata(&self.path).ok().map(|m| (m.ino(), m.modified().ok(), m.len()));
            if self.seen.as_ref() == Some(&stamp) {
                return None;
            }
            match read(&self.path) {
                Ok((stored, refused)) => {
                    self.seen = Some(stamp);
                    self.unread = false;
                    for line in refused {
                        warn!("{}: {line}", self.path.display());
                    }
                    Some(stored)
                }
                Err(e) => {
                    if !std::mem::replace(&mut self.unread, true) {
                        warn!("{} could not be read ({e}): what was applied from it stands", self.path.display());
                    }
                    None
                }
            }
        }
    }

    pub(super) struct ThisMachine {
        children: BTreeMap<u32, Child>,
        settings: Watched,
        wifi: Watched,
    }

    impl ThisMachine {
        pub(super) fn new() -> Self {
            if let Err(e) = std::fs::create_dir_all(net_lease::NET_DIR) {
                warn!("{} could not be made: {e}", net_lease::NET_DIR);
            }
            ThisMachine { children: BTreeMap::new(), settings: Watched::new(embra_boot::net_settings::SETTINGS_PATH), wifi: Watched::new(embra_boot::wifi::WIFI_PATH) }
        }

        fn drop_child(&mut self, pid: u32) {
            self.children.remove(&pid);
            helpers().retain(|p| *p != pid);
        }

        /// A short command, waited for with the helpers' lock held: its exit
        /// is this function's to collect, not the reaper's.
        fn run(&self, program: &str, args: &[&str]) -> Option<i32> {
            let _list = helpers();
            Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().ok().and_then(|s| s.code())
        }

        /// A command that may take seconds (a driver's load, a mode
        /// switch), started and not waited for. Its pid goes on the helpers'
        /// list, so the reaper leaves it; `helper_done` collects it at a
        /// later look. Nothing is killed: a module's load cannot be
        /// interrupted.
        fn start_helper(&mut self, program: &str, args: &[&std::ffi::OsStr]) -> Option<u32> {
            let mut list = helpers();
            let child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()?;
            let pid = child.id();
            list.push(pid);
            self.children.insert(pid, child);
            Some(pid)
        }

        fn signal(&self, pid: u32, signal: libc::c_int) {
            // Only a client this module still holds: its pid is not reused
            // while its exit has not been collected.
            if self.children.contains_key(&pid) {
                // SAFETY: kill(2) with a pid of a child of this process.
                unsafe { libc::kill(pid as libc::pid_t, signal) };
            }
        }
    }

    /// Writes `text` through a new file beside `path` and a rename, so a
    /// reader never sees half of it and nothing is written through a name
    /// that was left there (`embra_boot::whole`).
    fn write_whole(path: &Path, text: &str) {
        if let Err(e) = embra_boot::whole::write(path, text.as_bytes()) {
            warn!("{} could not be written: {e}", path.display());
        }
    }

    /// One file of sysfs, trimmed; empty when it cannot be read.
    fn sysfs(path: &Path) -> String {
        std::fs::read_to_string(path).map(|t| t.trim().to_string()).unwrap_or_default()
    }

    impl crate::wifi::Radio for ThisMachine {
        fn modaliases(&mut self) -> Vec<String> {
            let mut found = Vec::new();
            for bus in ["pci", "usb", "sdio"] {
                let Ok(devices) = std::fs::read_dir(format!("/sys/bus/{bus}/devices")) else { continue };
                for device in devices.flatten() {
                    let modalias = sysfs(&device.path().join("modalias"));
                    if !modalias.is_empty() {
                        found.push(modalias);
                    }
                }
            }
            found
        }

        fn alias_list(&mut self) -> String {
            std::fs::read_to_string(embra_boot::wifi::ALIAS_PATH).unwrap_or_default()
        }

        fn pattern_matches(&self, pattern: &str, modalias: &str) -> bool {
            let (Ok(pattern), Ok(modalias)) = (std::ffi::CString::new(pattern), std::ffi::CString::new(modalias)) else {
                return false;
            };
            // SAFETY: two NUL-terminated strings that live across the call.
            unsafe { libc::fnmatch(pattern.as_ptr(), modalias.as_ptr(), 0) == 0 }
        }

        fn start_load(&mut self, module: &str) -> Option<u32> {
            self.start_helper(MODPROBE, &[module.as_ref()])
        }

        fn helper_done(&mut self, pid: u32) -> Option<bool> {
            let Some(child) = self.children.get_mut(&pid) else { return Some(false) };
            match child.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => {
                    self.drop_child(pid);
                    Some(status.success())
                }
                // No longer this process's to wait for.
                Err(_) => {
                    self.drop_child(pid);
                    Some(false)
                }
            }
        }

        fn usb_devices(&mut self) -> Vec<(String, String)> {
            let mut found = Vec::new();
            let Ok(devices) = std::fs::read_dir("/sys/bus/usb/devices") else { return found };
            for device in devices.flatten() {
                // A device has both files; an interface (`1-2:1.0`) has neither.
                let (vendor, product) = (sysfs(&device.path().join("idVendor")), sysfs(&device.path().join("idProduct")));
                let hex4 = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit());
                if hex4(&vendor) && hex4(&product) {
                    found.push((device.file_name().to_string_lossy().into_owned(), format!("{}:{}", vendor.to_ascii_lowercase(), product.to_ascii_lowercase())));
                }
            }
            found
        }

        fn switch_file(&mut self, ids: &str) -> Option<std::path::PathBuf> {
            let file = Path::new(MODESWITCH_DATA).join(ids);
            file.is_file().then_some(file)
        }

        fn start_switch(&mut self, ids: &str, file: &Path) -> Option<u32> {
            let (vendor, product) = ids.split_once(':')?;
            self.start_helper(USB_MODESWITCH, &["-v".as_ref(), vendor.as_ref(), "-p".as_ref(), product.as_ref(), "-c".as_ref(), file.as_os_str()])
        }

        fn stored_wifi(&mut self) -> Option<embra_boot::wifi::Wifi> {
            self.wifi.changed(embra_boot::wifi::Wifi::read)
        }

        fn write_supplicant_config(&mut self, card: &str, text: &str) -> bool {
            use std::io::Write;
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            let dir = Path::new(embra_boot::wifi::SECRET_DIR);
            // The directory and the file are root's alone from their first
            // byte: the file holds the passphrases.
            if std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).is_err() {
                return false;
            }
            let (path, tmp) = (dir.join(format!("{card}.conf")), dir.join(format!("{card}.conf.tmp")));
            let _ = std::fs::remove_file(&tmp);
            let written = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .and_then(|()| std::fs::rename(&tmp, &path));
            written.is_ok()
        }

        fn start_supplicant(&mut self, card: &str) -> Option<u32> {
            let config = Path::new(embra_boot::wifi::SECRET_DIR).join(format!("{card}.conf"));
            let log_dir = Path::new(embra_boot::wifi::LOG_DIR);
            let _ = std::fs::create_dir_all(log_dir);
            // The supplicant's own lines, from this start on: what it
            // joined and what refused it, for `/network wifi`. No key is in
            // them at its default verbosity.
            let log = crate::supervisor::new_log(&log_dir.join(format!("{card}.log"))).ok();
            let (out, err) = match log.and_then(|f| f.try_clone().ok().map(|g| (f, g))) {
                Some((f, g)) => (Stdio::from(f), Stdio::from(g)),
                None => (Stdio::null(), Stdio::null()),
            };
            let mut command = Command::new(WPA_SUPPLICANT);
            command.args(["-i", card, "-D", "nl80211", "-c"]).arg(&config).stdin(Stdio::null()).stdout(out).stderr(err);
            embra_boot::exec::stdio_alone(&mut command);
            let mut list = helpers();
            let spawned = command.spawn();
            match spawned {
                Ok(child) => {
                    let pid = child.id();
                    list.push(pid);
                    self.children.insert(pid, child);
                    Some(pid)
                }
                Err(e) => {
                    warn!("{card}: {WPA_SUPPLICANT} could not be started: {e}");
                    None
                }
            }
        }

        fn supplicant_gone(&mut self, pid: u32) -> bool {
            self.client_gone(pid)
        }

        fn reload_supplicant(&mut self, pid: u32) {
            self.signal(pid, libc::SIGHUP);
        }

        fn trim_log(&mut self, card: &str) {
            let log = Path::new(embra_boot::wifi::LOG_DIR).join(format!("{card}.log"));
            crate::native_model::cut_back(&log, embra_boot::wifi::LOG_MAX, embra_boot::wifi::LOG_END);
        }

        fn stop_supplicant(&mut self, pid: u32, card: &str) {
            self.stop_client(pid);
            let _ = std::fs::remove_file(Path::new(embra_boot::wifi::SECRET_DIR).join(format!("{card}.conf")));
        }

        fn unblock_radios(&mut self) -> bool {
            let mut hard = false;
            let Ok(switches) = std::fs::read_dir("/sys/class/rfkill") else { return false };
            for switch in switches.flatten() {
                let dir = switch.path();
                if sysfs(&dir.join("type")) != "wlan" {
                    continue;
                }
                if sysfs(&dir.join("soft")) == "1" && std::fs::write(dir.join("soft"), "0").is_ok() {
                    info!("the soft block on the Wi-Fi radio {} is lifted", sysfs(&dir.join("name")));
                }
                hard |= sysfs(&dir.join("hard")) == "1";
            }
            hard
        }
    }

    impl Host for ThisMachine {
        fn cards(&mut self) -> Vec<Card> {
            cards::cards(Path::new(cards::SYS_CLASS_NET))
        }

        fn carrier(&mut self, card: &str) -> Option<bool> {
            cards::carrier(Path::new(cards::SYS_CLASS_NET), card)
        }

        fn raise(&mut self, card: &str) -> bool {
            let name = card.as_bytes();
            if name.is_empty() || name.len() >= libc::IFNAMSIZ {
                return false;
            }
            // SAFETY: a zeroed ifreq with a name shorter than its field (so
            // it stays NUL-terminated), on a socket opened and closed here.
            unsafe {
                let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
                if sock < 0 {
                    return false;
                }
                let mut ifr: libc::ifreq = std::mem::zeroed();
                std::ptr::copy_nonoverlapping(name.as_ptr(), ifr.ifr_name.as_mut_ptr() as *mut u8, name.len());
                let mut ok = false;
                if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr) >= 0 {
                    ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
                    ok = libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &ifr) >= 0;
                }
                libc::close(sock);
                ok
            }
        }

        fn start_client(&mut self, card: &Card, hostname: &str) -> Option<u32> {
            // `-f`: in the foreground, so it stays this process's child.
            // Without `-n` or `-b` it repeats its three discovers and the
            // five-second pause for as long as the card is there. Its own
            // lines are discarded: a card without a cable would write one
            // every few seconds for ever, and embrad logs what changes.
            let mut command = Command::new(UDHCPC);
            command
                .args(["-f", "-i", &card.name, "-t", "3", "-T", "2", "-A", "5", "-x", &format!("hostname:{hostname}"), "-s", LEASE_SCRIPT])
                .env("EMBRA_METRIC", cards::route_metric(card).to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            embra_boot::exec::stdio_alone(&mut command);
            let mut list = helpers();
            let spawned = command.spawn();
            match spawned {
                Ok(child) => {
                    let pid = child.id();
                    list.push(pid);
                    self.children.insert(pid, child);
                    Some(pid)
                }
                Err(e) => {
                    warn!("{}: {UDHCPC} could not be started: {e}", card.name);
                    None
                }
            }
        }

        fn client_gone(&mut self, pid: u32) -> bool {
            let Some(child) = self.children.get_mut(&pid) else { return true };
            match child.try_wait() {
                Ok(None) => false,
                // Exited, or no longer this process's to wait for.
                Ok(Some(_)) | Err(_) => {
                    self.drop_child(pid);
                    true
                }
            }
        }

        fn renew(&mut self, pid: u32) {
            self.signal(pid, libc::SIGUSR1);
        }

        fn release_and_ask(&mut self, pid: u32) {
            // The client takes its signals in order: the release runs the
            // script's `deconfig`, the second one starts the discovery.
            self.signal(pid, libc::SIGUSR2);
            self.signal(pid, libc::SIGUSR1);
        }

        fn stop_client(&mut self, pid: u32) {
            self.signal(pid, libc::SIGTERM);
            if let Some(child) = self.children.get_mut(&pid) {
                let mut exited = false;
                for _ in 0..10 {
                    if !matches!(child.try_wait(), Ok(None)) {
                        exited = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                if !exited {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            self.drop_child(pid);
        }

        fn leases(&mut self) -> Vec<Lease> {
            net_lease::read()
        }

        fn refused(&mut self, card: &str) -> Option<String> {
            net_lease::read_refused(Path::new(net_lease::NET_DIR), card)
        }

        fn forget(&mut self, card: &str) {
            let _ = std::fs::remove_file(net_lease::lease_path(Path::new(net_lease::NET_DIR), card));
            // A stopped client runs no `deconfig`, so the card is cleared
            // here; its routes go with its addresses.
            let _ = self.run(IP, &["-4", "addr", "flush", "dev", card]);
        }

        fn settings(&mut self) -> Option<Settings> {
            self.settings.changed(embra_boot::net_settings::read)
        }

        fn in_use(&mut self, card: &str, ip: Ipv4Addr) -> bool {
            // Duplicate address detection: two probes, one second. BusyBox's
            // arping exits with 1 when the address answered.
            self.run(ARPING, &["-D", "-q", "-c", "2", "-w", "1", "-I", card, &ip.to_string()]) == Some(1)
        }

        fn apply_static(&mut self, card: &Card, setting: &StaticCard) -> Result<(), String> {
            let address = format!("{}/{}", setting.ip, setting.prefix);
            // `replace`, not `add`: the card may hold it already. The route
            // to its network is set below, with the card's metric, as the
            // lease script sets a leased one's.
            if self.run(IP, &["addr", "replace", &address, "dev", &card.name, "noprefixroute"]) != Some(0) {
                return Err(format!("the address {address} could not be set; it is tried again every minute"));
            }
            let metric = cards::route_metric(card);
            let record = Lease {
                interface: card.name.clone(),
                ip: setting.ip.to_string(),
                prefix: setting.prefix.to_string(),
                router: setting.gateway.map(|g| g.to_string()),
                dns: setting.dns.iter().map(|d| d.to_string()).collect(),
                hostname: None,
                domain: None,
                ntp: Vec::new(),
                metric,
                source: net_lease::Source::Static,
            };
            write_whole(&net_lease::lease_path(Path::new(net_lease::NET_DIR), &card.name), &record.to_text());
            let (network, own, metric) = (format!("{}/{}", setting.network(), setting.prefix), setting.ip.to_string(), metric.to_string());
            if setting.prefix < 32 && self.run(IP, &["route", "replace", &network, "dev", &card.name, "src", &own, "metric", &metric]) != Some(0) {
                return Err(format!("the address {address} is set, the route to its network could not be; it is tried again every minute"));
            }
            if let Some(gateway) = setting.gateway
                && self.run(IP, &["route", "replace", "default", "via", &gateway.to_string(), "dev", &card.name, "metric", &metric]) != Some(0)
            {
                return Err(format!("the address {address} is set, the route through {gateway} could not be; it is tried again every minute"));
            }
            Ok(())
        }

        fn set_hostname(&mut self, name: &str) {
            // SAFETY: sethostname(2) with a pointer to `name`'s bytes and
            // their length; it copies them and needs no terminator.
            let set = unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) };
            if set != 0 {
                warn!("the hostname {name} could not be set: {}", std::io::Error::last_os_error());
            }
            write_whole(Path::new(HOSTNAME_FILE), &format!("{name}\n"));
            write_whole(Path::new(HOSTS_FILE), &format!("127.0.0.1\tlocalhost\n127.0.1.1\t{name}\n"));
        }

        fn write_resolver(&mut self, text: &str) {
            write_whole(Path::new(net_lease::RESOLV_PATH), text);
        }

        fn write_status(&mut self, text: &str) {
            write_whole(&Path::new(net_lease::NET_DIR).join(net_lease::STATUS_FILE), text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_boot::net::Kind;

    fn card(name: &str, index: u32) -> Card {
        Card { name: name.into(), index, mac: format!("52:54:00:00:00:{index:02x}"), kind: Kind::Wired }
    }

    fn lease(card: &str, ip: &str, dns: &str, metric: u32) -> Lease {
        net_lease::parse(&format!("interface={card}\nip={ip}\nmask=24\nrouter=192.168.1.1\ndns={dns}\nmetric={metric}\nsource=dhcp\n")).unwrap()
    }

    /// A machine that does what a test tells it and writes down what it was
    /// asked.
    #[derive(Default)]
    struct Fake {
        cards: Vec<Card>,
        links: Vec<(String, Option<bool>)>,
        leases: Vec<Lease>,
        /// What the lease script refused, a card.
        refused: Vec<(String, String)>,
        /// A lease that arrives once the records have been read this often.
        arrives: Option<(usize, Lease)>,
        reads: usize,
        next_pid: u32,
        started: Vec<(String, String, u32)>,
        exited: Vec<u32>,
        stopped: Vec<u32>,
        renewed: Vec<u32>,
        released: Vec<u32>,
        forgotten: Vec<String>,
        raised: Vec<String>,
        resolver: Vec<String>,
        status: Vec<String>,
        /// The settings the next look finds changed.
        new_settings: Option<Settings>,
        /// The stored Wi-Fi networks the next look finds changed.
        new_wifi: Option<embra_boot::wifi::Wifi>,
        /// The cards a supplicant was started on.
        supplicants: Vec<String>,
        /// Addresses that answer on the network already.
        answering: Vec<Ipv4Addr>,
        /// The addresses the network was asked for.
        asked: Vec<Ipv4Addr>,
        applied: Vec<(String, StaticCard)>,
        /// How many routes the kernel refuses before it takes one.
        routes_refused: usize,
        names: Vec<String>,
    }

    impl Fake {
        fn link(&mut self, card: &str, up: Option<bool>) {
            self.links.retain(|(c, _)| c != card);
            self.links.push((card.to_string(), up));
        }
        fn client_of(&self, card: &str) -> Option<u32> {
            self.started.iter().rev().find(|(c, _, _)| c == card).map(|(_, _, pid)| *pid)
        }
    }

    /// A settings file is read when it is another one than at the look
    /// before. One that cannot be read changes nothing, and is read again at
    /// the next look although it is the same file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_settings_file_that_cannot_be_read_leaves_what_was_applied() {
        use std::{io, path::Path};
        type Read = io::Result<(&'static str, Vec<String>)>;
        let path = std::env::temp_dir().join(format!("embrad-watched-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut file = this_machine::Watched::new(&path);
        let holds = |text: &'static str| move |_: &Path| -> Read { Ok((text, Vec::new())) };
        let fails = |_: &Path| -> Read { Err(io::Error::other("a bad sector")) };
        let unasked = |_: &Path| -> Read { panic!("it is the file of the look before") };
        assert_eq!(file.changed(holds("none")), Some("none"), "the first look, without a file");
        assert_eq!(file.changed(unasked), None);
        std::fs::write(&path, "one").unwrap();
        assert_eq!(file.changed(fails), None);
        assert_eq!(file.changed(holds("one")), Some("one"));
        assert_eq!(file.changed(unasked), None);
        std::fs::write(&path, "another").unwrap();
        assert_eq!(file.changed(holds("another")), Some("another"));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(file.changed(holds("none")), Some("none"), "a file that went is no setting");
    }

    /// What Wi-Fi asks of the machine: the stored networks and a
    /// supplicant a card; no driver to load.
    impl crate::wifi::Radio for Fake {
        fn stored_wifi(&mut self) -> Option<embra_boot::wifi::Wifi> {
            self.new_wifi.take()
        }
        fn write_supplicant_config(&mut self, _card: &str, _text: &str) -> bool {
            true
        }
        fn start_supplicant(&mut self, card: &str) -> Option<u32> {
            self.supplicants.push(card.to_string());
            Some(9000 + self.supplicants.len() as u32)
        }
    }

    impl Host for Fake {
        fn cards(&mut self) -> Vec<Card> {
            self.cards.clone()
        }
        fn carrier(&mut self, card: &str) -> Option<bool> {
            self.links.iter().find(|(c, _)| c == card).and_then(|(_, up)| *up)
        }
        fn raise(&mut self, card: &str) -> bool {
            self.raised.push(card.to_string());
            true
        }
        fn start_client(&mut self, card: &Card, hostname: &str) -> Option<u32> {
            self.next_pid += 1;
            let pid = 1000 + self.next_pid;
            self.started.push((card.name.clone(), hostname.to_string(), pid));
            Some(pid)
        }
        fn client_gone(&mut self, pid: u32) -> bool {
            self.exited.contains(&pid)
        }
        fn renew(&mut self, pid: u32) {
            self.renewed.push(pid);
        }
        fn release_and_ask(&mut self, pid: u32) {
            self.released.push(pid);
        }
        fn stop_client(&mut self, pid: u32) {
            self.stopped.push(pid);
        }
        fn refused(&mut self, card: &str) -> Option<String> {
            self.refused.iter().find(|(c, _)| c == card).map(|(_, offered)| offered.clone())
        }
        fn leases(&mut self) -> Vec<Lease> {
            self.reads += 1;
            if let Some((after, lease)) = self.arrives.clone()
                && self.reads > after
            {
                self.leases.push(lease);
                self.arrives = None;
            }
            let mut all = self.leases.clone();
            all.sort_by_key(|a| a.metric);
            all
        }
        fn forget(&mut self, card: &str) {
            self.forgotten.push(card.to_string());
            self.leases.retain(|l| l.interface != card);
        }
        fn settings(&mut self) -> Option<Settings> {
            self.new_settings.take()
        }
        fn in_use(&mut self, card: &str, ip: Ipv4Addr) -> bool {
            assert_eq!(self.carrier(card), Some(true), "a network is asked over a link");
            assert!(!self.leases.iter().any(|l| l.interface == card), "and not while the card holds an address: another card of this machine would answer");
            self.asked.push(ip);
            self.answering.contains(&ip)
        }
        fn apply_static(&mut self, card: &Card, setting: &StaticCard) -> Result<(), String> {
            self.applied.push((card.name.clone(), setting.clone()));
            self.leases.retain(|l| l.interface != card.name);
            self.leases.push(
                net_lease::parse(&format!(
                    "interface={}\nip={}\nmask={}\nrouter={}\ndns={}\nmetric={}\nsource=static\n",
                    card.name,
                    setting.ip,
                    setting.prefix,
                    setting.gateway.map(|g| g.to_string()).unwrap_or_default(),
                    setting.dns.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(" "),
                    cards::route_metric(card)
                ))
                .unwrap(),
            );
            if self.routes_refused > 0 {
                self.routes_refused -= 1;
                return Err("the route could not be set".into());
            }
            Ok(())
        }
        fn set_hostname(&mut self, name: &str) {
            self.names.push(name.to_string());
        }
        fn write_resolver(&mut self, text: &str) {
            self.resolver.push(text.to_string());
        }
        fn write_status(&mut self, text: &str) {
            self.status.push(text.to_string());
        }
    }

    fn fixed(mac: &str, address: &str, gateway: Option<&str>, dns: &[&str]) -> StaticCard {
        StaticCard::new(mac, address, gateway, dns).unwrap()
    }

    /// A clock that moves only when it is slept on.
    struct Stepped {
        now: Instant,
        slept: Duration,
    }

    impl Stepped {
        fn new() -> Self {
            Stepped { now: Instant::now(), slept: Duration::ZERO }
        }
    }

    impl Pace for Stepped {
        fn now(&mut self) -> Instant {
            self.now
        }
        fn sleep(&mut self, d: Duration) {
            self.now += d;
            self.slept += d;
        }
    }

    #[test]
    fn the_boot_goes_on_at_the_first_lease_of_any_card() {
        // Two ports, the cable and its DHCP server on the second: the case
        // that left a machine on QEMU's static address on `eth0`.
        let mut host = Fake { cards: vec![card("eth0", 2), card("eth1", 3)], arrives: Some((3, lease("eth1", "192.168.1.42", "192.168.1.1", 103))), ..Fake::default() };
        let mut net = Net::new("embraos");
        let mut pace = Stepped::new();
        let summary = boot(&mut net, &mut host, &mut pace);
        assert_eq!(summary.leases.iter().map(|l| l.interface.as_str()).collect::<Vec<_>>(), ["eth1"]);
        assert_eq!(pace.slept, Duration::from_millis(300), "the boot went on when the lease came, not at its bound");
        // Both cards were brought up and asked, each once, under the name.
        assert_eq!(host.raised, ["eth0", "eth1"]);
        assert_eq!(host.started.iter().map(|(c, h, _)| (c.as_str(), h.as_str())).collect::<Vec<_>>(), [("eth0", "embraos"), ("eth1", "embraos")]);
        assert_eq!(host.resolver.last().map(String::as_str), Some("nameserver 192.168.1.1\n"));
        assert!(host.stopped.is_empty(), "the card without a lease goes on asking");
    }

    /// A lease came over the wire: its card had a link when it came. The
    /// kernel's own word on the link can be a moment behind it, and the boot
    /// does not wait for that word before it asks a time server (`main.rs`
    /// waits where every card is known to have none).
    #[test]
    fn a_lease_is_proof_of_a_link_that_the_kernel_does_not_name_yet() {
        let mut host = Fake { cards: vec![card("eth0", 2)], arrives: Some((3, lease("eth0", "192.168.1.42", "192.168.1.1", 103))), ..Fake::default() };
        host.link("eth0", Some(false));
        let mut net = Net::new("embraos");
        let mut pace = Stepped::new();
        let summary = boot(&mut net, &mut host, &mut pace);
        assert_eq!((summary.leases.len(), summary.any_link, summary.no_link), (1, false, false));
        assert_eq!(crate::clock::network_missing(summary.cards, summary.leases.len(), summary.any_link, summary.no_link), None);
        // Without one, every card known to have no link is no network.
        let mut host = Fake { cards: vec![card("eth0", 2)], ..Fake::default() };
        host.link("eth0", Some(false));
        assert!(Net::new("embraos").tick(&mut host, Instant::now()).no_link);
    }

    #[test]
    fn a_boot_without_a_lease_waits_its_ten_seconds_and_stops_no_client() {
        let mut host = Fake { cards: vec![card("eth0", 2)], ..Fake::default() };
        let mut net = Net::new("embraos");
        let mut pace = Stepped::new();
        let summary = boot(&mut net, &mut host, &mut pace);
        assert!(summary.leases.is_empty());
        assert_eq!(summary.cards, 1);
        assert_eq!(pace.slept, BOOT_WAIT);
        assert!(host.stopped.is_empty(), "the client is never killed for being slow");
        assert!(host.forgotten.is_empty(), "and no address is put in a lease's place");
        // Ten minutes later the same client is still the card's: a lease
        // that comes then is taken up.
        let asked = host.client_of("eth0");
        for _ in 0..300 {
            pace.sleep(KEEPER_TICK);
            net.tick(&mut host, pace.now);
        }
        assert_eq!(host.client_of("eth0"), asked);
        host.leases.push(lease("eth0", "192.168.1.42", "192.168.1.1", 102));
        assert_eq!(net.tick(&mut host, pace.now).leases.len(), 1);
    }

    #[test]
    fn a_machine_without_a_card_waits_five_seconds_for_one() {
        let mut host = Fake::default();
        let mut net = Net::new("embraos");
        let mut pace = Stepped::new();
        let summary = boot(&mut net, &mut host, &mut pace);
        assert_eq!((summary.cards, summary.leases.len()), (0, 0));
        assert_eq!(pace.slept, CARD_WAIT);
        // The resolver file is written once, empty: nothing stands in.
        assert_eq!(host.resolver, [""]);
    }

    #[test]
    fn a_card_that_appears_later_is_given_a_client() {
        let mut host = Fake::default();
        let mut net = Net::new("embraos");
        let t = Instant::now();
        assert_eq!(net.tick(&mut host, t).cards, 0);
        // A USB card is plugged in.
        host.cards.push(card("usb0", 7));
        assert_eq!(net.tick(&mut host, t + KEEPER_TICK).cards, 1);
        assert_eq!(host.raised, ["usb0"]);
        assert_eq!(host.started.len(), 1);
        // The next look starts nothing more.
        net.tick(&mut host, t + KEEPER_TICK * 2);
        assert_eq!(host.started.len(), 1);
    }

    #[test]
    fn a_card_that_goes_loses_its_client_and_its_record() {
        let mut host = Fake { cards: vec![card("eth0", 2), card("usb0", 7)], leases: vec![lease("usb0", "192.168.1.42", "192.168.1.1", 107)], ..Fake::default() };
        let mut net = Net::new("embraos");
        let t = Instant::now();
        assert_eq!(net.tick(&mut host, t).leases.len(), 1);
        let pid = host.client_of("usb0").unwrap();
        host.cards.retain(|c| c.name != "usb0");
        let summary = net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!((summary.cards, summary.leases.len()), (1, 0));
        assert_eq!(host.stopped, [pid]);
        assert_eq!(host.forgotten, ["usb0"]);
        assert_eq!(host.resolver.last().map(String::as_str), Some(""), "its resolvers go with it");
        // Put back, it is a new card with a new index and is asked again.
        host.cards.push(card("usb0", 9));
        net.tick(&mut host, t + KEEPER_TICK * 2);
        assert_eq!(host.started.iter().filter(|(c, _, _)| c == "usb0").count(), 2);
    }

    #[test]
    fn a_short_break_renews_in_place_and_a_long_one_asks_again() {
        let mut host = Fake { cards: vec![card("eth0", 2)], leases: vec![lease("eth0", "192.168.1.42", "192.168.1.1", 102)], ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        let pid = host.client_of("eth0").unwrap();
        // A cable pulled for four seconds.
        host.link("eth0", Some(false));
        net.tick(&mut host, t + Duration::from_secs(2));
        host.link("eth0", Some(true));
        net.tick(&mut host, t + Duration::from_secs(6));
        assert_eq!((host.renewed.as_slice(), host.released.as_slice()), ([pid].as_slice(), [].as_slice()));
        // A cable pulled for a minute: the network may be another one.
        host.link("eth0", Some(false));
        net.tick(&mut host, t + Duration::from_secs(8));
        host.link("eth0", Some(true));
        net.tick(&mut host, t + Duration::from_secs(70));
        assert_eq!((host.renewed.as_slice(), host.released.as_slice()), ([pid].as_slice(), [pid].as_slice()));
    }

    #[test]
    fn a_link_that_comes_up_on_a_card_still_asking_starts_its_client_again() {
        // The client takes no signal while it discovers and may be in its
        // pause: a cable plugged in, or a Wi-Fi network joined, is asked
        // through a client that starts now.
        let mut host = Fake { cards: vec![card("eth0", 2)], ..Fake::default() };
        host.link("eth0", Some(false));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        let first = host.client_of("eth0").unwrap();
        host.link("eth0", Some(true));
        net.tick(&mut host, t + Duration::from_secs(40));
        assert!(host.renewed.is_empty() && host.released.is_empty(), "no signal: the client would not take one");
        assert_eq!(host.stopped, [first]);
        let second = host.client_of("eth0").unwrap();
        assert_ne!(second, first);
        // A link that is up from the start, or comes up within the pause of
        // the client's own start, restarts nothing: the client's first
        // discovers are on their way.
        let mut host = Fake { cards: vec![card("eth0", 2)], ..Fake::default() };
        host.link("eth0", Some(false));
        let mut net = Net::new("embraos");
        net.tick(&mut host, t);
        host.link("eth0", Some(true));
        net.tick(&mut host, t + Duration::from_secs(2));
        assert!(host.stopped.is_empty());
        assert_eq!(host.started.len(), 1);
    }

    fn radio(name: &str, index: u32) -> Card {
        Card { kind: Kind::Wifi, ..card(name, index) }
    }

    fn stored_network() -> embra_boot::wifi::Wifi {
        embra_boot::wifi::Wifi { country: None, networks: vec![embra_boot::wifi::WifiNetwork { ssid: b"Home".to_vec(), key: Some("correct horse".into()), hidden: false }] }
    }

    #[test]
    fn a_wifi_card_gets_a_supplicant_and_then_a_dhcp_client_like_any_card() {
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(embra_boot::wifi::Wifi::default()), ..Fake::default() };
        host.link("eth0", Some(false));
        let mut net = Net::new("embraos");
        let t = Instant::now() - Duration::from_secs(4);
        net.tick(&mut host, t);
        assert_eq!(host.raised, ["eth0"], "a Wi-Fi card is brought up by its supplicant: no look waits for a radio's start");
        assert_eq!(host.started.iter().map(|(c, _, _)| c.as_str()).collect::<Vec<_>>(), ["eth0", "wlan0"], "a DHCP client on both");
        assert!(host.supplicants.is_empty(), "the cable may still be coming up");
        // The cable has no link after its seconds: the radio's turn.
        let t = t + LINK_GRACE;
        net.tick(&mut host, t);
        assert_eq!(host.supplicants, ["wlan0"], "the Wi-Fi card alone");
        assert_eq!(host.raised, ["eth0"]);
        // Nothing is stored yet: the card's line says what to do.
        let status = net_lease::parse_status(host.status.last().unwrap());
        assert!(status.iter().find(|s| s.name == "wlan0").unwrap().note.as_deref().unwrap().starts_with("no Wi-Fi network is stored"));
        assert_eq!(status.iter().find(|s| s.name == "eth0").unwrap().note, None);
        // A network is stored and joined: the link comes up, the lease
        // follows, and the card's line has nothing left to say.
        host.new_wifi = Some(stored_network());
        host.link("wlan0", Some(true));
        host.leases = vec![lease("wlan0", "192.168.7.20", "192.168.7.1", 603)];
        net.tick(&mut host, t + Duration::from_secs(8));
        let status = net_lease::parse_status(host.status.last().unwrap());
        assert_eq!(status.iter().find(|s| s.name == "wlan0").unwrap().note, None);
        // The adapter is pulled: its client goes with it.
        host.cards.pop();
        net.tick(&mut host, t + Duration::from_secs(10));
        assert_eq!(host.forgotten, ["wlan0"]);
    }

    #[test]
    fn the_wired_cards_go_first_and_a_wifi_card_is_brought_up_after_them() {
        let supplicants_at = |host: &mut Fake, net: &mut Net, at: Instant| {
            net.tick(host, at);
            host.supplicants.len()
        };
        let t = Instant::now() - Duration::from_secs(60);
        // A cable with a link and no address yet: the radio waits for the
        // lease, since its start would hold the lease's address back.
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        assert_eq!(supplicants_at(&mut host, &mut net, t), 0);
        assert_eq!(supplicants_at(&mut host, &mut net, t + Duration::from_secs(2)), 0);
        host.leases = vec![lease("eth0", "10.0.2.15", "10.0.2.3", 102)];
        assert_eq!(supplicants_at(&mut host, &mut net, t + Duration::from_millis(2100)), 1, "in the look that finds the address");
        // No DHCP server answers the cable: the radio's turn comes all the same.
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        assert_eq!(supplicants_at(&mut host, &mut net, t), 0);
        assert_eq!(supplicants_at(&mut host, &mut net, t + WIRED_FIRST - Duration::from_millis(100)), 0);
        assert_eq!(supplicants_at(&mut host, &mut net, t + WIRED_FIRST), 1);
        // No cable: the link is given its seconds to come up, and no more.
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("eth0", Some(false));
        let mut net = Net::new("embraos");
        assert_eq!(supplicants_at(&mut host, &mut net, t), 0);
        assert_eq!(supplicants_at(&mut host, &mut net, t + LINK_GRACE - Duration::from_millis(100)), 0);
        assert_eq!(supplicants_at(&mut host, &mut net, t + LINK_GRACE), 1);
        // A cable with the operator's address has it from the first look.
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("eth0", Some(true));
        host.new_settings = Some(Settings { statics: vec![fixed("52:54:00:00:00:02", "192.168.1.50/24", Some("192.168.1.1"), &[])], ..Settings::default() });
        let mut net = Net::new("embraos");
        assert_eq!(supplicants_at(&mut host, &mut net, t), 1);
        assert_eq!(host.applied.len(), 1);
        // Its link is still coming up: the address is tried first, in the
        // look that finds the link or once the link had its seconds.
        for (comes_up, tried_at) in [(true, Duration::from_secs(2)), (false, LINK_GRACE)] {
            let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), new_settings: Some(with_an_address(2)), ..Fake::default() };
            host.link("eth0", Some(false));
            let mut net = Net::new("embraos");
            assert_eq!(supplicants_at(&mut host, &mut net, t), 0);
            assert_eq!(supplicants_at(&mut host, &mut net, t + tried_at - Duration::from_millis(100)), 0);
            assert!(host.applied.is_empty());
            host.link("eth0", Some(comes_up));
            assert_eq!(supplicants_at(&mut host, &mut net, t + tried_at), 1);
            assert_eq!(host.applied.len(), 1);
        }
        // The operator's address could not be taken (it answers already):
        // the cable asks for nothing, and nothing is waited for.
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("eth0", Some(true));
        host.answering.push("192.168.1.50".parse().unwrap());
        host.new_settings = Some(Settings { statics: vec![fixed("52:54:00:00:00:02", "192.168.1.50/24", Some("192.168.1.1"), &[])], ..Settings::default() });
        let mut net = Net::new("embraos");
        assert_eq!(supplicants_at(&mut host, &mut net, t), 1);
        assert!(host.applied.is_empty() && host.leases.is_empty());
        // No wired card at all: nothing to go first.
        let mut host = Fake { cards: vec![radio("wlan0", 2)], new_wifi: Some(stored_network()), ..Fake::default() };
        let mut net = Net::new("embraos");
        assert_eq!(supplicants_at(&mut host, &mut net, t), 1);
        assert!(host.raised.is_empty(), "the supplicant raises it");
        // A cable plugged into a machine whose radio runs changes nothing for the radio.
        host.cards.push(card("eth0", 3));
        host.link("eth0", Some(true));
        assert_eq!(supplicants_at(&mut host, &mut net, t + Duration::from_secs(30)), 1);
        assert!(host.stopped.is_empty());
    }

    #[test]
    fn the_boot_waits_longer_when_a_stored_wifi_network_is_the_way_to_an_address() {
        // A Wi-Fi card, a stored network, no cable: the join and the lease
        // are given their time.
        let mut host = Fake { cards: vec![radio("wlan0", 2)], new_wifi: Some(stored_network()), ..Fake::default() };
        let mut pace = Stepped::new();
        let summary = boot(&mut Net::new("embraos"), &mut host, &mut pace);
        assert!(summary.leases.is_empty());
        assert_eq!(pace.slept, WIFI_WAIT);
        // The lease that comes in that time ends the wait.
        let mut host = Fake { cards: vec![radio("wlan0", 2)], new_wifi: Some(stored_network()), arrives: Some((150, lease("wlan0", "192.168.7.20", "192.168.7.1", 602))), ..Fake::default() };
        let mut pace = Stepped::new();
        let summary = boot(&mut Net::new("embraos"), &mut host, &mut pace);
        assert_eq!(summary.leases.len(), 1);
        assert!(pace.slept > BOOT_WAIT && pace.slept < WIFI_WAIT, "{:?}", pace.slept);
        // A wired card with a link: its DHCP server answers in ten seconds or not at all.
        let mut host = Fake { cards: vec![card("eth0", 2), radio("wlan0", 3)], new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("eth0", Some(true));
        let mut pace = Stepped::new();
        boot(&mut Net::new("embraos"), &mut host, &mut pace);
        assert_eq!(pace.slept, BOOT_WAIT);
        // No network is stored: there is nothing to join.
        let mut host = Fake { cards: vec![radio("wlan0", 2)], new_wifi: Some(embra_boot::wifi::Wifi::default()), ..Fake::default() };
        let mut pace = Stepped::new();
        boot(&mut Net::new("embraos"), &mut host, &mut pace);
        assert_eq!(pace.slept, BOOT_WAIT);
    }

    #[test]
    fn the_clock_is_told_when_the_network_arrives_or_returns_and_when_its_servers_change() {
        let mut host = Fake { cards: vec![card("eth0", 2)], ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        let secs = |n: u64| t + Duration::from_secs(n);
        // A card that is still asking: nothing to check the clock through.
        net.tick(&mut host, t);
        net.tick(&mut host, secs(2));
        assert_eq!(net.events(), 0);
        // Its first address: the network has arrived. Once.
        host.leases = vec![lease("eth0", "192.168.1.42", "192.168.1.1", 102)];
        net.tick(&mut host, secs(4));
        assert_eq!(net.events(), 1);
        net.tick(&mut host, secs(6));
        assert_eq!(net.events(), 1, "an address that stays is no news");
        // The cable pulled and put back: the network has returned.
        host.link("eth0", Some(false));
        net.tick(&mut host, secs(8));
        assert_eq!(net.events(), 1, "a link that went is nothing to ask through");
        host.link("eth0", Some(true));
        net.tick(&mut host, secs(10));
        assert_eq!(net.events(), 2);
        // The address lost and given again (another network's lease).
        host.leases.clear();
        net.tick(&mut host, secs(12));
        assert_eq!(net.events(), 2);
        host.leases = vec![lease("eth0", "10.9.0.7", "10.9.0.1", 102)];
        net.tick(&mut host, secs(14));
        assert_eq!(net.events(), 3);
        // The same lease with another resolver (a renewal): no news.
        host.leases = vec![lease("eth0", "10.9.0.7", "10.9.0.2", 102)];
        net.tick(&mut host, secs(15));
        assert_eq!(net.events(), 3);
        // The operator names other time servers; another setting is no news.
        host.new_settings = Some(Settings { time: embra_boot::net_settings::TimeSetting::Servers(vec!["192.168.1.1".into()]), ..Settings::default() });
        net.tick(&mut host, secs(16));
        assert_eq!(net.events(), 4);
        host.new_settings = Some(Settings { time: embra_boot::net_settings::TimeSetting::Servers(vec!["192.168.1.1".into()]), hostname: Some("axiom".into()), ..Settings::default() });
        net.tick(&mut host, secs(18));
        assert_eq!(net.events(), 4);
        host.new_settings = Some(Settings::default());
        net.tick(&mut host, secs(20));
        assert_eq!(net.events(), 5, "back to the automatic servers");
        // A second card gets its address: another network, whose lease may
        // name the time server the first one's could not reach.
        host.cards.push(card("wlan0", 3));
        net.tick(&mut host, secs(22));
        assert_eq!(net.events(), 5);
        host.leases.push(lease("wlan0", "192.168.7.20", "192.168.7.1", 603));
        net.tick(&mut host, secs(24));
        assert_eq!(net.events(), 6);
    }

    #[test]
    fn the_client_is_started_again_when_it_exits() {
        let mut host = Fake { cards: vec![card("eth0", 2)], ..Fake::default() };
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        let first = host.client_of("eth0").unwrap();
        host.exited.push(first);
        // Not at once: a client that cannot run is not started in a loop.
        net.tick(&mut host, t + Duration::from_secs(2));
        assert_eq!(host.started.len(), 1);
        assert!(host.status.last().unwrap().contains("note=the DHCP client is not running"));
        net.tick(&mut host, t + Duration::from_secs(6));
        assert_eq!(host.started.len(), 2);
        assert_ne!(host.client_of("eth0").unwrap(), first);
        assert!(host.status.last().unwrap().contains("note=\n"));
    }

    #[test]
    fn the_resolver_file_follows_the_card_with_the_best_route() {
        let mut host = Fake {
            cards: vec![card("eth0", 2), card("eth1", 3)],
            leases: vec![lease("eth1", "192.168.7.9", "192.168.7.1", 103)],
            ..Fake::default()
        };
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        assert_eq!(host.resolver, ["nameserver 192.168.7.1\n"]);
        // Nothing changed: nothing is written again.
        net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!(host.resolver.len(), 1);
        // The first card gets its lease: its route is the better one, and
        // its resolver alone is in the file.
        host.leases.push(lease("eth0", "192.168.1.42", "192.168.1.1", 102));
        let summary = net.tick(&mut host, t + KEEPER_TICK * 2);
        assert_eq!(summary.leases.iter().map(|l| l.interface.as_str()).collect::<Vec<_>>(), ["eth0", "eth1"]);
        assert_eq!(host.resolver.last().map(String::as_str), Some("nameserver 192.168.1.1\n"));
        // A record of a card that is not there is nobody's.
        host.leases.push(lease("eth9", "10.9.9.9", "10.9.9.1", 1));
        assert_eq!(net.tick(&mut host, t + KEEPER_TICK * 3).leases.len(), 2);
        assert_eq!(host.resolver.last().map(String::as_str), Some("nameserver 192.168.1.1\n"));
    }

    #[test]
    fn a_card_with_an_address_of_its_own_gets_it_and_no_client() {
        // A network without DHCP: the operator gave the card its address.
        let mut settings = Settings::default();
        settings.set_static(fixed("52:54:00:00:00:02", "192.168.1.50/24", Some("192.168.1.1"), &["192.168.1.1"]));
        let mut host = Fake { cards: vec![card("eth0", 2), card("eth1", 3)], new_settings: Some(settings), ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let mut pace = Stepped::new();
        let summary = boot(&mut net, &mut host, &mut pace);
        // The boot goes on at once: the address is the operator's, not a wait.
        assert_eq!(pace.slept, Duration::ZERO);
        assert_eq!(summary.leases.iter().map(|l| (l.interface.as_str(), l.ip.as_str())).collect::<Vec<_>>(), [("eth0", "192.168.1.50")]);
        assert_eq!(host.applied.len(), 1);
        // No DHCP client on that card; the other card asks as ever.
        assert_eq!(host.started.iter().map(|(c, _, _)| c.as_str()).collect::<Vec<_>>(), ["eth1"]);
        assert_eq!(host.resolver.last().map(String::as_str), Some("nameserver 192.168.1.1\n"));
        let status = net_lease::parse_status(host.status.last().unwrap());
        assert_eq!(status.iter().map(|c| (c.name.as_str(), c.mode)).collect::<Vec<_>>(), [("eth0", Mode::Static), ("eth1", Mode::Dhcp)]);
    }

    #[test]
    fn a_setting_made_later_replaces_the_client_and_one_taken_away_brings_it_back() {
        let mut host = Fake { cards: vec![card("eth0", 2)], leases: vec![lease("eth0", "192.168.1.42", "192.168.1.1", 102)], new_settings: Some(Settings::default()), ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        let client = host.client_of("eth0").unwrap();
        // `/network static eth0 …`: the keeper finds the file changed.
        let mut settings = Settings::default();
        settings.set_static(fixed("52:54:00:00:00:02", "10.20.0.5/24", None, &[]));
        host.new_settings = Some(settings.clone());
        let summary = net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!(host.stopped, [client], "the client is stopped");
        assert_eq!(host.forgotten, ["eth0"], "and the card cleared: a stopped client runs no deconfig");
        assert_eq!(summary.leases.iter().map(|l| l.ip.as_str()).collect::<Vec<_>>(), ["10.20.0.5"]);
        // Nothing changed: nothing is done again.
        net.tick(&mut host, t + KEEPER_TICK * 2);
        assert_eq!((host.applied.len(), host.started.len()), (1, 1));
        // Another address for the same card replaces the first.
        settings.set_static(fixed("52:54:00:00:00:02", "10.20.0.6/24", None, &[]));
        host.new_settings = Some(settings);
        let summary = net.tick(&mut host, t + KEEPER_TICK * 3);
        assert_eq!(summary.leases.iter().map(|l| l.ip.as_str()).collect::<Vec<_>>(), ["10.20.0.6"]);
        assert_eq!(host.forgotten.len(), 2);
        // `/network dhcp eth0`: the address goes and a client asks again.
        host.new_settings = Some(Settings::default());
        let summary = net.tick(&mut host, t + KEEPER_TICK * 4);
        assert!(summary.leases.is_empty());
        assert_eq!(host.forgotten.len(), 3);
        assert_eq!(host.started.len(), 2);
    }

    /// What a card's line of the status says besides its state.
    fn note(host: &Fake, card: &str) -> Option<String> {
        net_lease::parse_status(host.status.last().unwrap()).into_iter().find(|s| s.name == card).unwrap().note
    }

    /// The settings of an operator who gave the card at `index` an address.
    fn with_an_address(index: u32) -> Settings {
        let mut settings = Settings::default();
        settings.set_static(fixed(&card("", index).mac, "10.0.2.50/24", Some("10.0.2.1"), &["10.0.2.1"]));
        settings
    }

    #[test]
    fn an_address_that_answers_already_is_asked_for_again_until_it_is_free() {
        let settings = with_an_address(2);
        let mut host = Fake { cards: vec![card("eth0", 2)], new_settings: Some(settings.clone()), answering: vec!["10.0.2.50".parse().unwrap()], ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        assert!(net.tick(&mut host, t).leases.is_empty());
        assert!(host.applied.is_empty());
        assert!(host.started.is_empty(), "nor is DHCP asked on a card the operator configured");
        assert_eq!(note(&host, "eth0").as_deref(), Some("10.0.2.50 already answers on this network; the address is not taken, and is asked for again every minute"));
        // Not at every look, and still in use a minute later.
        net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!(host.asked.len(), 1);
        net.tick(&mut host, t + STATIC_AGAIN);
        assert_eq!((host.asked.len(), host.applied.len()), (2, 0));
        // The other machine is gone.
        host.answering.clear();
        net.tick(&mut host, t + STATIC_AGAIN + KEEPER_TICK);
        assert_eq!(host.asked.len(), 2);
        let summary = net.tick(&mut host, t + STATIC_AGAIN * 2);
        assert_eq!(summary.leases.iter().map(|l| l.ip.as_str()).collect::<Vec<_>>(), ["10.0.2.50"]);
        assert_eq!(note(&host, "eth0"), None);
        // It is the card's: nothing is asked or done again.
        net.tick(&mut host, t + STATIC_AGAIN * 4);
        assert_eq!((host.asked.len(), host.applied.len()), (3, 1));

        // The operator types the same setting again and does not wait for
        // the minute.
        let mut host = Fake { cards: vec![card("eth0", 2)], new_settings: Some(settings.clone()), answering: vec!["10.0.2.50".parse().unwrap()], ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        net.tick(&mut host, t);
        host.answering.clear();
        host.new_settings = Some(settings.clone());
        assert_eq!(net.tick(&mut host, t + KEEPER_TICK).leases.len(), 1);
        host.new_settings = Some(settings);
        net.tick(&mut host, t + KEEPER_TICK * 2);
        assert_eq!((host.asked.len(), host.applied.len()), (2, 1), "an address that stands is left alone");
    }

    /// A lease that was refused is said where the card's address would
    /// stand, for as long as the script's note of it is there.
    #[test]
    fn a_lease_that_was_refused_is_said_at_its_card() {
        let mut host = Fake { cards: vec![card("eth0", 2)], refused: vec![("eth0".into(), "10.0.2.9/1".into())], ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        assert_eq!(note(&host, "eth0").as_deref(), Some("the DHCP server offers 10.0.2.9/1, which no machine can have; it is not taken"));
        host.refused.clear();
        host.leases = vec![lease("eth0", "10.0.2.9", "10.0.2.3", 102)];
        net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!(note(&host, "eth0"), None);
    }

    /// The two programs that stay beside a card, and read what a network
    /// sends for as long as the machine runs, are handed nothing of embrad's.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_programs_beside_a_card_are_handed_none_of_embrads_descriptors() {
        let code = include_str!("net.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        for program in ["Command::new(WPA_SUPPLICANT)", "Command::new(UDHCPC)"] {
            let start = code.split(program).nth(1).and_then(|rest| rest.split(".spawn()").next()).unwrap_or_else(|| panic!("{program}"));
            assert!(start.contains("embra_boot::exec::stdio_alone(&mut command);"), "{program}");
        }
    }

    #[test]
    fn a_wifi_card_gets_the_operators_address_once_it_has_joined() {
        // Its supplicant brings the card up; before that it has no network
        // to ask and takes no route.
        let mut host = Fake { cards: vec![radio("wlan0", 3)], new_settings: Some(with_an_address(3)), new_wifi: Some(stored_network()), ..Fake::default() };
        host.link("wlan0", Some(false));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        for look in 0..40 {
            assert!(net.tick(&mut host, t + KEEPER_TICK * look).leases.is_empty());
        }
        assert_eq!(host.supplicants, ["wlan0"]);
        assert!(host.asked.is_empty() && host.applied.is_empty() && host.started.is_empty());
        host.link("wlan0", Some(true));
        let t = t + KEEPER_TICK * 40;
        assert_eq!(net.tick(&mut host, t).leases.len(), 1);
        assert_eq!((host.asked.len(), host.applied.len(), net.events()), (1, 1, 1));
        // Out of range and back: a card that went down has lost its route,
        // and keeps its address.
        host.link("wlan0", Some(false));
        net.tick(&mut host, t + KEEPER_TICK);
        host.link("wlan0", Some(true));
        assert_eq!(net.tick(&mut host, t + KEEPER_TICK * 2).leases.len(), 1);
        assert_eq!((host.asked.len(), host.applied.len()), (1, 2), "set again, and not asked for: it is this card's");
        assert_eq!(net.events(), 2, "and the clock is told that the network is back");
        assert!(host.forgotten.is_empty());
        // Away for longer: the card may have joined another network, where
        // the address is another machine's.
        let t = t + KEEPER_TICK * 3;
        host.link("wlan0", Some(false));
        net.tick(&mut host, t);
        host.link("wlan0", Some(true));
        host.answering = vec!["10.0.2.50".parse().unwrap()];
        assert!(net.tick(&mut host, t + SHORT_BREAK).leases.is_empty());
        assert_eq!((host.asked.len(), host.applied.len(), host.forgotten.len()), (2, 2, 1), "asked for, with the address off the card");
        assert!(note(&host, "wlan0").unwrap().starts_with("10.0.2.50 already answers on this network"));
    }

    #[test]
    fn a_route_that_could_not_be_added_is_tried_again() {
        let mut host = Fake { cards: vec![card("eth0", 2)], new_settings: Some(with_an_address(2)), routes_refused: 2, ..Fake::default() };
        host.link("eth0", Some(true));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        assert_eq!(net.tick(&mut host, t).leases.len(), 1, "the card has its address meanwhile");
        assert_eq!(note(&host, "eth0").as_deref(), Some("the route could not be set"));
        net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!(host.applied.len(), 1);
        net.tick(&mut host, t + STATIC_AGAIN);
        assert_eq!((host.applied.len(), note(&host, "eth0").is_some()), (2, true));
        net.tick(&mut host, t + STATIC_AGAIN * 2);
        assert_eq!((host.applied.len(), note(&host, "eth0")), (3, None));
        net.tick(&mut host, t + STATIC_AGAIN * 3);
        assert_eq!((host.applied.len(), host.asked.len()), (3, 1));
    }

    #[test]
    fn a_wired_card_without_a_link_gets_its_address_and_its_network_is_asked_later() {
        // The link comes up within its seconds: the network is asked first.
        let new = || {
            let mut host = Fake { cards: vec![card("eth0", 2)], new_settings: Some(with_an_address(2)), ..Fake::default() };
            host.link("eth0", Some(false));
            (host, Net::new("embraos"), Instant::now())
        };
        let (mut host, mut net, t) = new();
        assert!(net.tick(&mut host, t).leases.is_empty());
        host.link("eth0", Some(true));
        assert_eq!(net.tick(&mut host, t + Duration::from_secs(2)).leases.len(), 1);
        assert_eq!((host.asked.len(), host.applied.len()), (1, 1));
        // No cable: the card has its address all the same, and the boot goes on.
        let (mut host, mut net, t) = new();
        net.tick(&mut host, t);
        assert!(net.tick(&mut host, t + LINK_GRACE - Duration::from_millis(100)).leases.is_empty());
        assert_eq!(net.tick(&mut host, t + LINK_GRACE).leases.len(), 1);
        assert_eq!((host.asked.len(), host.applied.len(), net.events()), (0, 1, 1));
        // The cable is plugged in, and another machine has the address.
        host.answering.push("10.0.2.50".parse().unwrap());
        host.link("eth0", Some(true));
        assert!(net.tick(&mut host, t + Duration::from_secs(20)).leases.is_empty(), "it is given back");
        assert_eq!((host.asked.len(), host.applied.len()), (1, 1));
        assert!(note(&host, "eth0").unwrap().contains("already answers"));
        host.answering.clear();
        assert_eq!(net.tick(&mut host, t + Duration::from_secs(20) + STATIC_AGAIN).leases.len(), 1);
        assert_eq!((host.asked.len(), host.applied.len()), (2, 2));
    }

    #[test]
    fn the_machines_name_is_the_operators_then_a_leases_then_embraos() {
        let mut host = Fake { cards: vec![card("eth0", 2)], new_settings: Some(Settings::default()), ..Fake::default() };
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        assert_eq!(host.names, ["embraos"]);
        // The DHCP server assigns a name: the machine takes it.
        let mut assigned = lease("eth0", "192.168.1.42", "192.168.1.1", 102);
        assigned.hostname = Some("node-7".into());
        host.leases.push(assigned);
        net.tick(&mut host, t + KEEPER_TICK);
        assert_eq!(host.names, ["embraos", "node-7"]);
        // Nothing changed: the name is not set again.
        net.tick(&mut host, t + KEEPER_TICK * 2);
        assert_eq!(host.names.len(), 2);
        // The operator's name wins over the lease's.
        host.new_settings = Some(Settings { hostname: Some("axiom".into()), ..Settings::default() });
        net.tick(&mut host, t + KEEPER_TICK * 3);
        assert_eq!(host.names.last().map(String::as_str), Some("axiom"));
        // And taken away, the lease's is back.
        host.new_settings = Some(Settings::default());
        net.tick(&mut host, t + KEEPER_TICK * 4);
        assert_eq!(host.names.last().map(String::as_str), Some("node-7"));
    }

    #[test]
    fn a_dhcp_request_carries_the_operators_name_or_embraos_and_never_a_leases() {
        let mut assigned = lease("eth0", "192.168.1.42", "192.168.1.1", 102);
        assigned.hostname = Some("node-7".into());
        let mut host = Fake { cards: vec![card("eth0", 2)], leases: vec![assigned], new_settings: Some(Settings::default()), ..Fake::default() };
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        // The client that exits is started again under the default name,
        // though the machine is called node-7 by now: a name a lease
        // assigned is not sent back.
        let first = host.client_of("eth0").unwrap();
        host.exited.push(first);
        net.tick(&mut host, t + Duration::from_secs(6));
        assert_eq!(host.started.iter().map(|(_, name, _)| name.as_str()).collect::<Vec<_>>(), ["embraos", "embraos"]);
        // With a name of the operator's, a card that appears asks under it.
        host.new_settings = Some(Settings { hostname: Some("axiom".into()), ..Settings::default() });
        host.cards.push(card("eth1", 3));
        net.tick(&mut host, t + Duration::from_secs(8));
        assert_eq!(host.started.last().map(|(c, name, _)| (c.as_str(), name.as_str())), Some(("eth1", "axiom")));
    }

    /// An address the operator set stands on a card without its cable too,
    /// once the card had its time to find a link. No time server is reached
    /// over it, and the boot asks none; the link has the time of that
    /// question to come up in, since a slow one is there a moment later.
    #[test]
    fn a_static_address_without_a_cable_is_no_network_to_ask_over() {
        let mut host = Fake { cards: vec![card("eth0", 2)], new_settings: Some(with_an_address(2)), ..Fake::default() };
        host.link("eth0", Some(false));
        let mut net = Net::new("embraos");
        let t = Instant::now();
        net.tick(&mut host, t);
        let summary = net.tick(&mut host, t + LINK_GRACE);
        assert_eq!((summary.leases.len(), summary.any_link, summary.no_link), (1, false, true));
        assert_eq!(crate::clock::network_missing(summary.cards, summary.leases.len(), summary.any_link, summary.no_link), Some("no network card has a link"));
        let wait = crate::clock::FETCH_WAIT;
        let mut pace = Stepped { now: t, slept: Duration::ZERO };
        assert!(!a_link_comes_up(&mut host, &mut pace, wait));
        assert_eq!(pace.slept, wait);
        host.link("eth0", Some(true));
        let mut pace = Stepped { now: t, slept: Duration::ZERO };
        assert!(a_link_comes_up(&mut host, &mut pace, wait) && pace.slept.is_zero(), "it goes on at the link");
        assert!(!net.tick(&mut host, t + LINK_GRACE + KEEPER_TICK).no_link);
    }

    #[test]
    fn the_status_says_each_cards_link() {
        let mut host = Fake { cards: vec![card("eth0", 2), card("eth1", 3)], ..Fake::default() };
        host.link("eth1", Some(true));
        let mut net = Net::new("embraos");
        let summary = net.tick(&mut host, Instant::now());
        assert!(summary.any_link && !summary.no_link);
        let status = net_lease::parse_status(host.status.last().unwrap());
        assert_eq!(status.iter().map(|c| (c.name.as_str(), c.link)).collect::<Vec<_>>(), [("eth0", None), ("eth1", Some(true))]);
    }
}
