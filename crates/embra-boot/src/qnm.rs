//! embraOS-QNM's contract (experimental): what embrad, the brain, the web
//! console and the QNM service (`embra-qnmd`) share.
//!
//! The service works from the sealed soul: it builds an algebra from the
//! soul's graph, keeps a picture of what the OS's programs tell it of the
//! machine and the conversation, learns from that while every session is
//! idle, and scores tool calls. It runs while the operator switched it on
//! (`/qnm on`) and a soul is sealed. Switched on, it changes nothing of a
//! turn. What it may change is four parts, each a switch of its own and
//! each off until the operator turns it on ([`Part`]).
//!
//! This module holds the service's port, where its files are, and two
//! records with one strict parser each: the operator's settings, which the
//! brain writes and embrad and the brain follow, and what embrad made of
//! the service, which the brain and the web console read.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;

use crate::swarm::{read_record, write_whole};

/// The operator's settings, on STATE: the brain writes them (`/qnm`),
/// embrad reads their content at each look. Root's, on a partition the
/// service writes nothing on: the service never switches a part on. They
/// are the instance's, in a backup like the rest of STATE.
pub const SETTINGS_PATH: &str = "/embra/state/qnm/settings";

/// What embrad made of the service, for the brain and the web console. Its
/// first record of a boot is written before the services start, so a
/// reader never takes a missing record for a machine without embrad.
pub const STATUS_PATH: &str = "/run/embra/qnm-status";

/// The service's program in the root filesystem.
pub const PROGRAM: &str = "/usr/bin/embra-qnmd";

/// The name the service has in every list of the OS's services: its log,
/// its status pill, its certificate's common name.
pub const SERVICE_NAME: &str = "embra-qnmd";

/// The service's log.
pub const LOG_PATH: &str = "/embra/ephemeral/embra-qnmd.log";

/// Where the service keeps what it learned, at DATA's root beside the
/// swarm's files: its own directory and nobody else's, with a directory a
/// soul in it. It is the machine's own, as those are: in no backup, left
/// where it is by a restore, and gone with a wipe of DATA, which takes the
/// soul too.
pub const STORE_DIR: &str = "/embra/data/qnm";

/// The user and the group the service runs as: an id of its own, so that
/// it reads nothing of the OS but what it is handed, and no other process
/// that does not run as root can signal or trace it.
pub const SERVICE_ID: u32 = 50004;

/// The service's gRPC port, on loopback.
pub const LOOPBACK_PORT: u16 = 50004;
/// What the service takes at most from the signal that ends it to its end: it writes the arena
/// and what was recorded, and closes its port. embrad's grace for a child it stops is above it,
/// and each of the two holds the other to this figure where it is built.
pub const ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(3);

/// The service's loopback address as a client dials it, over TLS under the
/// service's own name (`embra_common::tls`).
pub const LOOPBACK: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, LOOPBACK_PORT));

// ---------------------------------------------------------------------------
// The settings

/// What the service may change in a turn: four parts, each the operator's
/// to switch, each off until they do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// A block in front of the operator's message that says how the service
    /// stands.
    Readout,
    /// Memories the service predicts join what retrieval found.
    Foresight,
    /// A tool call the service scores badly is refused, or judged first.
    Gate,
    /// Memories are promoted and superseded when the service says an epoch
    /// of the conversation ended.
    Upkeep,
}

impl Part {
    pub const ALL: [Part; 4] = [Part::Readout, Part::Foresight, Part::Gate, Part::Upkeep];

    pub const fn as_str(self) -> &'static str {
        match self {
            Part::Readout => "readout",
            Part::Foresight => "foresight",
            Part::Gate => "gate",
            Part::Upkeep => "upkeep",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Part::ALL.into_iter().find(|part| part.as_str() == text)
    }
}

/// The operator's settings: whether the service runs, and which of its
/// parts are switched on. A part that is on does nothing while the service
/// is off ([`Settings::in_force`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub on: bool,
    pub readout: bool,
    pub foresight: bool,
    pub gate: bool,
    pub upkeep: bool,
}

