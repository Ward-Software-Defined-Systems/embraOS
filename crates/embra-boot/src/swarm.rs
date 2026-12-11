//! The swarm's contract (experimental): what embrad, the brain, the web
//! console and the swarm service (`embra-swarmd`) share.
//!
//! The service is the one program of the OS that talks to other embraOS
//! instances: on the bus, a multicast group on every card, and on links,
//! TLS between two members of an epoch. It runs only while the operator
//! switched the swarm on. This module holds the ports and the group it
//! speaks on, where its files are, and two records with one strict parser
//! each: the operator's setting, which the brain writes and embrad follows,
//! and what embrad made of the service, which the brain and the web console
//! read.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

/// The operator's setting, on STATE: the brain writes it (`/swarm on`,
/// `/swarm off`, the page's switch), embrad reads its content at each look.
pub const SETTINGS_PATH: &str = "/embra/state/swarm/settings";

/// What embrad made of the service, for the brain and the web console. Its
/// first record of a boot is written before the services start, so a
/// reader never takes a missing record for a machine without embrad.
pub const STATUS_PATH: &str = "/run/embra/swarm-status";

/// The machines this one was paired with, on STATE: the brain writes it and
/// hands it to the service. An invitation between two machines that know
/// each other needs no pairing code.
pub const KNOWN_PATH: &str = "/embra/state/swarm/known";

/// The service's program in the root filesystem.
pub const PROGRAM: &str = "/usr/bin/embra-swarmd";

/// The name the service has in every list of the OS's services: its log,
/// its status pill, its certificate's common name.
pub const SERVICE_NAME: &str = "embra-swarmd";

/// The service's log.
pub const LOG_PATH: &str = "/embra/ephemeral/embra-swarmd.log";

/// Where the service keeps an epoch's charter and logs, on DATA. The
/// machine's own: in no snapshot, and no tool reads it.
pub const DATA_DIR: &str = "/embra/data/swarm";

/// The user and the group the service runs as: an id of its own, so that no
/// other process of the OS that does not run as root can signal or trace
/// it. It holds the epoch's key in memory.
pub const SERVICE_ID: u32 = 3346;

/// The bus: one multicast group of the IPv4 Local Scope (RFC 2365), on
/// every card that has an address, with a TTL of 1.
pub const BUS_GROUP_V4: Ipv4Addr = Ipv4Addr::new(239, 255, 33, 46);

/// The bus over IPv6: one group, on every card that has a link and a
/// link-local address, with a hop limit of 1. A transient group of link
/// scope (`ff12`, RFC 4291 2.7) whose group id lies in the range RFC 3307
/// (4.3) keeps apart from the ones IANA assigns, so that its Ethernet
/// address (`33:33`, then the group id's four bytes: RFC 2464 7) is no
/// assigned group's. The port is [`BUS_PORT`] on both families.
pub const BUS_GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff12, 0, 0, 0, 0, 0, 0x8000, 0x3346);

/// The bus's UDP port. The swarm page's TCP port is the same number
/// (`web::SWARM_PORT`).
pub const BUS_PORT: u16 = 3346;

/// The TCP port links between members are accepted on, on every interface.
pub const LINK_PORT: u16 = 3347;

/// The service's gRPC port for the brain and the web console, on loopback.
pub const LOOPBACK_PORT: u16 = 50003;

/// The members an epoch has at most.
pub const MAX_MEMBERS: usize = 16;

/// The service's loopback address as a client dials it.
pub fn loopback_url() -> String {
    format!("http://127.0.0.1:{LOOPBACK_PORT}")
}

// ---------------------------------------------------------------------------
// The setting

/// Whether the operator switched the swarm on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    On,
    Off,
}

impl Switch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Switch::On => "on",
            Switch::Off => "off",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "on" => Some(Switch::On),
            "off" => Some(Switch::Off),
            _ => None,
        }
    }
}

/// The record's lines that are neither blank nor a comment, as key and
/// value. A line without `=` is an error that names it.
fn settings_of(text: &str) -> Result<Vec<(&str, &str)>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{line}: not a key and a value"));
        };
        out.push((key.trim(), value.trim()));
    }
    Ok(out)
}

/// The setting a record's text holds. A record with no `swarm` line is
/// off. A key or a value this release does not know is an error, so a
/// record a later release wrote is never half read: embrad leaves the
/// service off and says why.
pub fn parse_settings(text: &str) -> Result<Switch, String> {
    let mut switch = None;
    for (key, value) in settings_of(text)? {
        match key {
            "swarm" => {
                if switch.is_some() {
                    return Err("swarm: named twice".to_string());
                }
                switch = Some(Switch::parse(value).ok_or_else(|| format!("swarm={value}: neither on nor off"))?);
            }
            _ => return Err(format!("{key}={value}: not a setting this release knows")),
        }
    }
    Ok(switch.unwrap_or(Switch::Off))
}

/// The setting's text.
pub fn settings_text(switch: Switch) -> String {
    format!(
        "# embraOS-Epoch-Swarm (experimental), written by /swarm. embrad follows a change within seconds.\nswarm={}\n",
        switch.as_str()
    )
}

