//! The clock: at boot, and while the machine runs.
//!
//! The kernel takes the time from the machine's hardware clock (the CMOS
//! clock on x86, read as UTC; a hypervisor's own on a VM), and until this
//! module nothing in the OS corrected it. A board whose clock battery ran
//! down boots at its firmware's default date — 2018-01-01 on the bare-metal
//! rig of 2026-11-11 — every certificate is then "not valid yet", and a
//! first boot dates the OS's own certificate authority from that clock.
//!
//! Two steps before any service, and a third beside the services:
//!
//! 1. The floor ([`apply_floor`], first thing in `main`). A clock earlier
//!    than the image's build time (`BUILT` in `/etc/embraos-release`) has
//!    certainly lost its time. It resumes from the last time this machine
//!    saved ([`save`]: STATE's `last-known-time`), or from the build time
//!    on a machine that never saved one. It needs no network and is said
//!    on both consoles; it makes the clock sane, not right.
//! 2. The fetch ([`sync_at_boot`], after the network is up and before a
//!    maintenance job, the database and the trust service, which makes the
//!    CA on a first boot). An SNTP exchange (RFC 4330) with the servers
//!    [`targets`] names, in order: the kernel line's
//!    (`embra.ntp=<host>[:<port>]`, for that boot; `embra.ntp=off` asks
//!    nobody), else the operator's (`/network time`, which can be `off`
//!    too), else two of the time servers the DHCP leases name and then
//!    [`DEFAULT_TIME_SERVER`]. The boot waits [`FETCH_WAIT`] at most, and
//!    as long before it for the link of a card whose address the operator
//!    set (`net::a_link_within`). An answer sets the clock, and the hardware clock when that was a second
//!    or more off, so the next boot starts right without a network.
//! 3. The checks while the services run ([`keep_checked`], a thread of its
//!    own): the same servers are asked again every hour, a quarter of an
//!    hour after a check that came to nothing or an answer more than a
//!    quarter of a second off, and at once when the network tells of a new
//!    address, a link that returned or other servers. Less than half a
//!    second is slewed, so no timestamp steps backwards; more is stepped,
//!    and the hardware clock written. Once a time server has set the clock
//!    in a boot, an answer more than a quarter of an hour away from it is
//!    recorded and not applied; a boot that got no answer takes its first
//!    one whole.
//!
//! The outcome is `/run/embra/clock-status` (`embra_boot::clock`): the
//! banner names a clock that step 1 moved and no time server confirmed
//! ([`banner_lines`]), and the brain reads the record for a certificate
//! date error's hint.
//!
//! What also runs beside the services is the save ([`keep_saved`]): the
//! clock written to STATE every [`SAVE_EVERY`] and once more at a stop,
//! so that a board whose clock battery is dead and which boots without a
//! network starts where it left off, behind by as long as it was off, and
//! not at the image's build time again.
//!
//! The saved time is used only when the hardware clock reads earlier than
//! the build time. A hardware clock at or after it is taken as it is,
//! whatever was saved: the operator who sets the firmware's date is never
//! overruled by a file, and a save made from a wrong clock heals at the
//! next boot with a right one.
//!
//! PID 1 only. In development embrad never touches the host's clock: the
//! machine is behind [`Machine`], and the tests pass a stand-in.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use embra_boot::clock::{format_utc, Check, CivilTime, ClockStatus, Rtc, Sync};
use embra_boot::net_lease::Lease;
use embra_boot::net_settings::TimeSetting;
use embra_boot::TimeServer;
use tracing::{info, warn};

pub use embra_boot::clock::DEFAULT_TIME_SERVER;

/// How long the boot waits for the time, the name lookup included. An
/// answer takes a fraction of a second; the wait is spent only when nothing
/// answers.
pub const FETCH_WAIT: Duration = Duration::from_secs(5);

/// How long one address has to answer before the next is asked.
const REPLY_WAIT: Duration = Duration::from_millis(1500);

/// How many of a name's addresses are asked, one request each: the boot
/// sends three packets at most.
const MAX_ADDRESSES: usize = 3;

/// The hardware clock keeps whole seconds: a clock that was less than this
/// far off is not worth a write.
const RTC_WRITE_FROM_SECONDS: f64 = 1.0;

/// The hardware clock, as devtmpfs names the first one.
const RTC_DEVICE: &str = "/dev/rtc0";

/// How often the clock is saved to STATE while the services run: what a
/// power cut can cost a board that then boots without a network.
pub const SAVE_EVERY: Duration = Duration::from_secs(60);

/// A time: seconds after the epoch, and nanoseconds into the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

impl Timestamp {
    pub fn from_system(t: SystemTime) -> Timestamp {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => Timestamp { secs: d.as_secs() as i64, nanos: d.subsec_nanos() },
            // Before 1970: the seconds count down, the nanoseconds still up.
            Err(e) => {
                let d = e.duration();
                match d.subsec_nanos() {
                    0 => Timestamp { secs: -(d.as_secs() as i64), nanos: 0 },
                    n => Timestamp { secs: -(d.as_secs() as i64) - 1, nanos: 1_000_000_000 - n },
                }
            }
        }
    }

    pub fn plus(self, d: Duration) -> Timestamp {
        let nanos = u64::from(self.nanos) + u64::from(d.subsec_nanos());
        Timestamp { secs: self.secs + d.as_secs() as i64 + (nanos / 1_000_000_000) as i64, nanos: (nanos % 1_000_000_000) as u32 }
    }

    /// `self` minus `earlier`, in seconds.
    pub fn seconds_since(self, earlier: Timestamp) -> f64 {
        (self.secs - earlier.secs) as f64 + (f64::from(self.nanos) - f64::from(earlier.nanos)) / 1e9
    }
}

/// What this module asks of the machine: its clock and its hardware clock.
pub trait Machine {
    fn now(&self) -> Timestamp;
    fn set(&self, to: Timestamp) -> io::Result<()>;
    /// Set the hardware clock to `unix_secs`, in UTC.
    fn write_rtc(&self, unix_secs: i64) -> Rtc;
    /// Run the clock a little fast or slow until it has gained `seconds`
    /// (lost them, when negative): no reading ever goes backwards.
    fn slew(&self, seconds: f64) -> io::Result<()>;
}

/// The machine embrad is PID 1 of.
pub struct ThisMachine;

impl Machine for ThisMachine {
    fn now(&self) -> Timestamp {
        Timestamp::from_system(SystemTime::now())
    }

    #[cfg(target_os = "linux")]
    fn set(&self, to: Timestamp) -> io::Result<()> {
        // SAFETY: a timespec is plain integers, and all zeroes is one (a
        // literal would not build where libc pads the struct).
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        // The fields' own types, unnamed, so the assignment builds against
        // either C library (the libc crate marks `time_t` deprecated for musl).
        ts.tv_sec = to.secs as _;
        ts.tv_nsec = to.nanos as _;
        // SAFETY: clock_settime(2) reads the timespec it is handed and
        // nothing else; a refusal is its return value.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(not(target_os = "linux"))]
    fn set(&self, _to: Timestamp) -> io::Result<()> {
        Err(io::Error::other("the clock is set on Linux only"))
    }

    #[cfg(target_os = "linux")]
    fn slew(&self, seconds: f64) -> io::Result<()> {
        // SAFETY: a timex is plain integers, and all zeroes is one.
        let mut tx: libc::timex = unsafe { std::mem::zeroed() };
        // The single-shot offset is adjtime(3)'s: the kernel works it off at
        // 500 microseconds a second and puts no cap on the amount.
        tx.modes = libc::ADJ_OFFSET_SINGLESHOT;
        tx.offset = (seconds * 1e6) as _;
        // SAFETY: adjtimex(2) reads and writes the timex it is handed; its
        // return is the clock's state, and -1 alone is a failure.
        if unsafe { libc::adjtimex(&mut tx) } == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    #[cfg(not(target_os = "linux"))]
    fn slew(&self, _seconds: f64) -> io::Result<()> {
        Err(io::Error::other("the clock is slewed on Linux only"))
    }

    #[cfg(target_os = "linux")]
    fn write_rtc(&self, unix_secs: i64) -> Rtc {
        use std::os::unix::io::AsRawFd;
        let device = match std::fs::File::open(RTC_DEVICE) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Rtc::Absent,
            Err(e) => return Rtc::Failed(format!("{RTC_DEVICE}: {e}")),
        };
        let fields = rtc_fields(unix_secs);
        // SAFETY: RTC_SET_TIME reads one `struct rtc_time` from the pointer,
        // which `RtcTime` is, field for field; the descriptor is open.
        if unsafe { libc::ioctl(device.as_raw_fd(), RTC_SET_TIME as _, &fields) } == 0 {
            Rtc::Written
        } else {
            Rtc::Failed(format!("{RTC_DEVICE}: {}", io::Error::last_os_error()))
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn write_rtc(&self, _unix_secs: i64) -> Rtc {
        Rtc::Absent
    }
}

/// `struct rtc_time` of `<linux/rtc.h>`: nine `int`s, the first six read by
/// every driver.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RtcTime {
    tm_sec: libc::c_int,
    tm_min: libc::c_int,
    tm_hour: libc::c_int,
    tm_mday: libc::c_int,
    /// 0 to 11.
    tm_mon: libc::c_int,
    /// Years since 1900.
    tm_year: libc::c_int,
    tm_wday: libc::c_int,
    tm_yday: libc::c_int,
    tm_isdst: libc::c_int,
}

/// `RTC_SET_TIME`, `_IOW('p', 0x0a, struct rtc_time)` as x86_64 and aarch64
/// encode an ioctl; `libc` carries none of the RTC ioctls.
const RTC_SET_TIME: libc::c_ulong = 0x4024_700a;

/// The hardware clock's fields for a time, in UTC: the kernel reads the
/// clock back as UTC at the next boot.
fn rtc_fields(unix_secs: i64) -> RtcTime {
    let t = CivilTime::from_unix(unix_secs);
    RtcTime {
        tm_sec: t.second as libc::c_int,
        tm_min: t.minute as libc::c_int,
        tm_hour: t.hour as libc::c_int,
        tm_mday: t.day as libc::c_int,
        tm_mon: t.month as libc::c_int - 1,
        tm_year: (t.year - 1900) as libc::c_int,
        tm_wday: t.weekday() as libc::c_int,
        tm_yday: t.day_of_year() as libc::c_int,
        tm_isdst: 0,
    }
}

/// What step 1 made of a hardware clock that had lost its time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Floored {
    /// What the hardware clock read.
    pub was: i64,
    /// The saved time the clock resumed from; `None` when it was set to
    /// the build time (nothing saved, or nothing later than the build).
    pub resumed_from: Option<i64>,
}

/// Step 1. A clock earlier than the image's build time cannot be right: it
/// resumes from `saved`, the last time this machine saved, when that is
/// later than the build time, and from the build time otherwise. `None`
/// when the clock is not earlier (a saved time is not looked at then), when
/// the release stamp gave no build time, or when the clock could not be set
/// (said in the log).
pub fn apply_floor(machine: &impl Machine, built: Option<i64>, saved: Option<i64>) -> Option<Floored> {
    let built = built?;
    let was = machine.now().secs;
    if was >= built {
        return None;
    }
    let resumed_from = saved.filter(|s| *s > built);
    let floor = resumed_from.unwrap_or(built);
    match machine.set(Timestamp { secs: floor, nanos: 0 }) {
        Ok(()) => {
            match resumed_from {
                Some(saved) => warn!(
                    "clock: the hardware clock read {}, earlier than this image was built: the clock resumes from the last time this machine saved, {}, until a time server answers",
                    format_utc(was),
                    format_utc(saved)
                ),
                None => warn!(
                    "clock: the hardware clock read {}, earlier than this image was built: the clock is set to the build time, {}, until a time server answers",
                    format_utc(was),
                    format_utc(built)
                ),
            }
            Some(Floored { was, resumed_from })
        }
        Err(e) => {
            warn!("clock: the hardware clock read {}, earlier than this image was built ({}), and the clock could not be set: {e}", format_utc(was), format_utc(built));
            None
        }
    }
}

/// The clock, saved for a boot that finds the hardware clock without its
/// time. Never a clock earlier than the build time, which is no time worth
/// resuming from. `Ok(None)` when nothing was written for that reason.
pub fn save(machine: &impl Machine, built: Option<i64>, path: &std::path::Path) -> io::Result<Option<i64>> {
    let now = machine.now().secs;
    if built.is_some_and(|b| now < b) {
        return Ok(None);
    }
    embra_boot::clock::write_saved_time(path, now).map(|()| Some(now))
}

/// [`save`] to STATE, as PID 1 does it: a failure is one line in the log
/// the first time and silence after, since the next minute tries again.
pub fn save_to_state(built: Option<i64>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static FAILED: AtomicBool = AtomicBool::new(false);
    // One save at a time: the minute's save and the one at a restart write
    // through the same temporary file.
    static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = SAVING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match save(&ThisMachine, built, std::path::Path::new(embra_boot::clock::LAST_KNOWN_PATH)) {
        Ok(_) => FAILED.store(false, Ordering::Relaxed),
        Err(e) => {
            if !FAILED.swap(true, Ordering::Relaxed) {
                warn!("clock: the time could not be saved to {}: {e}", embra_boot::clock::LAST_KNOWN_PATH);
            }
        }
    }
}

/// The save while the services run: every [`SAVE_EVERY`], off the
/// runtime's own threads (the write is synced). It ends with the runtime.
pub async fn keep_saved(built: Option<i64>) {
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + SAVE_EVERY, SAVE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let _ = tokio::task::spawn_blocking(move || save_to_state(built)).await;
    }
}