impl Settings {
    /// Whether the operator switched `part` on.
    pub const fn part(&self, part: Part) -> bool {
        match part {
            Part::Readout => self.readout,
            Part::Foresight => self.foresight,
            Part::Gate => self.gate,
            Part::Upkeep => self.upkeep,
        }
    }

    pub fn set(&mut self, part: Part, on: bool) {
        match part {
            Part::Readout => self.readout = on,
            Part::Foresight => self.foresight = on,
            Part::Gate => self.gate = on,
            Part::Upkeep => self.upkeep = on,
        }
    }

    /// Whether `part` may change a turn: it is on, and so is the service.
    pub const fn in_force(&self, part: Part) -> bool {
        self.on && self.part(part)
    }
}

const fn word(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn switch(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("{key}={value}: neither on nor off")),
    }
}

/// The settings a record's text holds. A line that is missing is off. A
/// key or a value this release does not know is an error, so a record a
/// later release wrote is never half read: embrad leaves the service off,
/// the brain every part, and both say why.
pub fn parse_settings(text: &str) -> Result<Settings, String> {
    let mut settings = Settings::default();
    let mut seen: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{line}: not a key and a value"));
        };
        let (key, value) = (key.trim(), value.trim());
        if seen.contains(&key) {
            return Err(format!("{key}: named twice"));
        }
        match (key, Part::parse(key)) {
            ("qnm", _) => settings.on = switch(key, value)?,
            (_, Some(part)) => settings.set(part, switch(key, value)?),
            _ => return Err(format!("{key}={value}: not a setting this release knows")),
        }
        seen.push(key);
    }
    Ok(settings)
}

/// The settings' text.
pub fn settings_text(settings: &Settings) -> String {
    let mut text = format!("# embraOS-QNM (experimental), written by /qnm. embrad follows a change within seconds.\nqnm={}\n", word(settings.on));
    for part in Part::ALL {
        text.push_str(&format!("{}={}\n", part.as_str(), word(settings.part(part))));
    }
    text
}

/// The settings on this machine: no file is everything off.
pub fn read_settings(path: &Path) -> Result<Settings, String> {
    match read_record(path, "embraOS-QNM's settings")? {
        Some(text) => parse_settings(&text),
        None => Ok(Settings::default()),
    }
}

/// Writes the settings whole.
pub fn write_settings(path: &Path, settings: &Settings) -> std::io::Result<()> {
    write_whole(path, &settings_text(settings))
}

// ---------------------------------------------------------------------------
// The status

/// What embrad made of the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// The operator's setting is off: no process, no socket.
    Off,
    /// `embra.qnm=0` on the kernel line: no QNM service in this boot,
    /// whatever the setting says.
    Disabled,
    /// Switched on, and no soul is sealed yet: started once one is.
    Waiting,
    /// Started, and not answering yet.
    Starting,
    /// It answers on its loopback port: what it says of itself is
    /// [`Status::said`].
    Running,
    /// It ended before it answered, or its invariant check failed, as often
    /// as embrad tries: left until the setting or the soul changes.
    Halted,
    /// It cannot be started: no program in this image, settings that
    /// cannot be read, a directory that cannot be made its own.
    Unavailable,
}

impl ServiceState {
    const ALL: [ServiceState; 7] = [
        ServiceState::Off,
        ServiceState::Disabled,
        ServiceState::Waiting,
        ServiceState::Starting,
        ServiceState::Running,
        ServiceState::Halted,
        ServiceState::Unavailable,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ServiceState::Off => "off",
            ServiceState::Disabled => "disabled",
            ServiceState::Waiting => "waiting",
            ServiceState::Starting => "starting",
            ServiceState::Running => "running",
            ServiceState::Halted => "halted",
            ServiceState::Unavailable => "unavailable",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        ServiceState::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// Whether a client of the service has anything to dial: it runs, or it
    /// was started and will answer.
    pub const fn is_coming(self) -> bool {
        matches!(self, ServiceState::Starting | ServiceState::Running)
    }
}

/// How the service stands by its own word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// It runs and works from nothing: the soul it was handed is one it
    /// cannot work from, and [`Said::reason`] says why.
    Standby,
    /// It works from the soul, and no learned model passed its check yet:
    /// generation 0.
    Unadmitted,
    /// A learned model passed its check and is the one in use.
    Admitted,
    /// Its stored models could not be read, and it works from a new one.
    Degraded,
}