/// The setting on this machine: no file is off.
pub fn read_settings(path: &Path) -> Result<Switch, String> {
    match read_record(path, "the swarm's setting")? {
        Some(text) => parse_settings(&text),
        None => Ok(Switch::Off),
    }
}

/// Writes the setting whole.
pub fn write_settings(path: &Path, switch: Switch) -> std::io::Result<()> {
    write_whole(path, &settings_text(switch))
}

// ---------------------------------------------------------------------------
// The status

/// What embrad made of the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// The operator's setting is off: no process, no socket.
    Off,
    /// `embra.swarm=0` on the kernel line: no swarm service in this boot,
    /// whatever the setting says.
    Disabled,
    /// Started, and not answering yet.
    Starting,
    /// It answers on its loopback port.
    Running,
    /// It ended before it answered, as often as embrad tries: left until
    /// the setting changes.
    Halted,
    /// It cannot be started: no program in this image, a setting that
    /// cannot be read.
    Unavailable,
}

impl ServiceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ServiceState::Off => "off",
            ServiceState::Disabled => "disabled",
            ServiceState::Starting => "starting",
            ServiceState::Running => "running",
            ServiceState::Halted => "halted",
            ServiceState::Unavailable => "unavailable",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            ServiceState::Off,
            ServiceState::Disabled,
            ServiceState::Starting,
            ServiceState::Running,
            ServiceState::Halted,
            ServiceState::Unavailable,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }

    /// Whether a client of the service has anything to wait for: it runs,
    /// or it was started and will answer.
    pub const fn is_coming(self) -> bool {
        matches!(self, ServiceState::Starting | ServiceState::Running)
    }
}

/// embrad's record of the service: its state, and for a state that needs
/// one, the reason in a sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: ServiceState,
    pub reason: Option<String>,
}

impl Status {
    pub fn of(state: ServiceState) -> Self {
        Self { state, reason: None }
    }

    pub fn because(state: ServiceState, reason: impl Into<String>) -> Self {
        Self { state, reason: Some(reason.into()) }
    }
}

/// A reason on one line: a record is line by line, and a reason comes from
/// an error's text.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The status's text.
pub fn status_text(status: &Status) -> String {
    let mut text = format!("state={}\n", status.state.as_str());
    if let Some(reason) = status.reason.as_deref().map(one_line).filter(|r| !r.is_empty()) {
        text.push_str(&format!("reason={reason}\n"));
    }
    text
}

/// The status a record's text holds. Strict, as the setting's parser is: a
/// record of another release's shape is an error, never half read.
pub fn parse_status(text: &str) -> Result<Status, String> {
    let (mut state, mut reason) = (None, None);
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{line}: not a key and a value"));
        };
        match key {
            "state" if state.is_none() => {
                state = Some(ServiceState::parse(value).ok_or_else(|| format!("state={value}: not a state this release knows"))?);
            }
            "reason" if reason.is_none() => reason = Some(value.to_string()),
            "state" | "reason" => return Err(format!("{key}: named twice")),
            _ => return Err(format!("{key}={value}: not a line this release knows")),
        }
    }
    match state {
        Some(state) => Ok(Status { state, reason }),
        None => Err("no state".to_string()),
    }
}

/// The status on this machine: `None` when there is no record, which is a
/// machine without embrad (a development host).
pub fn read_status(path: &Path) -> Result<Option<Status>, String> {
    match read_record(path, "the swarm service's status")? {
        Some(text) => parse_status(&text).map(Some),
        None => Ok(None),
    }
}

/// Writes the status whole.
pub fn write_status(path: &Path, status: &Status) -> std::io::Result<()> {
    write_whole(path, &status_text(status))
}

// ---------------------------------------------------------------------------
// Files

/// A record written whole: a temporary file beside it, synced and renamed
/// over, so a reader finds the old record or the new one.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

