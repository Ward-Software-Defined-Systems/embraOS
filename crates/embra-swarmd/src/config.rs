//! The service's flags.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use embra_boot::swarm;
use embra_common::args::Flags;

/// Which cards the bus is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusCards {
    /// Every card of the machine that has a link: on IPv4 with an address
    /// in the records embrad's network keeps, on IPv6 with a ready
    /// link-local address.
    Leased,
    /// These cards, by name: for a machine that is no embraOS.
    Named(Vec<String>),
    /// No bus: links alone.
    Off,
}

/// A console mDNS announces by DNS-SD: the word its instance's name ends
/// with (`<machine> console`), its port and its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleAd {
    pub word: String,
    pub port: u16,
    pub path: String,
}

/// mDNS's part of the service (experimental): the name the machine answers
/// to, mDNS's port, and the consoles it announces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mdns {
    pub name: String,
    pub port: u16,
    pub consoles: Vec<ConsoleAd>,
}

/// The consoles as `--consoles` names them: `<word>:<port>:<path>`, comma
/// separated (`console:3345:/embraOS,swarm page:3346:/embraOS_Epoch_Swarm`).
pub fn consoles_of(text: &str) -> Result<Vec<ConsoleAd>, String> {
    text.split(',')
        .filter(|item| !item.trim().is_empty())
        .map(|item| {
            let mut parts = item.splitn(3, ':');
            let (word, port, path) = (parts.next().unwrap_or_default().trim(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
            let port = port.parse::<u16>().ok().filter(|port| *port != 0).ok_or_else(|| format!("{item}: no port"))?;
            if word.is_empty() || word.len() > 30 || word.chars().any(|c| c.is_control() || c == '.') || !path.starts_with('/') || path.chars().any(char::is_whitespace) {
                return Err(format!("{item}: a console is <word>:<port>:<path>"));
            }
            Ok(ConsoleAd { word: word.to_string(), port, path: path.to_string() })
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Whether the swarm is on: off, the service answers for mDNS alone and
    /// opens no link, no bus and no store.
    pub swarm: bool,
    pub mdns: Option<Mdns>,
    /// Where the service keeps an epoch's charter and logs.
    pub data_dir: PathBuf,
    /// The trust service, reached over TLS under its own name.
    pub trust_addr: SocketAddr,
    /// Where links are taken (`::`: both families, over IPv6 on a
    /// link-local address alone), and the port other machines are told.
    pub link_bind: IpAddr,
    pub link_port: u16,
    /// The loopback address the brain and the web console ask on.
    pub grpc: SocketAddr,
    pub bus: BusCards,
    pub bus_group: Ipv4Addr,
    pub bus_group_v6: Ipv6Addr,
    pub bus_port: u16,
    /// How long a member of an epoch is absent before it is handed its
    /// charter back: the protocol's own time, by no flag; the service's
    /// tests give a shorter one.
    pub handed_back_after_ms: u64,
    /// The ledger's database, where one runs beside this service
    /// (`--ledger on`: embrad says so while it keeps one).
    pub ledger: Option<crate::ledger::At>,
    /// The build this machine runs, as embrad read it from the image's
    /// release stamp (`--build`): an epoch's machines all run one build
    /// (`embra_swarm::builds`). Empty without the flag: the service then
    /// forms, joins and takes up no epoch.
    pub build: String,
    /// Where the QNM service listens on loopback (embraOS-QNM, experimental;
    /// `127.0.0.1:50004` unless `--qnm-addr` names another, `None` with
    /// `--qnm-addr off`). Whether anything is sent there is embrad's record
    /// of that service (`qnm::there`), not this address.
    pub qnm_addr: Option<SocketAddr>,
}

impl Config {
    pub fn from_args() -> Self {
        Self::from_args_iter(std::env::args())
    }

    /// The parser behind [`from_args`], over any argument list (the
    /// program's name first). The defaults are the contract's
    /// (`embra_boot::swarm`), and what embrad starts the service with. A
    /// flag without its value, or with one that does not read, is a
    /// configuration error, and the service stops there rather than guess.
    pub fn from_args_iter<I: IntoIterator<Item = String>>(args: I) -> Self {
        let known = ["--data-dir", "--trust-addr", "--link-bind", "--link-port", "--grpc", "--bus", "--bus-group", "--bus-group-v6", "--bus-port", "--swarm", "--mdns-name", "--mdns-port", "--consoles", "--ledger", "--ledger-addr", "--ledger-key-file", "--ledger-replication-port", "--build", "--qnm-addr"];
        let flags = Flags::parse(args.into_iter().skip(1), &known).unwrap_or_else(|e| panic!("{e}"));
        let bus = match flags.value("--bus") {
            None | Some("cards") => BusCards::Leased,
            Some("off") => BusCards::Off,
            Some(names) => BusCards::Named(names.split(',').map(str::to_string).collect()),
        };
        let swarm = match flags.value("--swarm") {
            None | Some("on") => true,
            Some("off") => false,
            Some(other) => panic!("--swarm is on or off, not {other}"),
        };
        let ledger = match flags.value("--ledger") {
            None | Some("off") => None,
            Some("on") => Some(crate::ledger::At {
                address: flags.value("--ledger-addr").map_or(embra_common::tls::LEDGER_ADDRESS, |v| v.parse().expect("--ledger-addr is an address and a port")),
                key_file: flags.value("--ledger-key-file").map_or_else(|| PathBuf::from(embra_common::tls::LEDGER_API_KEY), PathBuf::from),
                replication_port: flags.value("--ledger-replication-port").map_or(swarm::LEDGER_REPLICATION_PORT, |v| v.parse().expect("--ledger-replication-port is a port")),
            }),
            Some(other) => panic!("--ledger is on or off, not {other}"),
        };
        let build = flags.value("--build").unwrap_or_default().to_string();
        assert!(embra_swarm::builds::build_ok(&build), "--build is printable text of {} bytes at most, not {build:?}", embra_swarm::builds::BUILD_MAX_BYTES);
        let qnm_addr = match flags.value("--qnm-addr") {
            None => Some(embra_common::tls::QNM_ADDRESS),
            Some("off") => None,
            Some(v) => {
                let addr: SocketAddr = v.parse().expect("--qnm-addr is an address and a port, or off");
                assert!(addr.ip().is_loopback(), "--qnm-addr is a loopback address, not {addr}");
                Some(addr)
            }
        };
        let mdns = flags.value("--mdns-name").map(|name| {
            assert!(embra_boot::names::local_name_ok(name), "--mdns-name is a name under .local, not {name}");
            Mdns {
                name: name.to_string(),
                port: flags.value("--mdns-port").map_or(embra_boot::mdns::PORT, |v| v.parse().expect("--mdns-port is a port")),
                consoles: consoles_of(flags.value("--consoles").unwrap_or_default()).unwrap_or_else(|e| panic!("--consoles: {e}")),
            }
        });
        Self {
            swarm,
            mdns,
            data_dir: flags.value("--data-dir").map_or_else(|| PathBuf::from(swarm::DATA_DIR), PathBuf::from),
            trust_addr: flags.value("--trust-addr").map_or(embra_common::tls::TRUST_ADDRESS, |v| v.parse().expect("--trust-addr is an address and a port")),
            link_bind: flags.value("--link-bind").map_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED), |v| v.parse().expect("--link-bind is an address")),
            link_port: flags.value("--link-port").map_or(swarm::LINK_PORT, |v| v.parse().expect("--link-port is a port")),
            grpc: flags.value("--grpc").map_or(SocketAddr::from((Ipv4Addr::LOCALHOST, swarm::LOOPBACK_PORT)), |v| v.parse().expect("--grpc is an address and a port")),
            bus,
            bus_group: flags.value("--bus-group").map_or(swarm::BUS_GROUP_V4, |v| v.parse().expect("--bus-group is an IPv4 group")),
            bus_group_v6: flags.value("--bus-group-v6").map_or(swarm::BUS_GROUP_V6, |v| v.parse().expect("--bus-group-v6 is an IPv6 group")),
            bus_port: flags.value("--bus-port").map_or(swarm::BUS_PORT, |v| v.parse().expect("--bus-port is a port")),
            handed_back_after_ms: embra_swarm::time::HANDED_BACK_AFTER_MS,
            ledger,
            build,
            qnm_addr,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Config {
        Config::from_args_iter(std::iter::once("embra-swarmd".to_string()).chain(args.iter().map(|s| s.to_string())))
    }

    /// Started with no flag the service is on the contract's ports and
    /// group, keeps its files where the contract says, asks trustd on
    /// loopback, and answers the brain on loopback alone.
    #[test]
    fn the_defaults_are_the_contract() {
        let config = parse(&[]);
        assert_eq!(config.data_dir, PathBuf::from("/embra/data/swarm"));
        assert_eq!(config.trust_addr.to_string(), "127.0.0.1:50001");
        assert_eq!((config.link_bind.to_string().as_str(), config.link_port), ("::", 3347));
        assert_eq!(config.grpc.to_string(), "127.0.0.1:50003");
        assert!(config.grpc.ip().is_loopback());
        assert_eq!((config.bus, config.bus_group.to_string().as_str(), config.bus_port), (BusCards::Leased, "239.255.33.46", 3346));
        assert_eq!(config.bus_group_v6.to_string(), "ff12::8000:3346");
        assert_eq!(config.handed_back_after_ms, 300_000, "the protocol's own absence time: no flag changes it");
        assert!(config.swarm && config.mdns.is_none(), "the swarm on, no mDNS");
        assert_eq!(config.ledger, None, "no ledger is kept unless embrad says a database runs for it");
        assert_eq!(config.build, "", "no build unless embrad read one: the service then forms and joins no epoch");
    }

    /// The build is embrad's word, read from the release stamp: taken as
    /// it is said, and refused when it is no build.
    #[test]
    fn the_build_is_read_from_its_flag_and_refused_when_it_is_no_build() {
        assert_eq!(parse(&["--build", "0.36.0-phase2 0a1b2c3d4e"]).build, "0.36.0-phase2 0a1b2c3d4e");
        assert!(std::panic::catch_unwind(|| parse(&["--build", "0.36.0\n0a1b2c3d4e"])).is_err());
        assert!(std::panic::catch_unwind(|| parse(&["--build", &"b".repeat(97)])).is_err());
    }

    /// The ledger's database is where the contract says, asked with the
    /// key embrad wrote for it, and every member's is read on the
    /// contract's port.
    #[test]
    fn the_ledgers_database_is_the_contracts_and_kept_only_when_said() {
        assert_eq!(parse(&[]).ledger, None, "said by no flag, none is kept");
        let at = parse(&["--ledger", "on"]).ledger.expect("a ledger is kept");
        assert_eq!((at.address.to_string().as_str(), at.replication_port), ("127.0.0.1:8092", 3348));
        assert_eq!(at.key_file, PathBuf::from("/run/embra/ledger/api.key"));
        assert!(at.address.ip().is_loopback());
        assert_eq!(parse(&["--ledger", "off"]).ledger, None);
        let other = parse(&["--ledger", "on", "--ledger-addr", "127.0.0.1:4003", "--ledger-key-file", "/x/key", "--ledger-replication-port", "4004"]).ledger.unwrap();
        assert_eq!((other.address.port(), other.key_file, other.replication_port), (4003, PathBuf::from("/x/key"), 4004));
        assert!(std::panic::catch_unwind(|| parse(&["--ledger", "maybe"])).is_err());
    }

    /// mDNS's flags: the name, its port, the consoles; the swarm off.
    #[test]
    fn mdns_and_the_swarms_switch_are_read_from_their_flags() {
        let config = parse(&["--swarm", "off", "--mdns-name", "orrery.local", "--consoles", "console:3345:/embraOS,swarm page:3346:/embraOS_Epoch_Swarm"]);
        assert!(!config.swarm);
        let mdns = config.mdns.unwrap();
        assert_eq!((mdns.name.as_str(), mdns.port), ("orrery.local", 5353));
        assert_eq!(mdns.consoles, [ConsoleAd { word: "console".into(), port: 3345, path: "/embraOS".into() }, ConsoleAd { word: "swarm page".into(), port: 3346, path: "/embraOS_Epoch_Swarm".into() }]);
        assert_eq!(parse(&["--mdns-name", "orrery.local", "--mdns-port", "15353"]).mdns.unwrap().port, 15353);
        assert_eq!(parse(&["--mdns-name", "orrery.local"]).mdns.unwrap().consoles, []);
        for bad in ["console", "console:0:/x", "console:3345:x", ":3345:/x", "a.b:3345:/x", "console:3345:/a b"] {
            assert!(consoles_of(bad).is_err(), "{bad}");
        }
        assert!(std::panic::catch_unwind(|| parse(&["--mdns-name", "orrery"])).is_err(), "not under .local");
        assert!(std::panic::catch_unwind(|| parse(&["--swarm", "maybe"])).is_err());
    }

    #[test]
    fn every_flag_overrides_its_default() {
        let config = parse(&[
            "--data-dir", "/x", "--trust-addr", "127.0.0.2:1", "--link-bind", "127.0.0.1", "--link-port", "4000", "--grpc", "127.0.0.1:4001", "--bus", "off", "--bus-port", "4002",
            "--bus-group", "239.1.2.3", "--bus-group-v6", "ff12::8000:4002",
        ]);
        assert_eq!((config.data_dir, config.trust_addr.to_string().as_str()), (PathBuf::from("/x"), "127.0.0.2:1"));
        assert_eq!((config.link_bind.to_string().as_str(), config.link_port, config.grpc.port()), ("127.0.0.1", 4000, 4001));
        assert_eq!((config.bus, config.bus_port, config.bus_group.to_string().as_str()), (BusCards::Off, 4002, "239.1.2.3"));
        assert_eq!(config.bus_group_v6.to_string(), "ff12::8000:4002");
        assert_eq!(parse(&["--bus", "eth1,wlan0"]).bus, BusCards::Named(vec!["eth1".into(), "wlan0".into()]));
        assert_eq!(parse(&["--bus", "cards"]).bus, BusCards::Leased);
    }
}