impl Standing {
    const ALL: [Standing; 4] = [Standing::Standby, Standing::Unadmitted, Standing::Admitted, Standing::Degraded];

    pub const fn as_str(self) -> &'static str {
        match self {
            Standing::Standby => "standby",
            Standing::Unadmitted => "unadmitted",
            Standing::Admitted => "admitted",
            Standing::Degraded => "degraded",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Standing::ALL.into_iter().find(|standing| standing.as_str() == text)
    }
}

/// What the service said of itself at embrad's last look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub standing: Standing,
    /// Why it stands by, in the service's sentence.
    pub reason: Option<String>,
    /// The learned model in use: 0 until one is admitted.
    pub generation: u64,
    /// How many recorded transitions the service holds to learn from.
    pub ring: u64,
    /// How many nodes its picture of the machine and the conversation has.
    pub nodes: u32,
}

/// embrad's record of the service: its state, for a state that needs one
/// the reason in a sentence, and while it runs what it said of itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: ServiceState,
    pub reason: Option<String>,
    pub said: Option<Said>,
}

impl Status {
    pub fn of(state: ServiceState) -> Self {
        Self { state, reason: None, said: None }
    }

    pub fn because(state: ServiceState, reason: impl Into<String>) -> Self {
        Self { state, reason: Some(reason.into()), said: None }
    }

    /// Running, with what the service said.
    pub fn running(said: Said) -> Self {
        Self { state: ServiceState::Running, reason: None, said: Some(said) }
    }

    /// Whether a learned model is in use, by the service's own word.
    pub fn admitted(&self) -> bool {
        self.state == ServiceState::Running && self.said.as_ref().is_some_and(|said| said.standing == Standing::Admitted)
    }
}

/// A reason on one line: a record is line by line, and a reason comes from
/// an error's text or from another program.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The status's text.
pub fn status_text(status: &Status) -> String {
    let mut text = format!("state={}\n", status.state.as_str());
    if let Some(reason) = status.reason.as_deref().map(one_line).filter(|r| !r.is_empty()) {
        text.push_str(&format!("reason={reason}\n"));
    }
    if let Some(said) = &status.said {
        text.push_str(&format!("standing={}\n", said.standing.as_str()));
        if let Some(why) = said.reason.as_deref().map(one_line).filter(|r| !r.is_empty()) {
            text.push_str(&format!("standing_reason={why}\n"));
        }
        text.push_str(&format!("generation={}\nring={}\nnodes={}\n", said.generation, said.ring, said.nodes));
    }
    text
}

/// The status a record's text holds. Strict, as the settings' parser is: a
/// record of another release's shape is an error, never half read.
pub fn parse_status(text: &str) -> Result<Status, String> {
    let (mut state, mut reason, mut standing, mut why) = (None, None, None, None);
    let (mut generation, mut ring, mut nodes) = (None, None, None);
    let mut seen: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{line}: not a key and a value"));
        };
        if seen.contains(&key) {
            return Err(format!("{key}: named twice"));
        }
        let number = || format!("{key}={value}: not a number");
        match key {
            "state" => state = Some(ServiceState::parse(value).ok_or_else(|| format!("state={value}: not a state this release knows"))?),
            "reason" => reason = Some(value.to_string()),
            "standing" => standing = Some(Standing::parse(value).ok_or_else(|| format!("standing={value}: not a standing this release knows"))?),
            "standing_reason" => why = Some(value.to_string()),
            "generation" => generation = Some(value.parse::<u64>().map_err(|_| number())?),
            "ring" => ring = Some(value.parse::<u64>().map_err(|_| number())?),
            "nodes" => nodes = Some(value.parse::<u32>().map_err(|_| number())?),
            _ => return Err(format!("{key}={value}: not a line this release knows")),
        }
        seen.push(key);
    }
    let Some(state) = state else {
        return Err("no state".to_string());
    };
    let said = match (standing, generation, ring, nodes) {
        (Some(standing), Some(generation), Some(ring), Some(nodes)) => Some(Said { standing, reason: why, generation, ring, nodes }),
        (None, None, None, None) if why.is_none() => None,
        _ => return Err("what the service said is not whole".to_string()),
    };
    if said.is_some() && state != ServiceState::Running {
        return Err(format!("state={}: a service that does not run said nothing", state.as_str()));
    }
    Ok(Status { state, reason, said })
}