/// A record's text, or `None` when there is no file.
fn read_record(path: &Path, what: &str) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{what} could not be read: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-boot-swarm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The setting is one line, `swarm=on` or `swarm=off`, and a machine
    /// that never wrote one has the swarm off: nothing of this feature runs
    /// until its operator asks for it.
    #[test]
    fn the_swarms_record_says_on_or_off_and_no_file_is_off() {
        let dir = scratch("setting");
        let path = dir.join("swarm").join("settings");
        assert_eq!(read_settings(&path), Ok(Switch::Off), "no file");

        write_settings(&path, Switch::On).unwrap();
        assert_eq!(read_settings(&path), Ok(Switch::On));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().last(), Some("swarm=on"));
        write_settings(&path, Switch::Off).unwrap();
        assert_eq!(read_settings(&path), Ok(Switch::Off));
        assert!(!dir.join("swarm").join("settings.tmp").exists(), "written whole: no temporary file is left");

        assert_eq!(parse_settings("# a comment alone\n\n"), Ok(Switch::Off), "a record that names no switch");
        assert_eq!(parse_settings("  swarm = on  \n"), Ok(Switch::On));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A record this release cannot read whole is an error that names the
    /// line: a later release's setting is never taken for "on" or for
    /// "off" by half.
    #[test]
    fn a_setting_this_release_does_not_know_is_an_error_that_names_it() {
        for (text, named) in [
            ("swarm=maybe\n", "swarm=maybe: neither on nor off"),
            ("swarm=on\nswarm=off\n", "swarm: named twice"),
            ("swarm=on\nmdns=on\n", "mdns=on: not a setting this release knows"),
            ("swarm on\n", "swarm on: not a key and a value"),
        ] {
            assert_eq!(parse_settings(text), Err(named.to_string()), "{text:?}");
        }
    }

    /// embrad's record of the service reads back as written, state by state,
    /// with its reason on one line.
    #[test]
    fn the_status_is_written_whole_and_reads_back() {
        let dir = scratch("status");
        let path = dir.join("swarm-status");
        assert_eq!(read_status(&path), Ok(None), "no record: a machine without embrad");

        for state in [
            ServiceState::Off,
            ServiceState::Disabled,
            ServiceState::Starting,
            ServiceState::Running,
            ServiceState::Halted,
            ServiceState::Unavailable,
        ] {
            assert_eq!(ServiceState::parse(state.as_str()), Some(state));
            let status = Status::of(state);
            write_status(&path, &status).unwrap();
            assert_eq!(read_status(&path), Ok(Some(status)), "{state:?}");
        }
        let halted = Status::because(ServiceState::Halted, "it ended three times\nbefore it answered: exit code 1");
        write_status(&path, &halted).unwrap();
        assert_eq!(
            read_status(&path),
            Ok(Some(Status::because(ServiceState::Halted, "it ended three times before it answered: exit code 1"))),
            "a reason is one line"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);

        assert_eq!(parse_status(""), Err("no state".to_string()));
        assert_eq!(parse_status("state=dancing\n"), Err("state=dancing: not a state this release knows".to_string()));
        assert_eq!(parse_status("state=off\nepoch=1\n"), Err("epoch=1: not a line this release knows".to_string()));
        assert_eq!(parse_status("state=off\nstate=off\n"), Err("state: named twice".to_string()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A client waits for a service that was started or runs, and for no
    /// other: the brain's link and the page say at once that the swarm is
    /// off, disabled, halted or unavailable.
    #[test]
    fn a_client_waits_for_a_service_that_is_coming_and_for_no_other() {
        assert!(ServiceState::Starting.is_coming() && ServiceState::Running.is_coming());
        for state in [ServiceState::Off, ServiceState::Disabled, ServiceState::Halted, ServiceState::Unavailable] {
            assert!(!state.is_coming(), "{state:?}");
        }
    }

    /// The numbers the service is started with and the pages are reached
    /// on: the bus and the swarm page share one number, on UDP and on TCP,
    /// and the loopback port follows the brain's.
    #[test]
    fn the_swarms_ports_and_group_are_the_ones_the_manual_names() {
        assert_eq!((BUS_PORT, LINK_PORT, LOOPBACK_PORT), (3346, 3347, 50003));
        assert_eq!(BUS_PORT, crate::web::SWARM_PORT, "one number: the page on TCP, the bus on UDP");
        assert_eq!(BUS_GROUP_V4.to_string(), "239.255.33.46");
        assert!(BUS_GROUP_V4.is_multicast() && BUS_GROUP_V4.octets()[..2] == [239, 255], "the IPv4 Local Scope");
        assert_eq!(BUS_GROUP_V6.to_string(), "ff12::8000:3346");
        assert_eq!(loopback_url(), "http://127.0.0.1:50003");
        assert_eq!(SERVICE_ID, 3346);
    }

    /// The IPv6 group is one that no authority assigns and that leaves no
    /// link: transient and of link scope (RFC 4291 2.7), its group id in
    /// the range RFC 3307 (4.3) keeps for groups that are not assigned,
    /// and nothing between the scope and the group id, so the group id
    /// alone is its Ethernet address (RFC 2464 7).
    #[test]
    fn the_ipv6_group_is_a_transient_group_of_link_scope_outside_the_assigned_ids() {
        let octets = BUS_GROUP_V6.octets();
        assert!(BUS_GROUP_V6.is_multicast());
        assert_eq!(octets[1] >> 4, 0b0001, "its flags: no rendezvous point, no prefix, transient");
        assert_eq!(octets[1] & 0x0f, 2, "its scope: the link");
        let group_id = u32::from_be_bytes([octets[12], octets[13], octets[14], octets[15]]);
        assert!(group_id >= 0x8000_0000, "outside 0x00000001 to 0x7FFFFFFF, which IANA assigns");
        assert!(octets[2..12].iter().all(|byte| *byte == 0));
        assert_eq!([0x33, 0x33, octets[12], octets[13], octets[14], octets[15]], [0x33, 0x33, 0x80, 0x00, 0x33, 0x46], "its Ethernet address");
    }
}