/// SNTP (RFC 4330): the request, and what is made of an answer.
pub(crate) mod sntp {
    use super::Timestamp;
    use std::fmt;

    /// An NTP packet without extensions.
    pub const PACKET: usize = 48;
    /// Leap indicator 0, version 4, mode 3 (client).
    const CLIENT_V4: u8 = 0x23;
    const MODE_SERVER: u8 = 4;
    /// Seconds from 1900-01-01, where NTP counts from, to the epoch.
    const NTP_TO_UNIX: i64 = 2_208_988_800;

    /// The request: the header byte and a nonce where the transmit time
    /// goes. Nothing of this machine is in it, its clock included (RFC 4330
    /// lets a client send any value there; the server returns it as the
    /// answer's origin, which is how an answer is told from a stray packet).
    pub fn request(nonce: u64) -> [u8; PACKET] {
        let mut packet = [0u8; PACKET];
        packet[0] = CLIENT_V4;
        packet[40..48].copy_from_slice(&nonce.to_be_bytes());
        packet
    }

    /// Why a packet set no clock.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Refusal {
        /// Not an answer to this request: left alone, the wait goes on.
        NotOurs(&'static str),
        /// Stratum 0: the server declines, with its four-letter code
        /// (`RATE`, `DENY`, `RSTR`). No other address is asked this boot.
        Kiss(String),
        /// Leap indicator 3: the server's own clock is not synchronized.
        Unsynchronized,
        Stratum(u8),
        NoTime,
    }

    impl fmt::Display for Refusal {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Refusal::NotOurs(why) => write!(f, "a packet that is {why}"),
                Refusal::Kiss(code) => write!(f, "the server declined the request (kiss code {code})"),
                Refusal::Unsynchronized => f.write_str("the server says its own clock is not synchronized"),
                Refusal::Stratum(n) => write!(f, "the server's stratum is {n}, which no synchronized server has"),
                Refusal::NoTime => f.write_str("the server's answer carries no time"),
            }
        }
    }

    /// The two times of an answer that matter, by the server's clock.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Reply {
        pub stratum: u8,
        /// When the request arrived.
        pub receive: Timestamp,
        /// When the answer left.
        pub transmit: Timestamp,
    }

    /// NTP seconds and fraction as a time. NTP's 32-bit seconds wrap in
    /// 2036; RFC 4330 §3 tells the eras apart by the top bit: set, the time
    /// is before the wrap (1968 to 2036), clear, after it (2036 to 2104).
    pub fn unix_from_ntp(seconds: u32, fraction: u32) -> Timestamp {
        let since_1900 = if seconds & 0x8000_0000 != 0 { i64::from(seconds) } else { i64::from(seconds) + (1 << 32) };
        Timestamp { secs: since_1900 - NTP_TO_UNIX, nanos: ((u64::from(fraction) * 1_000_000_000) >> 32) as u32 }
    }

    pub fn parse(packet: &[u8], nonce: u64) -> Result<Reply, Refusal> {
        if packet.len() < PACKET {
            return Err(Refusal::NotOurs("shorter than an NTP packet"));
        }
        let (leap, version, mode) = (packet[0] >> 6, (packet[0] >> 3) & 7, packet[0] & 7);
        if mode != MODE_SERVER || !(3..=4).contains(&version) {
            return Err(Refusal::NotOurs("not a server's answer"));
        }
        if packet[24..32] != nonce.to_be_bytes() {
            return Err(Refusal::NotOurs("not an answer to this request"));
        }
        let word = |at: usize| u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]]);
        let stratum = packet[1];
        if stratum == 0 {
            let code = packet[12..16].iter().map(|&b| if b.is_ascii_graphic() { char::from(b) } else { '?' }).collect();
            return Err(Refusal::Kiss(code));
        }
        if leap == 3 {
            return Err(Refusal::Unsynchronized);
        }
        if stratum > 15 {
            return Err(Refusal::Stratum(stratum));
        }
        if (word(40), word(44)) == (0, 0) {
            return Err(Refusal::NoTime);
        }
        Ok(Reply { stratum, receive: unix_from_ntp(word(32), word(36)), transmit: unix_from_ntp(word(40), word(44)) })
    }
}

/// A server's time, and when on this machine's own steady clock it held.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// The server's time at `at`.
    pub time: Timestamp,
    pub at: Instant,
    pub address: SocketAddr,
    pub stratum: u8,
    pub round_trip: Duration,
}

/// The server's time at the moment its answer arrived: its transmit time
/// plus the way back, taken as half of the round trip that the server did
/// not spend holding the request. The round trip is measured on the steady
/// clock, so the clock being corrected plays no part in it.
fn sample(reply: sntp::Reply, sent: Instant, at: Instant, address: SocketAddr) -> Sample {
    let round_trip = at.saturating_duration_since(sent);
    let held = reply.transmit.seconds_since(reply.receive).clamp(0.0, round_trip.as_secs_f64());
    let way_back = Duration::from_secs_f64((round_trip.as_secs_f64() - held) / 2.0);
    Sample { time: reply.transmit.plus(way_back), at, address, stratum: reply.stratum, round_trip }
}

/// A wait as a line names it, to two digits: `5 s`, `1.5 s`, `0.2 s`. The
/// boot asks each server inside what is left of its one wait, so the wait a
/// line names can be nanoseconds short of the round figure, and a float of
/// it prints every digit of that (`4.9999995 s`).
fn seconds(wait: Duration) -> String {
    let nanos = wait.as_nanos();
    // The place of the second digit, and the wait rounded to it.
    let mut place = 1u128;
    while nanos / place >= 100 {
        place *= 10;
    }
    let rounded = (nanos + place / 2) / place * place;
    let (whole, fraction) = (rounded / 1_000_000_000, rounded % 1_000_000_000);
    if fraction == 0 {
        return format!("{whole} s");
    }
    let fraction = format!("{fraction:09}");
    format!("{whole}.{} s", fraction.trim_end_matches('0'))
}

/// An exchange that set no clock: why, and whether another address may be
/// asked (`stop`: a kiss-of-death, the server's word to stay away).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Miss {
    pub(crate) reason: String,
    pub(crate) stop: bool,
}

impl Miss {
    fn next(reason: impl Into<String>) -> Miss {
        Miss { reason: reason.into(), stop: false }
    }
}

/// A nonce nobody off the path can guess. std seeds every `RandomState`
/// from the kernel's random source; no file is read.
fn nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

/// One request to one address, and its answer within `wait`. The socket is
/// connected, so the kernel passes up packets from that address alone, and
/// a packet that does not carry the nonce is left alone.
fn exchange(address: SocketAddr, wait: Duration, nonce: u64) -> Result<Sample, Miss> {
    let local: SocketAddr = if address.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
    let socket = UdpSocket::bind(local).map_err(|e| Miss::next(format!("no socket: {e}")))?;
    socket.connect(address).map_err(|e| Miss::next(e.to_string()))?;
    let sent = Instant::now();
    socket.send(&sntp::request(nonce)).map_err(|e| Miss::next(e.to_string()))?;
    let deadline = sent + wait;
    let no_answer = || Miss::next(format!("no answer within {}", seconds(wait)));
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(no_answer());
        }
        socket.set_read_timeout(Some(left)).map_err(|e| Miss::next(e.to_string()))?;
        let mut buf = [0u8; 512];
        match socket.recv(&mut buf) {
            Ok(n) => {
                let at = Instant::now();
                match sntp::parse(&buf[..n], nonce) {
                    Ok(reply) => return Ok(sample(reply, sent, at, address)),
                    Err(sntp::Refusal::NotOurs(_)) => continue,
                    Err(refusal @ sntp::Refusal::Kiss(_)) => return Err(Miss { reason: refusal.to_string(), stop: true }),
                    Err(refusal) => return Err(Miss::next(refusal.to_string())),
                }
            }
            // None of these is the wait's end: the deadline above says
            // that. A signal that reaches this thread ends a receive that
            // has a timeout, with a handler or without one, and the kernel
            // never restarts it (signal(7)); a child of PID 1 that exits is
            // enough to wake a thread. And a receive that was woken so near
            // its end reports its timeout a fraction of a millisecond early
            // (199.3 ms of 200 on Linux 6.8).
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => continue,
            // A port nobody listens on answers with an ICMP error.
            Err(e) => return Err(Miss::next(e.to_string())),
        }
    }
}

/// The name's addresses, IPv4 first (the lease is IPv4), asked one after
/// the other until one answers.
fn fetch(host: &str, port: u16, reply_wait: Duration) -> Result<Sample, Miss> {
    let mut addresses: Vec<SocketAddr> = (host, port).to_socket_addrs().map_err(|e| Miss::next(format!("the name could not be resolved: {e}")))?.collect();
    addresses.sort_by_key(|a| !a.is_ipv4());
    addresses.dedup();
    addresses.truncate(MAX_ADDRESSES);
    let mut last = Miss::next("the name resolved to no address");
    for address in addresses {
        match exchange(address, reply_wait, nonce()) {
            Ok(sample) => return Ok(sample),
            Err(miss) => {
                last = Miss { reason: format!("{address}: {}", miss.reason), stop: miss.stop };
                if miss.stop {
                    break;
                }
            }
        }
    }
    Err(last)
}

/// [`fetch`] with the boot's patience. The lookup has the resolver's own
/// timeouts, longer than `wait`, so it runs on a thread of its own: past
/// `wait` the boot goes on, and a late answer sets nothing.
fn fetch_within(host: &str, port: u16, wait: Duration) -> Result<Sample, String> {
    ask_within(host, port, wait).map_err(|miss| miss.reason)
}

/// [`fetch_within`] that keeps the kiss-of-death apart from a plain miss.
pub(crate) fn ask_within(host: &str, port: u16, wait: Duration) -> Result<Sample, Miss> {
    let (tx, rx) = std::sync::mpsc::channel();
    let name = host.to_string();
    let spawned = std::thread::Builder::new().name("clock-fetch".into()).spawn(move || {
        let _ = tx.send(fetch(&name, port, REPLY_WAIT));
    });
    if let Err(e) = spawned {
        return Err(Miss::next(format!("no thread for the request: {e}")));
    }
    match rx.recv_timeout(wait) {
        Ok(result) => result,
        Err(_) => Err(Miss::next(format!("no answer within {}", seconds(wait)))),
    }
}

/// Why the network cannot carry the request, before it is tried: the
/// machine has no network card, none of its cards has a link, or none has an
/// address yet (`net::Summary`). An address the operator set stands on a
/// card without its cable too, so the links are asked first: `no_link` is
/// that every card is known to have none. `None` when the request is worth
/// its wait.
pub fn network_missing(cards: usize, addresses: usize, any_link: bool, no_link: bool) -> Option<&'static str> {
    if cards == 0 {
        return Some("no network card was found");
    }
    if no_link {
        return Some("no network card has a link");
    }
    if addresses == 0 {
        return Some(if any_link { "no network card has an address yet" } else { "no network card has a link" });
    }
    None
}

/// What a fetch came to, applied: the clock set from a sample that is not
/// earlier than the image's build time, the hardware clock after it.
fn apply(machine: &impl Machine, server: &str, fetched: Result<Sample, String>, floored: Option<Floored>, built: Option<i64>) -> ClockStatus {
    let floored_from = floored.map(|f| f.was);
    let resumed_from = floored.and_then(|f| f.resumed_from);
    let failed = |reason: String| {
        let now = machine.now().secs;
        let guess = match floored {
            Some(Floored { resumed_from: Some(_), .. }) => " (it resumed from the last time this machine saved, not the real time)",
            Some(_) => " (the image's build time, not the real time)",
            None => "",
        };
        warn!("clock: no time from {server}: {reason}; the clock stays at {}{guess}", format_utc(now));
        ClockStatus { floored_from, built, resumed_from, sync: Sync::Failed { server: server.to_string(), reason }, rtc: Rtc::Unchanged, checked: None, missed: None }
    };
    let sample = match fetched {
        Ok(sample) => sample,
        Err(reason) => return failed(reason),
    };
    let time = sample.time.plus(sample.at.elapsed());
    if let Some(built) = built
        && time.secs < built
    {
        return failed(format!("{} answered {}, earlier than this image was built", sample.address, format_utc(time.secs)));
    }
    let before = machine.now();
    if let Err(e) = machine.set(time) {
        return failed(format!("{} answered and the clock could not be set: {e}", sample.address));
    }
    let offset = time.seconds_since(before);
    let rtc = if floored_from.is_some() || offset.abs() >= RTC_WRITE_FROM_SECONDS { machine.write_rtc(time.secs) } else { Rtc::Unchanged };
    let hardware = match &rtc {
        Rtc::Written => "; the hardware clock is set from it".to_string(),
        Rtc::Unchanged => String::new(),
        Rtc::Absent => "; this machine has no hardware clock to set".to_string(),
        Rtc::Failed(e) => format!("; the hardware clock could not be set ({e})"),
    };
    info!(
        "clock: {} from {server} ({}, stratum {}, {:.0} ms away), corrected by {offset:+.3} s{hardware}",
        format_utc(time.secs),
        sample.address,
        sample.stratum,
        sample.round_trip.as_secs_f64() * 1000.0
    );
    ClockStatus { floored_from, built, resumed_from, sync: Sync::Synchronized { server: server.to_string(), address: sample.address.to_string(), offset, stratum: sample.stratum }, rtc, checked: None, missed: None }
}