/// The status on this machine: `None` when there is no record, which is a
/// machine without embrad (a development host).
pub fn read_status(path: &Path) -> Result<Option<Status>, String> {
    match read_record(path, "the QNM service's status")? {
        Some(text) => parse_status(&text).map(Some),
        None => Ok(None),
    }
}

/// Writes the status whole.
pub fn write_status(path: &Path, status: &Status) -> std::io::Result<()> {
    write_whole(path, &status_text(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-boot-qnm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A machine that never wrote the settings has the service off and
    /// every part off: nothing of this feature runs, and nothing of a turn
    /// changes, until its operator asks for it.
    #[test]
    fn no_file_is_everything_off_and_the_settings_read_back_as_written() {
        let dir = scratch("settings");
        let path = dir.join("qnm").join("settings");
        assert_eq!(read_settings(&path), Ok(Settings::default()), "no file");
        assert_eq!(Settings::default(), Settings { on: false, readout: false, foresight: false, gate: false, upkeep: false });

        let mut settings = Settings { on: true, ..Settings::default() };
        write_settings(&path, &settings).unwrap();
        assert_eq!(read_settings(&path), Ok(settings));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().skip(1).collect::<Vec<_>>(), ["qnm=on", "readout=off", "foresight=off", "gate=off", "upkeep=off"]);
        for part in Part::ALL {
            assert_eq!(Part::parse(part.as_str()), Some(part));
            assert!(!settings.part(part));
            settings.set(part, true);
            write_settings(&path, &settings).unwrap();
            assert_eq!(read_settings(&path), Ok(settings), "{part:?}");
            assert!(settings.part(part) && settings.in_force(part));
        }
        assert_eq!(parse_settings("# a comment alone\n\n"), Ok(Settings::default()), "a record that names no switch");
        assert_eq!(parse_settings("  gate = on  \n"), Ok(Settings { gate: true, ..Settings::default() }), "a line that is missing is off");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A part that is switched on changes nothing while the service is off:
    /// what reads a part asks `in_force`, never the part's own switch.
    #[test]
    fn a_part_is_in_force_only_while_the_service_is_on() {
        let parts_on = Settings { on: false, readout: true, foresight: true, gate: true, upkeep: true };
        for part in Part::ALL {
            assert!(parts_on.part(part) && !parts_on.in_force(part), "{part:?}");
            assert!(Settings { on: true, ..parts_on }.in_force(part), "{part:?}");
            assert!(!Settings { on: true, ..Settings::default() }.in_force(part), "{part:?}: the service alone switches no part on");
        }
    }

    /// A record this release cannot read whole is an error that names the
    /// line: a later release's setting is never taken for "on" or for
    /// "off" by half, and nothing is switched on by a word nobody knows.
    #[test]
    fn a_setting_this_release_does_not_know_is_an_error_that_names_it() {
        for (text, named) in [
            ("qnm=maybe\n", "qnm=maybe: neither on nor off"),
            ("qnm=on\nqnm=off\n", "qnm: named twice"),
            ("qnm=on\ngate=on\ngate=on\n", "gate: named twice"),
            ("qnm=on\nsteer=on\n", "steer=on: not a setting this release knows"),
            ("readout=1\n", "readout=1: neither on nor off"),
            ("qnm on\n", "qnm on: not a key and a value"),
        ] {
            assert_eq!(parse_settings(text), Err(named.to_string()), "{text:?}");
        }
    }

    /// embrad's record of the service reads back as written, state by
    /// state, with its reason on one line and with what the service said.
    #[test]
    fn the_status_is_written_whole_and_reads_back() {
        let dir = scratch("status");
        let path = dir.join("qnm-status");
        assert_eq!(read_status(&path), Ok(None), "no record: a machine without embrad");

        for state in ServiceState::ALL {
            assert_eq!(ServiceState::parse(state.as_str()), Some(state));
            let status = Status::of(state);
            write_status(&path, &status).unwrap();
            assert_eq!(read_status(&path), Ok(Some(status)), "{state:?}");
            assert_eq!(state.is_coming(), matches!(state, ServiceState::Starting | ServiceState::Running));
        }
        let halted = Status::because(ServiceState::Halted, "it ended three times\nbefore it answered: exit code 1");
        write_status(&path, &halted).unwrap();
        assert_eq!(read_status(&path), Ok(Some(Status::because(ServiceState::Halted, "it ended three times before it answered: exit code 1"))), "a reason is one line");

        for standing in Standing::ALL {
            assert_eq!(Standing::parse(standing.as_str()), Some(standing));
            let reason = (standing == Standing::Standby).then(|| "the sealed soul is a flat document,\nand the service works from a graph".to_string());
            let status = Status::running(Said { standing, reason, generation: 3, ring: 14, nodes: 180 });
            write_status(&path, &status).unwrap();
            let read = read_status(&path).unwrap().unwrap();
            assert_eq!(read.said.as_ref().map(|said| (said.standing, said.generation, said.ring, said.nodes)), Some((standing, 3, 14, 180)));
            assert_eq!(read.admitted(), standing == Standing::Admitted, "{standing:?}");
            if standing == Standing::Standby {
                assert_eq!(read.said.unwrap().reason.as_deref(), Some("the sealed soul is a flat document, and the service works from a graph"));
            }
        }
        assert!(!Status::of(ServiceState::Running).admitted(), "a service that said nothing yet is not taken for admitted");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A record of another shape is an error, never half a status: a
    /// standing without its numbers, a word of a later release, a service
    /// that is off and is said to have spoken.
    #[test]
    fn a_status_of_another_shape_is_an_error() {
        for (text, named) in [
            ("", "no state"),
            ("state=dancing\n", "state=dancing: not a state this release knows"),
            ("state=off\nepoch=1\n", "epoch=1: not a line this release knows"),
            ("state=off\nstate=off\n", "state: named twice"),
            ("state=running\nstanding=asleep\n", "standing=asleep: not a standing this release knows"),
            ("state=running\nstanding=admitted\ngeneration=3\n", "what the service said is not whole"),
            ("state=running\nstanding=admitted\ngeneration=three\nring=1\nnodes=1\n", "generation=three: not a number"),
            ("state=running\nstanding_reason=alone\n", "what the service said is not whole"),
            ("state=off\nstanding=admitted\ngeneration=3\nring=1\nnodes=1\n", "state=off: a service that does not run said nothing"),
            ("state off\n", "state off: not a key and a value"),
        ] {
            assert_eq!(parse_status(text), Err(named.to_string()), "{text:?}");
        }
    }

    /// The operator's settings are on STATE and the service's own directory
    /// is an entry at DATA's root, as the swarm service's is: what the
    /// service can write switches nothing on, and a backup takes the first
    /// and leaves the second.
    #[test]
    fn the_settings_stand_outside_the_directory_the_service_writes() {
        let (settings, store) = (Path::new(SETTINGS_PATH), Path::new(STORE_DIR));
        assert!(!settings.starts_with(store), "{SETTINGS_PATH} under {STORE_DIR}");
        assert!(settings.starts_with("/embra/state"), "{SETTINGS_PATH}");
        assert_eq!(store.parent(), Some(Path::new("/embra/data")), "an entry at DATA's root: {STORE_DIR}");
        assert_eq!(store.parent(), Path::new(crate::swarm::DATA_DIR).parent(), "beside the swarm service's");
        assert_eq!(LOOPBACK.port(), LOOPBACK_PORT);
        assert!(LOOPBACK.ip().is_loopback());
        assert_eq!(PROGRAM, format!("/usr/bin/{SERVICE_NAME}"));
        assert_eq!(LOG_PATH, format!("/embra/ephemeral/{SERVICE_NAME}.log"));
    }
}
