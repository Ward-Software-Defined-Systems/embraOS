//! mDNS (experimental): the machine answers to its name under `.local` on
//! the networks its cards are on, and announces its consoles by DNS-SD, while
//! the operator has it switched on (`/network mdns on`, the `mdns=on` line of
//! the network's settings). The responder is a part of the swarm service
//! (`embra-swarmd`), which embrad keeps while the swarm or mDNS is on; this
//! module holds what embrad, the service, the brain and the web console
//! share: the port and the groups, and embrad's record of the responder.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use crate::swarm::{read_record, write_whole};

/// mDNS's port (RFC 6762 3), on UDP.
pub const PORT: u16 = 5353;
/// mDNS's two groups: IPv4's, and IPv6's of link scope.
pub const GROUP_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);

/// embrad's record of the responder, in `/run`.
pub const STATUS_PATH: &str = "/run/embra/mdns-status";

/// What embrad made of the responder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The operator's switch is off: nothing answers, nothing is announced.
    Off,
    /// `embra.swarm=0` on the kernel line: no swarm service in this boot,
    /// and the responder is part of it.
    Disabled,
    /// The service was started and does not say yet.
    Starting,
    /// It asks whether another machine holds the name before it answers.
    Probing,
    /// It answers to the name.
    Running,
    /// Another machine answers to the name: the responder stopped, and the
    /// operator names the machine (`/network hostname`).
    Conflict,
    /// It cannot run: no name to answer to, or a service that does not start.
    Unavailable,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Disabled => "disabled",
            State::Starting => "starting",
            State::Probing => "probing",
            State::Running => "running",
            State::Conflict => "conflict",
            State::Unavailable => "unavailable",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [State::Off, State::Disabled, State::Starting, State::Probing, State::Running, State::Conflict, State::Unavailable].into_iter().find(|state| state.as_str() == text)
    }
}

/// embrad's record: the state, the name the machine answers to (or would),
/// and for a state that needs one, the reason in a sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub name: Option<String>,
    pub reason: Option<String>,
}

impl Status {
    pub fn of(state: State) -> Self {
        Self { state, name: None, reason: None }
    }

    /// The name the machine answers to under `.local`, or is about to: the
    /// record's while the responder starts, asks or runs. None on a
    /// conflict, when the name is another machine's, and while mDNS is off,
    /// held off or cannot run. The banner and the web console give it a
    /// URL (`crate::web::page_urls`).
    pub fn name_in_use(&self) -> Option<&str> {
        matches!(self.state, State::Starting | State::Probing | State::Running).then_some(self.name.as_deref()).flatten()
    }
}

/// The name in use on this machine ([`Status::name_in_use`]), from its
/// record; `None` without one.
pub fn name_in_use(path: &Path) -> Option<String> {
    read_status(path).ok().flatten().and_then(|status| status.name_in_use().map(str::to_string))
}

/// The record's text: one key a line.
pub fn status_text(status: &Status) -> String {
    let mut text = format!("state={}\n", status.state.as_str());
    if let Some(name) = status.name.as_deref().filter(|name| crate::names::local_name_ok(name)) {
        text.push_str(&format!("name={name}\n"));
    }
    if let Some(reason) = status.reason.as_deref().map(|r| r.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|r| !r.is_empty()) {
        text.push_str(&format!("reason={reason}\n"));
    }
    text
}

/// The status a record's text holds. Strict: a record of another release's
/// shape is an error, never half read.
pub fn parse_status(text: &str) -> Result<Status, String> {
    let (mut state, mut name, mut reason) = (None, None, None);
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{line}: not a key and a value"));
        };
        match key {
            "state" if state.is_none() => state = Some(State::parse(value).ok_or_else(|| format!("state={value}: not a state this release knows"))?),
            "name" if name.is_none() => {
                if !crate::names::local_name_ok(value) {
                    return Err(format!("name={value}: not a name under .local"));
                }
                name = Some(value.to_string());
            }
            "reason" if reason.is_none() => reason = Some(value.to_string()),
            "state" | "name" | "reason" => return Err(format!("{key}: named twice")),
            _ => return Err(format!("{key}={value}: not a line this release knows")),
        }
    }
    let state = state.ok_or("no state")?;
    Ok(Status { state, name, reason })
}

/// The record on this machine: `None` without one (a release from before
/// mDNS, or a machine without embrad).
pub fn read_status(path: &Path) -> Result<Option<Status>, String> {
    match read_record(path, "mDNS's status")? {
        Some(text) => parse_status(&text).map(Some),
        None => Ok(None),
    }
}

/// Writes the record whole.
pub fn write_status(path: &Path, status: &Status) -> std::io::Result<()> {
    write_whole(path, &status_text(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The record is written whole and reads back as it was written, for
    /// every state; a record of another shape is an error that names what
    /// it is not.
    #[test]
    fn the_responders_record_is_written_whole_and_reads_back() {
        for state in [State::Off, State::Disabled, State::Starting, State::Probing, State::Running, State::Conflict, State::Unavailable] {
            let status = Status { state, name: Some("embraos-3fa9.local".into()), reason: Some("a reason,\n on two lines".into()) };
            let back = parse_status(&status_text(&status)).unwrap();
            assert_eq!((back.state, back.name.as_deref(), back.reason.as_deref()), (state, Some("embraos-3fa9.local"), Some("a reason, on two lines")));
        }
        assert_eq!(status_text(&Status::of(State::Off)), "state=off\n");
        for (text, why) in [
            ("", "no state"),
            ("state=asleep\n", "state=asleep: not a state this release knows"),
            ("state=off\nstate=off\n", "state: named twice"),
            ("state=running\nname=orrery\n", "name=orrery: not a name under .local"),
            ("state=running\nport=5353\n", "port=5353: not a line this release knows"),
            ("state running\n", "state running: not a key and a value"),
        ] {
            assert_eq!(parse_status(text), Err(why.to_string()), "{text:?}");
        }
        let dir = std::env::temp_dir().join(format!("embra-boot-mdns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("mdns-status");
        assert_eq!(read_status(&path), Ok(None));
        let status = Status { state: State::Running, name: Some("orrery.local".into()), reason: None };
        write_status(&path, &status).unwrap();
        assert_eq!(read_status(&path), Ok(Some(status)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// mDNS's own numbers (RFC 6762 3 and 5): the port and the two groups.
    #[test]
    fn the_port_and_the_groups_are_mdns_own() {
        assert_eq!((PORT, GROUP_V4.to_string(), GROUP_V6.to_string()), (5353, "224.0.0.251".to_string(), "ff02::fb".to_string()));
        assert!(GROUP_V4.is_multicast() && GROUP_V6.is_multicast());
    }
}