/// A time server to ask: how it is named in a line for the operator, its
/// host and port, and where its name came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub named: String,
    pub host: String,
    pub port: u16,
    /// `kernel line`, `operator`, `dhcp` or `default`.
    pub source: &'static str,
}

impl Target {
    /// A server written as `host` or `host:port`.
    fn of(text: &str, source: &'static str) -> Target {
        match text.rsplit_once(':').and_then(|(h, p)| p.parse::<u16>().ok().map(|p| (h, p))) {
            Some((host, port)) if port != TimeServer::NTP_PORT => Target { named: text.to_string(), host: host.to_string(), port, source },
            Some((host, port)) => Target { named: host.to_string(), host: host.to_string(), port, source },
            None => Target { named: text.to_string(), host: text.to_string(), port: TimeServer::NTP_PORT, source },
        }
    }
}

/// The kernel line's `embra.ntp=`, owned: the keeper's thread outlives the
/// line it was read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kernel {
    /// No knob on the line.
    Unset,
    Off,
    Named(String, u16),
}

impl From<TimeServer<'_>> for Kernel {
    fn from(server: TimeServer<'_>) -> Kernel {
        match server {
            TimeServer::Default => Kernel::Unset,
            TimeServer::Off => Kernel::Off,
            TimeServer::Named { host, port } => Kernel::Named(host.to_string(), port),
        }
    }
}

/// How many of a lease's time servers are asked before the default.
const LEASE_SERVERS: usize = 2;

/// Whom to ask, in order; `None` when nobody is to be asked. The kernel
/// line decides for its boot; else the operator's servers and no other; else
/// the time servers the DHCP leases name (a network that blocks outside
/// time servers announces its own) and then the default.
pub fn targets(kernel: &Kernel, setting: &TimeSetting, leases: &[Lease]) -> Option<Vec<Target>> {
    match kernel {
        Kernel::Off => return None,
        Kernel::Named(host, port) => {
            let named = if *port == TimeServer::NTP_PORT { host.clone() } else { format!("{host}:{port}") };
            return Some(vec![Target { named, host: host.clone(), port: *port, source: "kernel line" }]);
        }
        Kernel::Unset => {}
    }
    match setting {
        TimeSetting::Off => None,
        TimeSetting::Servers(servers) => Some(servers.iter().map(|s| Target::of(s, "operator")).collect()),
        TimeSetting::Default => {
            let mut list: Vec<Target> = Vec::new();
            for server in leases.iter().flat_map(|l| l.ntp.iter()) {
                if list.len() < LEASE_SERVERS && !list.iter().any(|t| t.host == *server) {
                    list.push(Target::of(server, "dhcp"));
                }
            }
            list.push(Target::of(DEFAULT_TIME_SERVER, "default"));
            Some(list)
        }
    }
}

/// Whom the clock asks ([`targets`]), from the operator's settings as they
/// stand; `Err` is why nobody is asked: the choice is not known, and it may
/// be `off`. That is so of a file that cannot be read and of one whose line
/// about the time says nothing that can be used. The kernel line's choice
/// stands above both.
pub fn whom_to_ask(kernel: &Kernel, settings: &std::path::Path, leases: &[embra_boot::net_lease::Lease]) -> Result<Option<Vec<Target>>, String> {
    if *kernel != Kernel::Unset {
        return Ok(targets(kernel, &TimeSetting::Default, leases));
    }
    match embra_boot::net_settings::read(settings) {
        Err(e) => Err(format!("the network's settings could not be read ({e}), and they may name other servers or none")),
        Ok((stored, refused)) => match refused.iter().find(|line| line.starts_with("time=")) {
            Some(line) => Err(format!("a line of the network's settings was not accepted ({line}), and it may name other servers or none")),
            None => Ok(targets(kernel, &stored.time, leases)),
        },
    }
}

/// Step 2. The time from a time server, applied to the clock and, when
/// that was a second or more off, to the hardware clock. Each server of the
/// list is asked in turn inside the boot's one wait; a lease's server is one
/// address and has that address's wait ([`REPLY_WAIT`]) and no more, so the
/// default still gets its turn. The first answer sets the clock. `network_missing` is why no request can leave, when that
/// is already known. Never an error: a boot without the time goes on, with
/// the reason in the record this returns.
pub fn sync_at_boot_from(machine: &impl Machine, targets: Option<&[Target]>, floored: Option<Floored>, built: Option<i64>, network_missing: Option<&str>) -> ClockStatus {
    let Some(targets) = targets.filter(|t| !t.is_empty()) else {
        info!("clock: no time server is asked (embra.ntp=off, or /network time off); the clock reads {}", format_utc(machine.now().secs));
        return ClockStatus { floored_from: floored.map(|f| f.was), built, resumed_from: floored.and_then(|f| f.resumed_from), sync: Sync::Off, rtc: Rtc::Unchanged, checked: None, missed: None };
    };
    let names = targets.iter().map(|t| t.named.as_str()).collect::<Vec<_>>().join(", ");
    if let Some(why) = network_missing {
        return apply(machine, &names, Err(why.to_string()), floored, built);
    }
    let started = Instant::now();
    let mut reasons = Vec::new();
    for target in targets {
        let left = FETCH_WAIT.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        match fetch_within(&target.host, target.port, left) {
            Ok(sample) => return apply(machine, &target.named, Ok(sample), floored, built),
            Err(reason) => reasons.push(named_reason(target, targets.len(), reason)),
        }
    }
    apply(machine, &names, Err(reasons.join("; ")), floored, built)
}

/// Why one server of a list gave no time, with the server's name in front
/// unless the reason already starts with it (an address is its own name)
/// or it is the only one asked.
fn named_reason(target: &Target, asked: usize, reason: String) -> String {
    if asked == 1 || reason.starts_with(&target.host) { reason } else { format!("{}: {reason}", target.named) }
}

/// How often the clock is checked against a time server while the machine
/// runs, after an answer. (An ordinary crystal is some tens of parts in a
/// million off: a few hundredths of a second in the hour.)
pub const CHECK_EVERY: Duration = Duration::from_secs(3600);
/// How long after a check that came to nothing the next one follows; and
/// after an answer that found more than [`SOON_BEYOND`], so that a clock
/// which runs fast or slow is held by slews and not by steps.
pub const RETRY_AFTER: Duration = Duration::from_secs(900);
const SOON_BEYOND: f64 = 0.25;
/// Below this the clock is slewed, from it on it is stepped.
const SLEW_BELOW: f64 = 0.5;
/// A running machine whose clock a time server has already set this boot
/// does not take an answer further away than this: one wrong or forged
/// answer must not move it by years (the database's retention would cut by
/// the new time, every reminder and cron job would fire, and the hardware
/// clock would keep the error). The answer is recorded, and the next boot
/// decides. (ntpd refuses beyond 1000 s the same way.)
const REFUSE_BEYOND: f64 = 900.0;
/// Answers that each stay within [`REFUSE_BEYOND`] do not carry the clock
/// further than that together either: how far they have moved it, forward
/// less back, counts with the next one, so an answer that takes back what a
/// wrong one did is taken. [`REFUSE_BEYOND`] seconds of it are forgotten in
/// this time. (Not a bound for the whole boot: the clock of a virtual
/// machine whose host sleeps falls behind again and again.)
const FORGOTTEN_IN: Duration = Duration::from_secs(6 * 3600);
/// How long a server that answered with a kiss-of-death is left alone.
const KISS_REST: Duration = Duration::from_secs(24 * 3600);
/// How often the keeper looks whether a check is due.
const KEEPER_TICK: Duration = Duration::from_secs(5);

/// The clock while the machine runs: when the next check is due, and what
/// the checks since the boot came to.
pub struct Keeper {
    status: ClockStatus,
    built: Option<i64>,
    /// A time server set or slewed the clock in this boot.
    confirmed: bool,
    /// The seconds answers have moved a confirmed clock by, less what is
    /// forgotten, and when that was reckoned ([`FORGOTTEN_IN`]).
    moved: (f64, Instant),
    next_due: Instant,
    /// The network's events as last seen (`net::events`).
    seen_events: u64,
    /// Servers that answered with a kiss-of-death, and until when they rest.
    resting: Vec<(String, Instant)>,
}

impl Keeper {
    /// From the boot's record: a clock the boot set is checked again in an
    /// hour, one it could not set in a quarter of an hour.
    pub fn new(status: ClockStatus, built: Option<i64>, now: Instant, events: u64) -> Keeper {
        let confirmed = status.synchronized();
        Keeper { status, built, confirmed, moved: (0.0, now), next_due: now + if confirmed { CHECK_EVERY } else { RETRY_AFTER }, seen_events: events, resting: Vec::new() }
    }

    /// Whether a check is due: its time has come, or the network arrived or
    /// returned since the last look.
    pub fn due(&mut self, now: Instant, events: u64) -> bool {
        let network_changed = events != self.seen_events;
        self.seen_events = events;
        network_changed || now >= self.next_due
    }

    /// Nothing could be asked this time (no address, nobody to ask): the
    /// next look is a quarter of an hour on, or when the network returns.
    pub fn wait(&mut self, now: Instant) {
        self.next_due = now + RETRY_AFTER;
    }

    pub fn status(&self) -> &ClockStatus {
        &self.status
    }

    /// The seconds answers have moved the clock by that are not forgotten.
    fn moved_lately(&self, now: Instant) -> f64 {
        let (moved, at) = self.moved;
        let forgotten = REFUSE_BEYOND * now.saturating_duration_since(at).as_secs_f64() / FORGOTTEN_IN.as_secs_f64();
        moved.signum() * (moved.abs() - forgotten).max(0.0)
    }

    /// One check: the servers in order until one answers, and what is made
    /// of its answer. `ask` is the exchange with one server.
    pub(crate) fn check(&mut self, machine: &impl Machine, targets: &[Target], ask: &mut dyn FnMut(&Target) -> Result<Sample, Miss>, now: Instant) {
        self.resting.retain(|(_, until)| *until > now);
        let mut reasons = Vec::new();
        for target in targets {
            if self.resting.iter().any(|(named, _)| *named == target.named) {
                reasons.push(format!("{}: left alone for a day after its kiss-of-death", target.named));
                continue;
            }
            match ask(target) {
                Ok(sample) => return self.took(machine, target, &sample, now),
                Err(miss) => {
                    if miss.stop {
                        self.resting.push((target.named.clone(), now + KISS_REST));
                    }
                    reasons.push(named_reason(target, targets.len(), miss.reason));
                }
            }
        }
        let server = targets.iter().map(|t| t.named.as_str()).collect::<Vec<_>>().join(", ");
        // Every source that was asked, each once, in the order asked.
        let mut sources: Vec<&str> = Vec::new();
        for target in targets {
            if !sources.contains(&target.source) {
                sources.push(target.source);
            }
        }
        let source = sources.join(", ");
        let outcome = reasons.join("; ");
        warn!("clock: no time from {server}: {outcome}; the next check is in {} min", RETRY_AFTER.as_secs() / 60);
        self.status.missed = Some(Check { at: machine.now().secs, server, source, offset: None, outcome });
        self.next_due = now + RETRY_AFTER;
    }

    /// An answer: refused, slewed or stepped.
    fn took(&mut self, machine: &impl Machine, target: &Target, sample: &Sample, now: Instant) {
        let time = sample.time.plus(sample.at.elapsed());
        let before = machine.now();
        let offset = time.seconds_since(before);
        let missed = |keeper: &mut Keeper, outcome: String, next: Duration| {
            warn!("clock: {} ({}): {outcome}", target.named, target.source);
            keeper.status.missed = Some(Check { at: before.secs, server: target.named.clone(), source: target.source.to_string(), offset: Some(offset), outcome });
            keeper.next_due = now + next;
        };
        if let Some(built) = self.built
            && time.secs < built
        {
            return missed(self, format!("it answered {}, earlier than this image was built; not applied", format_utc(time.secs)), RETRY_AFTER);
        }
        if self.confirmed && offset.abs() > REFUSE_BEYOND {
            return missed(
                self,
                format!("it answered {}, {offset:+.0} s from this clock, which a time server set this boot; not applied, and the next boot decides", format_utc(time.secs)),
                CHECK_EVERY,
            );
        }
        let moved = self.moved_lately(now);
        if self.confirmed && (moved + offset).abs() > REFUSE_BEYOND {
            return missed(
                self,
                format!("it answered {}, {offset:+.0} s from this clock, which answers moved by {moved:+.0} s in the last hours; not applied, and asked again in an hour", format_utc(time.secs)),
                CHECK_EVERY,
            );
        }
        let how = if offset.abs() < SLEW_BELOW {
            match machine.slew(offset) {
                Ok(()) => "slewed",
                Err(e) => return missed(self, format!("it answered and the clock could not be slewed: {e}"), RETRY_AFTER),
            }
        } else {
            match machine.set(time) {
                Ok(()) => {
                    self.status.rtc = machine.write_rtc(time.secs);
                    "stepped"
                }
                Err(e) => return missed(self, format!("it answered and the clock could not be set: {e}"), RETRY_AFTER),
            }
        };
        info!(
            "clock: checked against {} ({}, {}, stratum {}): {offset:+.3} s, {how}",
            target.named, target.source, sample.address, sample.stratum
        );
        self.status.checked = Some(Check { at: time.secs, server: target.named.clone(), source: target.source.to_string(), offset: Some(offset), outcome: how.to_string() });
        self.status.missed = None;
        self.moved = (if self.confirmed { moved + offset } else { 0.0 }, now);
        self.confirmed = true;
        self.next_due = now + if offset.abs() > SOON_BEYOND { RETRY_AFTER } else { CHECK_EVERY };
    }
}

/// The checks while the machine runs: a thread of PID 1 that looks every
/// few seconds whether one is due, asks, applies and writes the record. It
/// reads the operator's servers and the leases' at each check, and the
/// network's keeper counts a change of the operator's servers as news, so
/// a setting made with `/network time` is asked within seconds.
/// `network_events` is the network's count when the boot's request left.
pub fn keep_checked(status: ClockStatus, kernel: Kernel, built: Option<i64>, network_events: u64) {
    if kernel == Kernel::Off {
        return;
    }
    let spawned = std::thread::Builder::new().name("clock-keeper".into()).spawn(move || {
        let machine = ThisMachine;
        let mut keeper = Keeper::new(status, built, Instant::now(), network_events);
        loop {
            std::thread::sleep(KEEPER_TICK);
            let now = Instant::now();
            if !keeper.due(now, crate::net::events()) {
                continue;
            }
            let leases = embra_boot::net_lease::read();
            let asked = whom_to_ask(&kernel, std::path::Path::new(embra_boot::net_settings::SETTINGS_PATH), &leases).unwrap_or_else(|why| {
                warn!("clock: no time server is asked: {why}; the next look is in {} min", RETRY_AFTER.as_secs() / 60);
                None
            });
            let Some(targets) = asked.filter(|list| !list.is_empty() && !leases.is_empty()) else {
                // Nobody to ask, or no address to ask from: the network's
                // return or other servers bring the next check.
                keeper.wait(now);
                continue;
            };
            keeper.check(&machine, &targets, &mut |t| ask_within(&t.host, t.port, FETCH_WAIT), now);
            if let Err(e) = keeper.status().write() {
                warn!("the clock's record could not be written to {}: {e}", embra_boot::clock::STATUS_PATH);
            }
            save_to_state(built);
        }
    });
    if let Err(e) = spawned {
        warn!("no thread for the clock's keeper ({e}): the clock is not checked again this boot");
    }
}

/// The banner's lines about the clock: none on a clock a time server set
/// or nothing called into question, two when it is a floor nothing
/// confirmed: the last time this machine saved, or the image's build time.
pub fn banner_lines(status: Option<&ClockStatus>) -> Vec<String> {
    let Some(status) = status.filter(|s| s.is_a_guess()) else {
        return Vec::new();
    };
    let was = status.floored_from.map(format_utc).unwrap_or_default();
    let why = match &status.sync {
        Sync::Failed { server, reason } => format!("no time came from {server} ({reason})"),
        // The kernel line or the operator's setting: the record does not say which.
        Sync::Off => "no time server is asked (embra.ntp=off, or /network time off)".to_string(),
        Sync::Synchronized { .. } => return Vec::new(),
    };
    let clock = match (status.resumed_from, status.built) {
        (Some(saved), _) => format!("The clock resumed from the last time this machine saved, {}, and is behind the real time", format_utc(saved)),
        (None, built) => format!("The clock is this image's build time, {}, not the real time", built.map(format_utc).unwrap_or_else(|| "its build time".into())),
    };
    vec![
        format!("{clock}: the hardware clock read {was}, and {why}."),
        "Certificates are checked against it, and one that begins later is refused. Set the date in the firmware setup (in UTC), or boot on a network where a time server answers (embra.ntp=<host>).".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// A machine whose clock and hardware clock record what is asked of them.
    struct Fake {
        now: Cell<Timestamp>,
        sets: RefCell<Vec<Timestamp>>,
        slews: RefCell<Vec<f64>>,
        rtc_writes: RefCell<Vec<i64>>,
        rtc: Rtc,
        refuses_set: bool,
    }

    impl Fake {
        fn at(secs: i64) -> Fake {
            Fake { now: Cell::new(Timestamp { secs, nanos: 0 }), sets: RefCell::new(Vec::new()), slews: RefCell::new(Vec::new()), rtc_writes: RefCell::new(Vec::new()), rtc: Rtc::Written, refuses_set: false }
        }
    }

    /// Whom the operator lets the clock ask is read from the settings. A
    /// file that cannot be read, or a line about the time that says nothing,
    /// may stand for `off`: nobody is asked, with the reason. What the
    /// kernel line says is asked all the same.
    #[test]
    fn settings_that_cannot_be_read_name_no_time_server() {
        let path = std::env::temp_dir().join(format!("embrad-clock-settings-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let asked = |kernel: &Kernel| whom_to_ask(kernel, &path, &[]).map(|list| list.map(|list| list.into_iter().map(|t| t.host).collect::<Vec<_>>()));
        let default = || Ok(Some(vec![DEFAULT_TIME_SERVER.to_string()]));
        assert_eq!(asked(&Kernel::Unset), default(), "no file, no choice");
        for (text, said) in [("time=off\n", Ok(None)), ("time=time.example\n", Ok(Some(vec!["time.example".to_string()]))), ("hostname=-\n", default())] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(asked(&Kernel::Unset), said, "{text}");
        }
        let on_the_line = Kernel::from(TimeServer::Named { host: "line.example", port: 123 });
        for text in ["time=\u{fffd}ff\n", "time=o ff !\n"] {
            std::fs::write(&path, text).unwrap();
            assert!(asked(&Kernel::Unset).unwrap_err().starts_with("a line of the network's settings was not accepted (time="), "{text}");
            assert_eq!(asked(&on_the_line), Ok(Some(vec!["line.example".to_string()])), "the kernel line's own");
            assert_eq!(asked(&Kernel::Off), Ok(None));
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(asked(&Kernel::Unset).unwrap_err().starts_with("the network's settings could not be read ("));
        assert_eq!(asked(&on_the_line), Ok(Some(vec!["line.example".to_string()])));
        std::fs::remove_dir(&path).unwrap();
        // The boot's request goes by it, and its reason keeps the request
        // back; so do the keeper's checks.
        let main = include_str!("main.rs");
        let at = |text: &str| main.find(text).unwrap_or_else(|| panic!("{text}"));
        let order = ["match clock::whom_to_ask(&kernel, ", "no_link).or(unread.as_deref());", "clock::sync_at_boot_from(&clock::ThisMachine, targets.as_deref(), floored, built, missing)"].map(at);
        assert!(order[0] < order[1] && order[1] < order[2], "{order:?}");
        let keeper = include_str!("clock.rs").split("pub fn keep_checked(").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap();
        assert_eq!((keeper.matches("whom_to_ask(").count(), keeper.matches("targets(&").count()), (1, 0));
    }

    /// The boot's sync as the kernel line alone decides it: no setting of
    /// the operator's, no lease.
    fn sync_at_boot(machine: &impl Machine, server: TimeServer<'_>, floored: Option<Floored>, built: Option<i64>, network_missing: Option<&str>) -> ClockStatus {
        sync_at_boot_from(machine, targets(&Kernel::from(server), &TimeSetting::Default, &[]).as_deref(), floored, built, network_missing)
    }

    /// The one server the kernel line's choice comes to: its name for the
    /// operator, its host and its port.
    fn target(server: TimeServer<'_>) -> Option<(String, String, u16)> {
        targets(&Kernel::from(server), &TimeSetting::Default, &[]).and_then(|list| list.into_iter().next()).map(|t| (t.named, t.host, t.port))
    }

    impl Machine for Fake {
        fn now(&self) -> Timestamp {
            self.now.get()
        }
        fn set(&self, to: Timestamp) -> io::Result<()> {
            if self.refuses_set {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            self.sets.borrow_mut().push(to);
            self.now.set(to);
            Ok(())
        }
        fn write_rtc(&self, unix_secs: i64) -> Rtc {
            self.rtc_writes.borrow_mut().push(unix_secs);
            self.rtc.clone()
        }
        fn slew(&self, seconds: f64) -> io::Result<()> {
            if self.refuses_set {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            self.slews.borrow_mut().push(seconds);
            Ok(())
        }
    }

    /// The bare-metal run of 2026-11-11: the board woke in 2018.
    const WOKE: i64 = 1_514_764_803;
    /// 2026-11-12T02:58:42Z, a build time.
    const BUILT: i64 = 1_794_452_322;
    /// A real time after the build.
    const REAL: i64 = BUILT + 86_400;

    fn sample_at(secs: i64) -> Sample {
        Sample { time: Timestamp { secs, nanos: 250_000_000 }, at: Instant::now(), address: "162.159.200.1:123".parse().unwrap(), stratum: 3, round_trip: Duration::from_millis(18) }
    }

    #[test]
    fn a_clock_earlier_than_the_images_build_time_is_set_to_it_and_no_other_clock_is_touched() {
        let behind = Fake::at(WOKE);
        assert_eq!(apply_floor(&behind, Some(BUILT), None), Some(Floored { was: WOKE, resumed_from: None }), "what the clock read comes back");
        assert_eq!(*behind.sets.borrow(), [Timestamp { secs: BUILT, nanos: 0 }]);
        assert!(behind.rtc_writes.borrow().is_empty(), "a guess never reaches the hardware clock");

        for later in [BUILT, BUILT + 1, REAL] {
            let fine = Fake::at(later);
            assert_eq!(apply_floor(&fine, Some(BUILT), None), None);
            assert!(fine.sets.borrow().is_empty(), "a clock at or after the build time is left alone");
        }
        let undated = Fake::at(WOKE);
        assert_eq!(apply_floor(&undated, None, Some(REAL)), None, "no build time, no floor");
        assert!(undated.sets.borrow().is_empty());
        let stuck = Fake { refuses_set: true, ..Fake::at(WOKE) };
        assert_eq!(apply_floor(&stuck, Some(BUILT), Some(REAL)), None, "a clock that could not be set was not floored");
    }

    #[test]
    fn a_clock_that_lost_its_time_resumes_from_the_saved_time_and_a_plausible_one_is_never_overruled() {
        // The hardware clock woke at its firmware's default: the saved time, later than the build, is where the clock resumes.
        let lost = Fake::at(WOKE);
        assert_eq!(apply_floor(&lost, Some(BUILT), Some(REAL)), Some(Floored { was: WOKE, resumed_from: Some(REAL) }));
        assert_eq!(*lost.sets.borrow(), [Timestamp { secs: REAL, nanos: 0 }]);
        assert!(lost.rtc_writes.borrow().is_empty(), "a saved time never reaches the hardware clock either");

        // A saved time from before this image was built (an update since, an old STATE) is no better than the build time.
        for stale in [BUILT - 86_400, BUILT] {
            let m = Fake::at(WOKE);
            assert_eq!(apply_floor(&m, Some(BUILT), Some(stale)), Some(Floored { was: WOKE, resumed_from: None }));
            assert_eq!(*m.sets.borrow(), [Timestamp { secs: BUILT, nanos: 0 }]);
        }

        // A hardware clock at or after the build time is taken as it is, whatever was saved: the operator
        // who set the firmware's date is not overruled by a file, and a save made from a wrong clock heals.
        for plausible in [BUILT, BUILT + 5, REAL - 3_600] {
            let m = Fake::at(plausible);
            assert_eq!(apply_floor(&m, Some(BUILT), Some(REAL + 10 * 365 * 86_400)), None, "a clock at {plausible}");
            assert!(m.sets.borrow().is_empty());
        }
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embrad-clock-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_clock_is_saved_whole_and_never_one_earlier_than_the_build() {
        let dir = scratch_dir("save");
        let path = dir.join(embra_boot::clock::LAST_KNOWN_NAME);
        assert_eq!(save(&Fake::at(REAL), Some(BUILT), &path).unwrap(), Some(REAL));
        assert_eq!(embra_boot::clock::read_saved_time(&path), Some(REAL));
        // A clock earlier than the build is no time worth resuming from: nothing is written, the earlier save stays.
        assert_eq!(save(&Fake::at(WOKE), Some(BUILT), &path).unwrap(), None);
        assert_eq!(embra_boot::clock::read_saved_time(&path), Some(REAL));
        // The build time itself is saved: a board that never met a time server still moves on from it.
        assert_eq!(save(&Fake::at(BUILT), Some(BUILT), &path).unwrap(), Some(BUILT));
        // A later clock that is earlier than the last save replaces it: the save follows the clock, it is no maximum.
        assert_eq!(save(&Fake::at(BUILT + 60), Some(BUILT), &path).unwrap(), Some(BUILT + 60));
        assert_eq!(embra_boot::clock::read_saved_time(&path), Some(BUILT + 60));
        assert_eq!(save(&Fake::at(REAL), None, &path).unwrap(), Some(REAL), "without a build time the clock is saved as it is");
        assert!(save(&Fake::at(REAL), Some(BUILT), &dir.join("absent").join("x")).is_err(), "a STATE that cannot be written is an error for the caller to log");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(SAVE_EVERY, Duration::from_secs(60));
    }

    /// The board of 2026-11-12: its clock battery dead, so every power-up
    /// starts at the firmware's default date.
    #[test]
    fn a_board_without_a_clock_battery_never_starts_before_where_it_stopped() {
        let dir = scratch_dir("board");
        let path = dir.join(embra_boot::clock::LAST_KNOWN_NAME);
        let saved = || embra_boot::clock::read_saved_time(&path);

        // Boot 1, with the network: nothing saved yet, the build time, then the server's time, saved.
        let boot = Fake::at(WOKE);
        let floored = apply_floor(&boot, Some(BUILT), saved());
        assert_eq!(floored, Some(Floored { was: WOKE, resumed_from: None }));
        let status = apply(&boot, "time.cloudflare.com", Ok(sample_at(REAL)), floored, Some(BUILT));
        assert!(status.synchronized() && status.resumed_from.is_none());
        save(&boot, Some(BUILT), &path).unwrap();
        // Two hours up, saved along the way; then the power goes.
        boot.now.set(Timestamp { secs: REAL + 7_200, nanos: 0 });
        save(&boot, Some(BUILT), &path).unwrap();

        // Boot 2, no network: the clock resumes where boot 1 stopped, and the record and the banner say so.
        let boot = Fake::at(WOKE + 4);
        let floored = apply_floor(&boot, Some(BUILT), saved());
        assert_eq!(floored, Some(Floored { was: WOKE + 4, resumed_from: Some(REAL + 7_200) }));
        assert_eq!(boot.now().secs, REAL + 7_200);
        let status = sync_at_boot(&boot, TimeServer::Default, floored, Some(BUILT), Some("the network interface has no link"));
        assert!(status.is_a_guess());
        assert_eq!(status.resumed_from, Some(REAL + 7_200));
        assert!(boot.rtc_writes.borrow().is_empty());
        let lines = banner_lines(Some(&status));
        assert_eq!(
            lines[0],
            format!(
                "The clock resumed from the last time this machine saved, {}, and is behind the real time: the hardware clock read 2018-01-01 00:00:07 UTC, and no time came from time.cloudflare.com (the network interface has no link).",
                format_utc(REAL + 7_200)
            )
        );
        // An hour up without a network, saved; the power goes again.
        boot.now.set(Timestamp { secs: REAL + 7_200 + 3_600, nanos: 0 });
        save(&boot, Some(BUILT), &path).unwrap();

        // Boot 3, still no network: an hour further on, never back at boot 2's start or at the build time.
        let boot = Fake::at(WOKE);
        let floored = apply_floor(&boot, Some(BUILT), saved());
        assert_eq!(floored.and_then(|f| f.resumed_from), Some(REAL + 10_800));

        // Boot 4, the network is back: the server's time, whatever was saved, and the hardware clock with it.
        let status = apply(&boot, "time.cloudflare.com", Ok(sample_at(REAL + 90_000)), floored, Some(BUILT));
        assert!(status.synchronized() && !status.is_a_guess());
        assert_eq!(boot.rtc_writes.borrow().len(), 1);
        assert!(banner_lines(Some(&status)).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_request_is_the_header_byte_and_a_nonce_and_nothing_of_this_machine() {
        let packet = sntp::request(0x0102_0304_0506_0708);
        assert_eq!(packet.len(), 48);
        assert_eq!(packet[0], 0x23, "no leap warning, version 4, mode 3 (client)");
        assert!(packet[1..40].iter().all(|&b| b == 0), "no stratum, no poll, no times of this machine");
        assert_eq!(packet[40..48], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_ne!(nonce(), nonce(), "a nonce is not repeated");
    }

    /// A server's answer to `nonce`: stratum 2, the request received at
    /// `secs` and answered 2 ms later (NTP seconds, era 0).
    fn answer(nonce: u64, secs: i64) -> [u8; 48] {
        let mut p = [0u8; 48];
        p[0] = 0x24; // no leap warning, version 4, mode 4 (server)
        p[1] = 2;
        p[24..32].copy_from_slice(&nonce.to_be_bytes());
        let ntp = (secs + 2_208_988_800) as u32;
        p[32..36].copy_from_slice(&ntp.to_be_bytes());
        p[36..40].copy_from_slice(&0x4000_0000u32.to_be_bytes()); // .250
        p[40..44].copy_from_slice(&ntp.to_be_bytes());
        p[44..48].copy_from_slice(&0x4083_126Fu32.to_be_bytes()); // .252
        p
    }

    #[test]
    fn an_answer_is_read_only_when_it_echoes_the_request() {
        let reply = sntp::parse(&answer(7, REAL), 7).expect("the server's answer");
        assert_eq!(reply.stratum, 2);
        assert_eq!(reply.receive, Timestamp { secs: REAL, nanos: 250_000_000 });
        assert_eq!(reply.transmit.secs, REAL);
        assert!((reply.transmit.nanos as i64 - 252_000_000).abs() < 2, "{}", reply.transmit.nanos);

        assert_eq!(sntp::parse(&answer(8, REAL), 7), Err(sntp::Refusal::NotOurs("not an answer to this request")), "another request's answer, or a forged one");
        assert_eq!(sntp::parse(&answer(7, REAL)[..47], 7), Err(sntp::Refusal::NotOurs("shorter than an NTP packet")));
        let mut echo = answer(7, REAL);
        echo[0] = 0x23;
        assert_eq!(sntp::parse(&echo, 7), Err(sntp::Refusal::NotOurs("not a server's answer")), "a client packet is no answer");
        let mut old = answer(7, REAL);
        old[0] = 0x14; // version 2
        assert!(matches!(sntp::parse(&old, 7), Err(sntp::Refusal::NotOurs(_))));
        let mut v3 = answer(7, REAL);
        v3[0] = 0x1c; // version 3, mode 4
        assert!(sntp::parse(&v3, 7).is_ok(), "a version 3 server answers too");
    }

    #[test]
    fn a_kiss_of_death_an_unsynchronized_server_and_an_answer_without_a_time_set_no_clock() {
        let mut kiss = answer(7, REAL);
        kiss[1] = 0;
        kiss[12..16].copy_from_slice(b"RATE");
        assert_eq!(sntp::parse(&kiss, 7), Err(sntp::Refusal::Kiss("RATE".into())));
        assert_eq!(sntp::Refusal::Kiss("RATE".into()).to_string(), "the server declined the request (kiss code RATE)");
        kiss[12..16].copy_from_slice(&[0, 1, b'X', 0xff]);
        assert_eq!(sntp::parse(&kiss, 7), Err(sntp::Refusal::Kiss("??X?".into())), "a code is printed as letters or not at all");
        // The kiss counts only as an answer to this request: a forged one is a stray packet.
        assert!(matches!(sntp::parse(&kiss, 8), Err(sntp::Refusal::NotOurs(_))));

        let mut alarm = answer(7, REAL);
        alarm[0] = 0xe4; // leap indicator 3
        assert_eq!(sntp::parse(&alarm, 7), Err(sntp::Refusal::Unsynchronized));
        let mut deep = answer(7, REAL);
        deep[1] = 16;
        assert_eq!(sntp::parse(&deep, 7), Err(sntp::Refusal::Stratum(16)));
        let mut empty = answer(7, REAL);
        empty[40..48].fill(0);
        assert_eq!(sntp::parse(&empty, 7), Err(sntp::Refusal::NoTime));
    }

    #[test]
    fn ntp_seconds_are_read_in_the_era_their_top_bit_names() {
        // 2026-11-12T02:58:42Z is 4003441122 s after 1900: the top bit is set, era 0.
        assert_eq!(sntp::unix_from_ntp(4_003_441_122, 0), Timestamp { secs: BUILT, nanos: 0 });
        assert_eq!(sntp::unix_from_ntp(4_003_441_122, 0x8000_0000).nanos, 500_000_000);
        // The last second before the wrap, 2036-02-07T06:28:15Z, and the first after it.
        assert_eq!(format_utc(sntp::unix_from_ntp(u32::MAX, 0).secs), "2036-02-07 06:28:15 UTC");
        assert_eq!(format_utc(sntp::unix_from_ntp(0, 0).secs), "2036-02-07 06:28:16 UTC");
        // 2040-01-01T00:00:00Z: 4417977600 s after 1900, sent as that minus 2^32.
        assert_eq!(format_utc(sntp::unix_from_ntp((4_417_977_600u64 - (1 << 32)) as u32, 0).secs), "2040-01-01 00:00:00 UTC");
    }

    #[test]
    fn the_servers_time_at_arrival_is_its_transmit_time_plus_half_the_way() {
        let sent = Instant::now();
        let reply = sntp::Reply { stratum: 2, receive: Timestamp { secs: REAL, nanos: 0 }, transmit: Timestamp { secs: REAL, nanos: 20_000_000 } };
        // 120 ms round trip, 20 ms of it inside the server: 50 ms each way.
        let s = sample(reply, sent, sent + Duration::from_millis(120), "192.0.2.1:123".parse().unwrap());
        assert_eq!(s.round_trip, Duration::from_millis(120));
        assert!((s.time.seconds_since(Timestamp { secs: REAL, nanos: 70_000_000 })).abs() < 1e-6, "{:?}", s.time);
        // A server whose two times make no sense (it held the request longer than the round trip, or its clock stepped) costs no more than the round trip.
        let odd = sntp::Reply { stratum: 2, receive: Timestamp { secs: REAL - 100, nanos: 0 }, transmit: Timestamp { secs: REAL, nanos: 0 } };
        assert_eq!(sample(odd, sent, sent + Duration::from_millis(120), "192.0.2.1:123".parse().unwrap()).time, Timestamp { secs: REAL, nanos: 0 });
        let back = sntp::Reply { stratum: 2, receive: Timestamp { secs: REAL + 5, nanos: 0 }, transmit: Timestamp { secs: REAL, nanos: 0 } };
        assert_eq!(sample(back, sent, sent + Duration::from_millis(120), "192.0.2.1:123".parse().unwrap()).time, Timestamp { secs: REAL, nanos: 60_000_000 });
    }

    #[test]
    fn a_time_adds_and_subtracts_across_a_second_and_before_the_epoch() {
        let t = Timestamp { secs: 10, nanos: 900_000_000 };
        assert_eq!(t.plus(Duration::from_millis(250)), Timestamp { secs: 11, nanos: 150_000_000 });
        assert!((Timestamp { secs: 11, nanos: 150_000_000 }.seconds_since(t) - 0.25).abs() < 1e-9);
        assert!((t.seconds_since(Timestamp { secs: 12, nanos: 0 }) + 1.1).abs() < 1e-9);
        assert_eq!(Timestamp::from_system(UNIX_EPOCH + Duration::new(5, 7)), Timestamp { secs: 5, nanos: 7 });
        assert_eq!(Timestamp::from_system(UNIX_EPOCH - Duration::new(1, 250_000_000)), Timestamp { secs: -2, nanos: 750_000_000 });
        assert_eq!(Timestamp::from_system(UNIX_EPOCH - Duration::from_secs(3)), Timestamp { secs: -3, nanos: 0 });
    }

    /// An address of the loopback where a datagram is refused at once, for
    /// as long as the socket that comes with it lives. That socket holds
    /// the port and is connected to another peer, so it takes nobody
    /// else's datagram and the kernel answers that the port is closed. A
    /// port that was only bound and freed could be given, before the test
    /// used it, to the listener of a test that runs beside this one: the
    /// datagram went to that listener, which said nothing, and the refusal
    /// this test waits for was a wait.
    fn closed_port() -> (UdpSocket, SocketAddr) {
        let held = UdpSocket::bind("127.0.0.1:0").unwrap();
        // No socket of a test is bound to a port below 1024.
        held.connect("127.0.0.1:1").unwrap();
        let address = held.local_addr().unwrap();
        (held, address)
    }

    /// A UDP listener on the loopback that answers each request with what
    /// `reply` makes of its nonce (nothing for `None`), `times` times.
    fn server(times: usize, reply: impl Fn(u64) -> Vec<Vec<u8>> + Send + 'static) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..times {
                let mut buf = [0u8; 128];
                let Ok((n, from)) = socket.recv_from(&mut buf) else { return };
                assert_eq!(n, 48, "a request is one NTP packet");
                let nonce = u64::from_be_bytes(buf[40..48].try_into().unwrap());
                for packet in reply(nonce) {
                    let _ = socket.send_to(&packet, from);
                }
            }
        });
        address
    }

    #[test]
    fn an_exchange_takes_the_answer_to_its_request_and_leaves_a_stray_packet_alone() {
        // A forged answer first (another nonce, a time in 2018), then the server's own.
        let address = server(1, |nonce| vec![answer(nonce ^ 1, WOKE).to_vec(), b"not ntp".to_vec(), answer(nonce, REAL).to_vec()]);
        let s = exchange(address, Duration::from_secs(5), nonce()).expect("the answer");
        assert_eq!(s.address, address);
        assert_eq!(s.stratum, 2);
        assert_eq!(s.time.secs, REAL, "the time of the answer that echoed the request");
        assert!(s.round_trip < Duration::from_secs(5));
    }

    #[test]
    fn a_server_that_says_nothing_is_a_reason_after_the_wait_and_a_closed_port_at_once() {
        let silent = server(1, |_| Vec::new());
        let started = Instant::now();
        let miss = exchange(silent, Duration::from_millis(200), nonce()).unwrap_err();
        assert_eq!(miss, Miss { reason: "no answer within 0.2 s".into(), stop: false });
        assert!(started.elapsed() >= Duration::from_millis(200) && started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());

        // Only strays within the wait: still no answer, and no wait without end.
        let noisy = server(1, |nonce| (0..20).map(|_| answer(nonce ^ 1, REAL).to_vec()).collect());
        assert_eq!(exchange(noisy, Duration::from_millis(200), nonce()).unwrap_err().reason, "no answer within 0.2 s");

        let (_held, closed) = closed_port();
        let miss = exchange(closed, Duration::from_secs(5), nonce()).unwrap_err();
        assert!(!miss.stop && !miss.reason.contains("no answer within"), "the refusal, not the wait: {miss:?}");
    }

    /// A signal for a test to send to one of its own threads: a real-time
    /// signal nothing else in the process uses, with a handler that does
    /// nothing (without one its default action ends the process). The
    /// handler asks for an interrupted call to be restarted, as the
    /// runtime's own handlers do: a receive that has a timeout is not.
    fn test_signal() -> libc::c_int {
        extern "C" fn nothing(_: libc::c_int) {}
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        let signal = libc::SIGRTMIN() + 7;
        INSTALLED.call_once(|| {
            // SAFETY: a zeroed sigaction with an empty mask and a handler
            // that touches nothing, for a signal no other code here uses.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = nothing as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                assert_eq!(libc::sigaction(signal, &action, std::ptr::null_mut()), 0);
            }
        });
        signal
    }

    /// How long [`under_signals`] goes on sending.
    const SIGNALS_FOR: Duration = Duration::from_secs(12);

    /// Runs `call` on a thread of its own and sends that thread a signal
    /// every `gap` until it has returned, counting them in `sent`. The
    /// call's answer, and whether it came while the signals still did.
    fn under_signals<T: Send + 'static>(sent: &std::sync::atomic::AtomicU32, gap: Duration, call: impl FnOnce() -> T + Send + 'static) -> (T, bool) {
        use std::os::unix::thread::JoinHandleExt;
        use std::sync::atomic::Ordering;
        let signal = test_signal();
        let thread = std::thread::spawn(call);
        let until = Instant::now() + SIGNALS_FOR;
        while !thread.is_finished() && Instant::now() < until {
            std::thread::sleep(gap);
            // SAFETY: the handle is held until the join below, so the id
            // names this thread, running or ended. The cast is for musl,
            // where libc's `pthread_t` is a pointer and std hands the id out
            // as an integer; under glibc both are the same integer.
            if !thread.is_finished() && unsafe { libc::pthread_kill(thread.as_pthread_t() as libc::pthread_t, signal) } == 0 {
                sent.fetch_add(1, Ordering::SeqCst);
            }
        }
        let in_time = thread.is_finished();
        (thread.join().expect("the call"), in_time)
    }

    /// A signal that reaches the thread inside an exchange ends its
    /// receive and not the exchange. An answer that comes after the thread
    /// was interrupted is taken. Against a silent server the wait is the
    /// whole of what was asked and ends while the signals still come: a
    /// receive that a signal woke near its end reports its timeout early,
    /// which is not the wait's end either.
    #[test]
    fn a_signal_during_the_wait_is_not_the_end_of_an_exchange() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;
        // A server that answers once three signals have been sent to the
        // thread that waits for it (ten seconds at most, so a failure
        // leaves no thread behind).
        let sent = Arc::new(AtomicU32::new(0));
        let late = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = late.local_addr().unwrap();
        let seen = sent.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 128];
            let Ok((_, from)) = late.recv_from(&mut buf) else { return };
            let echoed = u64::from_be_bytes(buf[40..48].try_into().unwrap());
            for _ in 0..2000 {
                if seen.load(Ordering::SeqCst) >= 3 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = late.send_to(&answer(echoed, REAL), from);
        });
        let (sample, _) = under_signals(&sent, Duration::from_millis(30), move || exchange(address, Duration::from_secs(60), nonce()));
        assert_eq!(sample.expect("the answer, after the signals").time.secs, REAL);
        assert!(sent.load(Ordering::SeqCst) >= 3, "the answer was held back until three signals were sent");

        // A silent server and a signal every tenth of a millisecond, twelve
        // short waits over: in most of them a receive is woken in the
        // wait's last millisecond.
        for round in 0..12 {
            let silent = server(1, |_| Vec::new());
            let sent = AtomicU32::new(0);
            let started = Instant::now();
            let (miss, in_time) = under_signals(&sent, Duration::from_micros(100), move || exchange(silent, Duration::from_millis(25), nonce()).unwrap_err());
            let took = started.elapsed();
            assert_eq!(miss, Miss { reason: "no answer within 0.025 s".into(), stop: false }, "round {round}");
            assert!(took >= Duration::from_millis(25), "round {round}: the whole wait, after {} signals: {took:?}", sent.load(Ordering::SeqCst));
            assert!(in_time, "round {round}: the wait ended while the signals still came");
        }
    }

    #[test]
    fn a_kiss_of_death_ends_the_asking_and_a_fetch_names_the_address_with_its_reason() {
        let kiss = server(1, |nonce| {
            let mut p = answer(nonce, REAL);
            p[1] = 0;
            p[12..16].copy_from_slice(b"DENY");
            vec![p.to_vec()]
        });
        let miss = exchange(kiss, Duration::from_secs(5), nonce()).unwrap_err();
        assert_eq!(miss, Miss { reason: "the server declined the request (kiss code DENY)".into(), stop: true });

        // The whole fetch, by host and port: the one address answers.
        let good = server(1, |nonce| vec![answer(nonce, REAL).to_vec()]);
        let s = fetch("127.0.0.1", good.port(), Duration::from_secs(5)).expect("the answer");
        assert_eq!(s.time.secs, REAL);
        // The kiss server answered its one request and is gone: its port refuses.
        let reason = fetch("127.0.0.1", kiss.port(), Duration::from_millis(100)).unwrap_err().reason;
        assert!(reason.starts_with(&format!("127.0.0.1:{}: ", kiss.port())), "the address is named with its reason: {reason}");
        // An empty label is no host name: the resolver refuses it without asking anyone.
        assert!(fetch("bad..name", 123, Duration::from_millis(100)).unwrap_err().reason.starts_with("the name could not be resolved: "));
    }

    #[test]
    fn the_boots_patience_is_a_bound_on_the_whole_fetch() {
        let silent = server(3, |_| Vec::new());
        let started = Instant::now();
        let reason = fetch_within("127.0.0.1", silent.port(), Duration::from_millis(300)).unwrap_err();
        assert_eq!(reason, "no answer within 0.3 s");
        assert!(started.elapsed() < REPLY_WAIT, "the boot went on before the address's own wait ended: {:?}", started.elapsed());
        let good = server(1, |nonce| vec![answer(nonce, REAL).to_vec()]);
        assert_eq!(fetch_within("127.0.0.1", good.port(), Duration::from_secs(5)).expect("the answer").time.secs, REAL);
    }

    #[test]
    fn a_wait_is_named_in_round_figures_and_the_boots_remainder_reads_as_its_wait() {
        // The boot hands each server what is left of its one wait, which is
        // short of the round figure by the time since its request began:
        // nanoseconds for the first server.
        for short_by in [1u64, 240, 500, 720, 40_000, 2_000_000] {
            assert_eq!(seconds(FETCH_WAIT - Duration::from_nanos(short_by)), "5 s", "{short_by} ns short of the wait");
        }
        // What the default server is left when a lease's server was silent first.
        assert_eq!(seconds(FETCH_WAIT - REPLY_WAIT - Duration::from_micros(1_279)), "3.5 s");
        // Two digits, the second one rounded, and a short wait never reads as none.
        assert_eq!(seconds(Duration::from_millis(9_960)), "10 s");
        assert_eq!(seconds(Duration::from_millis(1_250)), "1.3 s");
        assert_eq!(seconds(Duration::from_millis(30)), "0.03 s");
        assert_eq!(seconds(Duration::from_micros(400)), "0.0004 s");
        assert_eq!(seconds(CHECK_EVERY), "3600 s");
        assert_eq!(seconds(Duration::ZERO), "0 s");
        // And in the line itself: a fetch that a remainder cuts off.
        let silent = server(3, |_| Vec::new());
        let left = Duration::from_millis(300) - Duration::from_nanos(500);
        assert_eq!(fetch_within("127.0.0.1", silent.port(), left).unwrap_err(), "no answer within 0.3 s");
    }

    #[test]
    fn an_answer_sets_the_clock_and_the_hardware_clock_only_when_that_was_a_second_off() {
        // The 2018 board: floored to the build time, then the server's time.
        let board = Fake::at(BUILT + 12);
        let status = apply(&board, "time.cloudflare.com", Ok(sample_at(REAL)), Some(Floored { was: WOKE, resumed_from: None }), Some(BUILT));
        let set = *board.sets.borrow().last().expect("the clock was set");
        assert!(set.seconds_since(Timestamp { secs: REAL, nanos: 250_000_000 }) < 0.5 && set.secs >= REAL, "the sample's time plus what passed since: {set:?}");
        assert_eq!(*board.rtc_writes.borrow(), [set.secs], "the hardware clock gets the same time");
        assert_eq!(status.rtc, Rtc::Written);
        assert_eq!(status.floored_from, Some(WOKE));
        assert_eq!(status.built, Some(BUILT));
        let Sync::Synchronized { server, address, offset, stratum } = &status.sync else { panic!("{:?}", status.sync) };
        assert_eq!((server.as_str(), address.as_str(), *stratum), ("time.cloudflare.com", "162.159.200.1:123", 3));
        assert!((offset - (86_400.0 - 12.0 + 0.25)).abs() < 0.5, "{offset}");
        assert!(status.synchronized() && !status.is_a_guess());
        assert!(banner_lines(Some(&status)).is_empty(), "a clock a server set is not named in the banner");

        // A clock 200 ms off: set, and the hardware clock left alone.
        let close = Fake::at(REAL);
        let status = apply(&close, "time.cloudflare.com", Ok(sample_at(REAL)), None, Some(BUILT));
        assert_eq!(close.sets.borrow().len(), 1);
        assert!(close.rtc_writes.borrow().is_empty());
        assert_eq!(status.rtc, Rtc::Unchanged);

        // A clock ahead by an hour (a hardware clock kept in local time): back, and written.
        let ahead = Fake::at(REAL + 3_600);
        let status = apply(&ahead, "time.cloudflare.com", Ok(sample_at(REAL)), None, Some(BUILT));
        assert_eq!(ahead.rtc_writes.borrow().len(), 1);
        assert!(matches!(status.sync, Sync::Synchronized { offset, .. } if (offset + 3_600.0).abs() < 1.0));

        // A machine without a hardware clock, and one that refuses the write: the clock is set all the same.
        for rtc in [Rtc::Absent, Rtc::Failed("/dev/rtc0: Invalid argument".into())] {
            let m = Fake { rtc: rtc.clone(), ..Fake::at(REAL - 50) };
            let status = apply(&m, "time.cloudflare.com", Ok(sample_at(REAL)), None, None);
            assert!(status.synchronized());
            assert_eq!(status.rtc, rtc);
        }
    }

    #[test]
    fn no_answer_an_answer_before_the_build_time_and_a_clock_that_cannot_be_set_leave_the_reason() {
        let board = Fake::at(BUILT + 12);
        let status = apply(&board, "time.cloudflare.com", Err("the name could not be resolved: no address".into()), Some(Floored { was: WOKE, resumed_from: None }), Some(BUILT));
        assert!(board.sets.borrow().is_empty() && board.rtc_writes.borrow().is_empty());
        assert_eq!(status.sync, Sync::Failed { server: "time.cloudflare.com".into(), reason: "the name could not be resolved: no address".into() });
        assert!(status.is_a_guess());

        // A server whose clock is behind this image's build cannot be right either.
        let lied = Fake::at(REAL);
        let status = apply(&lied, "ntp.example.org", Ok(sample_at(WOKE)), None, Some(BUILT));
        assert!(lied.sets.borrow().is_empty(), "the clock is not set from a time before the build");
        let Sync::Failed { reason, .. } = &status.sync else { panic!("{:?}", status.sync) };
        assert_eq!(reason, "162.159.200.1:123 answered 2018-01-01 00:00:03 UTC, earlier than this image was built");
        // Without a build time there is nothing to hold an answer against.
        assert!(apply(&Fake::at(REAL), "ntp.example.org", Ok(sample_at(WOKE)), None, None).synchronized());

        let stuck = Fake { refuses_set: true, ..Fake::at(REAL - 50) };
        let status = apply(&stuck, "time.cloudflare.com", Ok(sample_at(REAL)), None, Some(BUILT));
        assert!(matches!(&status.sync, Sync::Failed { reason, .. } if reason.starts_with("162.159.200.1:123 answered and the clock could not be set: ")), "{:?}", status.sync);
        assert!(stuck.rtc_writes.borrow().is_empty());
    }

    #[test]
    fn embra_ntp_off_asks_nobody_and_a_machine_without_a_network_is_not_made_to_wait() {
        let m = Fake::at(REAL);
        let started = Instant::now();
        let status = sync_at_boot(&m, TimeServer::Off, None, Some(BUILT), None);
        assert_eq!(status.sync, Sync::Off);
        assert!(m.sets.borrow().is_empty());

        let status = sync_at_boot(&m, TimeServer::Default, Some(Floored { was: WOKE, resumed_from: None }), Some(BUILT), Some("no network interface came up"));
        assert_eq!(status.sync, Sync::Failed { server: "time.cloudflare.com".into(), reason: "no network interface came up".into() });
        let status = sync_at_boot(&m, TimeServer::Named { host: "10.0.2.2", port: 12300 }, None, Some(BUILT), Some("the network interface has no link"));
        assert_eq!(status.sync, Sync::Failed { server: "10.0.2.2:12300".into(), reason: "the network interface has no link".into() }, "a port of its own is named with the host");
        assert!(started.elapsed() < Duration::from_secs(1), "nothing was asked: {:?}", started.elapsed());

        assert_eq!(network_missing(0, 0, false, true), Some("no network card was found"));
        assert_eq!(network_missing(2, 0, false, true), Some("no network card has a link"));
        assert_eq!(network_missing(2, 0, false, false), Some("no network card has a link"));
        assert_eq!(network_missing(2, 0, true, false), Some("no network card has an address yet"));
        assert_eq!(network_missing(2, 1, true, false), None);
        assert_eq!(network_missing(1, 1, false, false), None, "an address on a card whose link cannot be read is tried");
        assert_eq!(network_missing(1, 1, false, true), Some("no network card has a link"), "a static address without its cable");
        assert_eq!(target(TimeServer::Default), Some(("time.cloudflare.com".into(), "time.cloudflare.com".into(), 123)));
        assert_eq!(target(TimeServer::Named { host: "ntp.example.org", port: 123 }), Some(("ntp.example.org".into(), "ntp.example.org".into(), 123)));
        assert_eq!(target(TimeServer::Off), None);
    }

    #[test]
    fn a_named_server_is_asked_and_its_answer_sets_the_clock() {
        let good = server(1, |nonce| vec![answer(nonce, REAL).to_vec()]);
        let m = Fake::at(BUILT + 3);
        let status = sync_at_boot(&m, TimeServer::Named { host: "127.0.0.1", port: good.port() }, Some(Floored { was: WOKE, resumed_from: None }), Some(BUILT), None);
        assert!(status.synchronized(), "{:?}", status.sync);
        assert_eq!(m.sets.borrow().last().map(|t| t.secs), Some(REAL));
        assert_eq!(*m.rtc_writes.borrow(), [REAL]);
        assert!(matches!(&status.sync, Sync::Synchronized { server, .. } if *server == format!("127.0.0.1:{}", good.port())));
    }

    #[test]
    fn the_banner_names_a_clock_that_is_the_build_time_and_nothing_else() {
        assert!(banner_lines(None).is_empty(), "a development host has no record");
        let unconfirmed = ClockStatus { floored_from: None, built: Some(BUILT), resumed_from: None, sync: Sync::Failed { server: "time.cloudflare.com".into(), reason: format!("no answer within {}", seconds(FETCH_WAIT)) }, rtc: Rtc::Unchanged, checked: None, missed: None };
        assert!(banner_lines(Some(&unconfirmed)).is_empty(), "a hardware clock nothing called into question is not a fault");

        let guess = ClockStatus { floored_from: Some(WOKE), ..unconfirmed.clone() };
        let lines = banner_lines(Some(&guess));
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            "The clock is this image's build time, 2026-11-12 02:58:42 UTC, not the real time: the hardware clock read 2018-01-01 00:00:03 UTC, and no time came from time.cloudflare.com (no answer within 5 s)."
        );
        assert_eq!(
            lines[1],
            "Certificates are checked against it, and one that begins later is refused. Set the date in the firmware setup (in UTC), or boot on a network where a time server answers (embra.ntp=<host>)."
        );
        let off = ClockStatus { sync: Sync::Off, ..guess };
        assert!(banner_lines(Some(&off))[0].ends_with("and no time server is asked (embra.ntp=off, or /network time off)."));
    }

    #[test]
    fn the_hardware_clocks_ioctl_and_fields_are_the_kernels() {
        // <linux/rtc.h>: #define RTC_SET_TIME _IOW('p', 0x0a, struct rtc_time);
        // <asm-generic/ioctl.h>: dir << 30 | size << 16 | type << 8 | nr, _IOC_WRITE = 1.
        assert_eq!(std::mem::size_of::<RtcTime>(), 36, "nine ints");
        assert_eq!(RTC_SET_TIME, (1 << 30) | (36 << 16) | ((b'p' as libc::c_ulong) << 8) | 0x0a);
        // 2026-11-12T02:58:42Z, a Thursday, the 316th day of its year.
        assert_eq!(
            rtc_fields(BUILT),
            RtcTime { tm_sec: 42, tm_min: 58, tm_hour: 2, tm_mday: 12, tm_mon: 10, tm_year: 126, tm_wday: 4, tm_yday: 315, tm_isdst: 0 }
        );
        assert_eq!(rtc_fields(WOKE).tm_year, 118);
    }

    /// Run by hand, it needs the network and sets no clock:
    /// `cargo test -p embrad -- --ignored the_default_time_server_answers --nocapture`
    #[test]
    #[ignore = "asks the default time server over the network"]
    fn the_default_time_server_answers() {
        let s = fetch_within(DEFAULT_TIME_SERVER, TimeServer::NTP_PORT, FETCH_WAIT).expect("an answer from the default time server");
        let offset = s.time.plus(s.at.elapsed()).seconds_since(Timestamp::from_system(SystemTime::now()));
        println!(
            "{DEFAULT_TIME_SERVER} ({}, stratum {}, {:.0} ms away) says {}: this host's clock is {offset:+.3} s from it",
            s.address,
            s.stratum,
            s.round_trip.as_secs_f64() * 1000.0,
            format_utc(s.time.secs)
        );
        assert!((1..=15).contains(&s.stratum));
        assert!(s.time.secs > BUILT, "a time after this test was written: {}", format_utc(s.time.secs));
    }

    #[test]
    fn the_default_server_is_one_name_and_not_a_pool_zone() {
        // The NTP Pool's zone names are not a default without a vendor zone
        // (ntppool.org/vendors.html); the reason is on the constant.
        assert!(!DEFAULT_TIME_SERVER.ends_with("pool.ntp.org"));
        assert_eq!(TimeServer::parse(DEFAULT_TIME_SERVER), Some(TimeServer::Named { host: DEFAULT_TIME_SERVER, port: 123 }), "the default is a name the knob would take");
        assert!(REPLY_WAIT * MAX_ADDRESSES as u32 <= FETCH_WAIT, "every address has its wait inside the boot's patience");
        assert_eq!((seconds(FETCH_WAIT), seconds(REPLY_WAIT)), ("5 s".to_string(), "1.5 s".to_string()));
        // GRUB's knob list and both launchers name the default beside the knob.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for file in ["buildroot/board/embraos/grub.cfg.in", "scripts/run-qemu.sh", "scripts/run-qemu-aarch64.sh"] {
            let text = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            let named = text.lines().any(|l| l.contains("embra.ntp") && l.contains(DEFAULT_TIME_SERVER))
                || text.split("embra.ntp").skip(1).any(|after| after.lines().take(2).any(|l| l.contains(DEFAULT_TIME_SERVER)));
            assert!(named, "{file} names the default time server where it names embra.ntp");
        }
    }

    // ── The clock while the machine runs ────────────────────────────────

    fn reading(secs: i64, nanos: u32) -> Sample {
        Sample { time: Timestamp { secs, nanos }, at: Instant::now(), address: "192.168.1.1:123".parse().unwrap(), stratum: 2, round_trip: Duration::from_millis(4) }
    }

    fn record(sync: Sync) -> ClockStatus {
        ClockStatus { floored_from: None, built: Some(BUILT), resumed_from: None, sync, rtc: Rtc::Unchanged, checked: None, missed: None }
    }

    fn set_at_boot() -> ClockStatus {
        record(Sync::Synchronized { server: "time.cloudflare.com".into(), address: "162.159.200.1:123".into(), offset: 0.0, stratum: 3 })
    }

    fn lease_naming(servers: &str) -> Lease {
        embra_boot::net_lease::parse(&format!("interface=eth0\nip=192.168.1.42\nmask=24\nntp={servers}\nmetric=102\n")).unwrap()
    }

    #[test]
    fn a_small_difference_is_slewed_and_a_large_one_stepped() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        let server = [Target::of("192.168.1.1", "dhcp")];
        // A fifth of a second behind: the clock is run a little fast, and
        // no reading goes backwards.
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL, 200_000_000)), t0);
        assert!(m.sets.borrow().is_empty() && m.rtc_writes.borrow().is_empty());
        assert_eq!(m.slews.borrow().len(), 1);
        assert!((m.slews.borrow()[0] - 0.2).abs() < 0.01, "{:?}", m.slews.borrow());
        let checked = keeper.status().checked.clone().unwrap();
        assert_eq!((checked.server.as_str(), checked.source.as_str(), checked.outcome.as_str()), ("192.168.1.1", "dhcp", "slewed"));
        // Three seconds behind: stepped, and the hardware clock with it.
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL + 3, 0)), t0);
        assert_eq!(m.sets.borrow().len(), 1);
        assert_eq!(m.sets.borrow()[0].secs, REAL + 3);
        assert_eq!(*m.rtc_writes.borrow(), [REAL + 3]);
        assert_eq!(keeper.status().checked.as_ref().unwrap().outcome, "stepped");
        // Two seconds ahead: stepped backwards, as a clock that was ahead is.
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL + 1, 0)), t0);
        assert_eq!(m.sets.borrow().len(), 2);
        assert!(keeper.status().checked.as_ref().unwrap().offset.unwrap() < -1.9);
        assert_eq!(m.slews.borrow().len(), 1, "a step is not a slew as well");
    }

    #[test]
    fn an_answer_far_from_a_clock_set_this_boot_is_refused_and_recorded() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        let server = [Target::of("192.168.1.1", "dhcp")];
        // Five years on, from one unauthenticated answer: not applied.
        let five_years = 5 * 365 * 86_400;
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL + five_years, 0)), t0);
        assert!(m.sets.borrow().is_empty() && m.slews.borrow().is_empty() && m.rtc_writes.borrow().is_empty());
        let status = keeper.status();
        assert!(status.checked.is_none());
        let missed = status.missed.clone().unwrap();
        assert!(missed.offset.unwrap() > 157_000_000.0);
        assert!(missed.outcome.contains("which a time server set this boot; not applied"), "{}", missed.outcome);
        assert!(status.synchronized(), "the clock the boot set is still the clock");
        // The same answer a quarter of an hour off is inside the bound.
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL + 800, 0)), t0);
        assert_eq!(m.sets.borrow().len(), 1);
        assert!(keeper.status().missed.is_none(), "an applied answer clears the miss before it");
    }

    /// Answers that each stay within the bound do not carry the clock past
    /// it together, and fifteen minutes of what they moved it by are
    /// forgotten in six hours. An answer that puts the clock back where it
    /// was before a wrong one is taken.
    #[test]
    fn answers_within_the_bound_move_the_clock_no_further_than_it_together() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let hours = |n: u64| t0 + Duration::from_secs(n * 3600);
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        let server = [Target::of("10.0.2.2", "dhcp")];
        let answered = |keeper: &mut Keeper, by: i64, now: Instant| {
            let before = m.now().secs;
            keeper.check(&m, &server, &mut |_| Ok(reading(before + by, 0)), now);
            m.now().secs - before
        };
        assert_eq!(answered(&mut keeper, 600, t0), 600);
        assert_eq!(answered(&mut keeper, 600, t0), 0, "the two would come to twenty minutes");
        let missed = keeper.status().missed.clone().unwrap();
        assert!(missed.outcome.ends_with(", +600 s from this clock, which answers moved by +600 s in the last hours; not applied, and asked again in an hour"), "{}", missed.outcome);
        assert!(!keeper.due(t0 + Duration::from_secs(3500), 0) && keeper.due(hours(1), 0));
        assert_eq!(answered(&mut keeper, -600, t0), -600, "a right server after a wrong one");
        assert_eq!(answered(&mut keeper, -800, t0), -800);
        assert_eq!(answered(&mut keeper, -200, t0), 0, "nor the other way");
        assert_eq!(answered(&mut keeper, -600, hours(3)), 0, "450 s of the 800 are forgotten, and 350 stand");
        assert_eq!(answered(&mut keeper, -540, hours(3)), -540);
        assert_eq!(answered(&mut keeper, 899, hours(3)), 899, "back past where it was");
        assert_eq!(answered(&mut keeper, -899, hours(9)), -899, "all of it is forgotten by now, and no more than that");
        // The answer that first sets a clock counts for nothing.
        let mut unset = Keeper::new(record(Sync::Failed { server: "s".into(), reason: "r".into() }), Some(BUILT), t0, 0);
        assert_eq!(answered(&mut unset, 86_400, t0), 86_400);
        assert_eq!(answered(&mut unset, 899, t0), 899);
    }

    #[test]
    fn a_boot_without_a_network_takes_its_first_answer_whole() {
        // The clock is the build time, a guess; the network comes an hour
        // into the boot and the real time is months on.
        let m = Fake::at(BUILT + 3600);
        let t0 = Instant::now();
        let mut at_boot = record(Sync::Failed { server: "time.cloudflare.com".into(), reason: "no network card has an address yet".into() });
        at_boot.floored_from = Some(WOKE);
        let mut keeper = Keeper::new(at_boot, Some(BUILT), t0, 0);
        assert!(keeper.status().is_a_guess());
        keeper.check(&m, &[Target::of(DEFAULT_TIME_SERVER, "default")], &mut |_| Ok(reading(REAL, 0)), t0);
        assert_eq!(m.sets.borrow().len(), 1, "taken whole, however far: nothing had set this clock");
        assert_eq!(m.sets.borrow()[0].secs, REAL);
        assert!(keeper.status().synchronized() && !keeper.status().is_a_guess());
        // From now on the bound holds.
        keeper.check(&m, &[Target::of(DEFAULT_TIME_SERVER, "default")], &mut |_| Ok(reading(REAL + 86_400, 0)), t0);
        assert_eq!(m.sets.borrow().len(), 1);
    }

    #[test]
    fn a_failed_check_leaves_the_last_good_answer_standing() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        let server = [Target::of("192.168.1.1", "dhcp")];
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL, 100_000_000)), t0);
        keeper.check(&m, &server, &mut |_| Err(Miss::next("no answer within 5 s")), t0);
        let status = keeper.status();
        assert!(status.synchronized());
        assert_eq!(status.checked.as_ref().unwrap().outcome, "slewed", "the last good check is kept");
        assert_eq!(status.missed.as_ref().unwrap().outcome, "no answer within 5 s");
        // An answer earlier than the image was built is no answer either.
        keeper.check(&m, &server, &mut |_| Ok(reading(BUILT - 10, 0)), t0);
        assert!(keeper.status().missed.as_ref().unwrap().outcome.contains("earlier than this image was built"));
        assert!(m.sets.borrow().is_empty());
        // A clock that cannot be set says so and stays a miss.
        let stubborn = Fake { refuses_set: true, ..Fake::at(REAL) };
        keeper.check(&stubborn, &server, &mut |_| Ok(reading(REAL + 5, 0)), t0);
        assert!(keeper.status().missed.as_ref().unwrap().outcome.contains("could not be set"));
    }

    #[test]
    fn a_check_is_due_an_hour_after_an_answer_and_fifteen_minutes_after_a_failure() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let minutes = |n: u64| t0 + Duration::from_secs(n * 60);
        // A boot that set the clock: the next check is an hour on.
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 7);
        assert!(!keeper.due(minutes(59), 7));
        assert!(keeper.due(minutes(60), 7));
        // A boot that could not: a quarter of an hour.
        let mut unset = Keeper::new(record(Sync::Failed { server: "s".into(), reason: "r".into() }), Some(BUILT), t0, 7);
        assert!(!unset.due(minutes(14), 7));
        assert!(unset.due(minutes(15), 7));
        // After an answer inside a quarter of a second: an hour again.
        let server = [Target::of("192.168.1.1", "dhcp")];
        keeper.check(&m, &server, &mut |_| Ok(reading(REAL, 50_000_000)), minutes(60));
        assert!(!keeper.due(minutes(119), 7) && keeper.due(minutes(120), 7));
        // After a check that came to nothing: a quarter of an hour.
        keeper.check(&m, &server, &mut |_| Err(Miss::next("no answer")), minutes(120));
        assert!(!keeper.due(minutes(134), 7) && keeper.due(minutes(135), 7));
        // Nothing to ask from: the same wait.
        keeper.wait(minutes(135));
        assert!(!keeper.due(minutes(149), 7) && keeper.due(minutes(150), 7));
    }

    #[test]
    fn a_large_difference_brings_the_next_check_sooner() {
        // A clock that gains a third of a second in the hour is slewed, and
        // looked at again in a quarter of an hour: held by slews, not steps.
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let minutes = |n: u64| t0 + Duration::from_secs(n * 60);
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        keeper.check(&m, &[Target::of("192.168.1.1", "dhcp")], &mut |_| Ok(reading(REAL, 300_000_000)), t0);
        assert_eq!(m.slews.borrow().len(), 1);
        assert!(!keeper.due(minutes(14), 0) && keeper.due(minutes(15), 0));
    }

    #[test]
    fn a_network_that_returns_brings_a_check_at_once() {
        let t0 = Instant::now();
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 3);
        assert!(!keeper.due(t0 + Duration::from_secs(5), 3));
        // The net keeper counted an arrival or a return.
        assert!(keeper.due(t0 + Duration::from_secs(10), 4));
        // Once: the same count is no news.
        assert!(!keeper.due(t0 + Duration::from_secs(15), 4));
    }

    #[test]
    fn the_leases_time_servers_are_asked_before_the_default() {
        let leases = [lease_naming("192.168.1.1 192.168.1.5 192.168.1.9"), lease_naming("192.168.1.1 10.9.9.9")];
        let list = targets(&Kernel::Unset, &TimeSetting::Default, &leases).unwrap();
        assert_eq!(
            list.iter().map(|t| (t.named.as_str(), t.source)).collect::<Vec<_>>(),
            [("192.168.1.1", "dhcp"), ("192.168.1.5", "dhcp"), ("time.cloudflare.com", "default")],
            "two of the leases' servers, each once, then the default"
        );
        // No lease names one: the default alone.
        assert_eq!(targets(&Kernel::Unset, &TimeSetting::Default, &[]).unwrap().len(), 1);
    }

    #[test]
    fn the_operators_servers_replace_both_and_off_asks_nobody() {
        let leases = [lease_naming("192.168.1.1")];
        let mine = TimeSetting::Servers(vec!["ntp.example.org".into(), "10.0.2.2:11123".into()]);
        let list = targets(&Kernel::Unset, &mine, &leases).unwrap();
        assert_eq!(
            list.iter().map(|t| (t.named.as_str(), t.host.as_str(), t.port, t.source)).collect::<Vec<_>>(),
            [("ntp.example.org", "ntp.example.org", 123, "operator"), ("10.0.2.2:11123", "10.0.2.2", 11123, "operator")]
        );
        assert_eq!(targets(&Kernel::Unset, &TimeSetting::Off, &leases), None);
        // The kernel line decides for its boot, whatever is stored.
        assert_eq!(targets(&Kernel::Off, &mine, &leases), None);
        let line = targets(&Kernel::Named("10.0.2.2".into(), 12300), &TimeSetting::Off, &leases).unwrap();
        assert_eq!(line.iter().map(|t| (t.named.as_str(), t.source)).collect::<Vec<_>>(), [("10.0.2.2:12300", "kernel line")]);
    }

    #[test]
    fn at_boot_a_lease_server_that_is_silent_leaves_the_default_its_turn() {
        // The lease names a time server that says nothing; the next in the
        // list answers inside the boot's one wait, and the record names it.
        let at = |address: SocketAddr, source: &'static str| Target::of(&address.to_string(), source);
        let silent = server(1, |_| Vec::new());
        let good = server(1, |nonce| vec![answer(nonce, REAL).to_vec()]);
        let m = Fake::at(BUILT);
        let started = Instant::now();
        let status = sync_at_boot_from(&m, Some(&[at(silent, "dhcp"), at(good, "default")]), None, Some(BUILT), None);
        assert!(matches!(&status.sync, Sync::Synchronized { server, .. } if *server == good.to_string()), "{:?}", status.sync);
        assert_eq!(m.sets.borrow().len(), 1);
        assert!(started.elapsed() >= REPLY_WAIT && started.elapsed() < FETCH_WAIT, "the silent server had its short wait and no more: {:?}", started.elapsed());
        // Nobody answers: every server is named once, with its reason.
        let silent = server(1, |_| Vec::new());
        let (_held, closed) = closed_port();
        let status = sync_at_boot_from(&Fake::at(BUILT), Some(&[at(silent, "dhcp"), at(closed, "default")]), None, Some(BUILT), None);
        let Sync::Failed { server, reason } = &status.sync else { panic!("{:?}", status.sync) };
        assert_eq!(*server, format!("{silent}, {closed}"));
        assert!(reason.starts_with(&format!("{silent}: no answer within 1.5 s; {closed}: ")), "{reason}");
        assert_eq!(reason.matches("127.0.0.1").count(), 2, "an address is its own name and is said once: {reason}");
        // An empty list asks nobody, as off does.
        assert_eq!(sync_at_boot_from(&Fake::at(BUILT), Some(&[]), None, Some(BUILT), None).sync, Sync::Off);
        assert_eq!(sync_at_boot_from(&Fake::at(BUILT), None, None, Some(BUILT), None).sync, Sync::Off);
    }

    #[test]
    fn a_check_nobody_answered_names_every_server_once_and_every_source() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        let list = [Target::of("192.168.1.1", "dhcp"), Target::of("192.168.1.5", "dhcp"), Target::of(DEFAULT_TIME_SERVER, "default")];
        keeper.check(
            &m,
            &list,
            &mut |t| Err(Miss::next(if t.source == "dhcp" { format!("{}:123: no answer within 1.5 s", t.host) } else { "the name could not be resolved: no such name".to_string() })),
            t0,
        );
        let missed = keeper.status().missed.clone().unwrap();
        assert_eq!(missed.server, "192.168.1.1, 192.168.1.5, time.cloudflare.com");
        assert_eq!(missed.source, "dhcp, default");
        assert_eq!(
            missed.outcome,
            "192.168.1.1:123: no answer within 1.5 s; 192.168.1.5:123: no answer within 1.5 s; time.cloudflare.com: the name could not be resolved: no such name"
        );
        // One server alone needs no name in front of its reason.
        keeper.check(&m, &list[2..], &mut |_| Err(Miss::next("no answer within 5 s")), t0);
        assert_eq!(keeper.status().missed.as_ref().unwrap().outcome, "no answer within 5 s");
    }

    #[test]
    fn a_kiss_of_death_rests_that_server_for_a_day() {
        let m = Fake::at(REAL);
        let t0 = Instant::now();
        let hours = |n: u64| t0 + Duration::from_secs(n * 3600);
        let mut keeper = Keeper::new(set_at_boot(), Some(BUILT), t0, 0);
        let list = [Target::of("192.168.1.1", "dhcp"), Target::of(DEFAULT_TIME_SERVER, "default")];
        let asked = RefCell::new(Vec::new());
        let mut ask = |t: &Target| {
            asked.borrow_mut().push(t.named.clone());
            if t.source == "dhcp" { Err(Miss { reason: "the server declined the request (kiss code DENY)".into(), stop: true }) } else { Ok(reading(REAL, 10_000_000)) }
        };
        keeper.check(&m, &list, &mut ask, t0);
        assert_eq!(*asked.borrow(), ["192.168.1.1", "time.cloudflare.com"], "the next server is asked in the same check");
        assert!(keeper.status().checked.is_some());
        // An hour on, and twenty-three: the server that said stay away is not asked.
        keeper.check(&m, &list, &mut ask, hours(1));
        keeper.check(&m, &list, &mut ask, hours(23));
        assert_eq!(asked.borrow().iter().filter(|n| *n == "192.168.1.1").count(), 1);
        // A day on it is asked again: months of uptime do not go without it.
        keeper.check(&m, &list, &mut ask, hours(25));
        assert_eq!(asked.borrow().iter().filter(|n| *n == "192.168.1.1").count(), 2);
    }
}
