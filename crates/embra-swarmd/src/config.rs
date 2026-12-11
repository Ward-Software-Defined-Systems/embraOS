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

#[derive(Clone, Debug)]
pub struct Config {
    /// Where the service keeps an epoch's charter and logs.
    pub data_dir: PathBuf,
    pub trustd_url: String,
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
        let known = ["--data-dir", "--trustd-url", "--link-bind", "--link-port", "--grpc", "--bus", "--bus-group", "--bus-group-v6", "--bus-port"];
        let flags = Flags::parse(args.into_iter().skip(1), &known).unwrap_or_else(|e| panic!("{e}"));
        let bus = match flags.value("--bus") {
            None | Some("cards") => BusCards::Leased,
            Some("off") => BusCards::Off,
            Some(names) => BusCards::Named(names.split(',').map(str::to_string).collect()),
        };
        Self {
            data_dir: flags.value("--data-dir").map_or_else(|| PathBuf::from(swarm::DATA_DIR), PathBuf::from),
            trustd_url: flags.value("--trustd-url").unwrap_or("http://127.0.0.1:50001").to_string(),
            link_bind: flags.value("--link-bind").map_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED), |v| v.parse().expect("--link-bind is an address")),
            link_port: flags.value("--link-port").map_or(swarm::LINK_PORT, |v| v.parse().expect("--link-port is a port")),
            grpc: flags.value("--grpc").map_or(SocketAddr::from((Ipv4Addr::LOCALHOST, swarm::LOOPBACK_PORT)), |v| v.parse().expect("--grpc is an address and a port")),
            bus,
            bus_group: flags.value("--bus-group").map_or(swarm::BUS_GROUP_V4, |v| v.parse().expect("--bus-group is an IPv4 group")),
            bus_group_v6: flags.value("--bus-group-v6").map_or(swarm::BUS_GROUP_V6, |v| v.parse().expect("--bus-group-v6 is an IPv6 group")),
            bus_port: flags.value("--bus-port").map_or(swarm::BUS_PORT, |v| v.parse().expect("--bus-port is a port")),
            handed_back_after_ms: embra_swarm::time::HANDED_BACK_AFTER_MS,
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
        assert_eq!(config.trustd_url, "http://127.0.0.1:50001");
        assert_eq!((config.link_bind.to_string().as_str(), config.link_port), ("::", 3347));
        assert_eq!(config.grpc.to_string(), "127.0.0.1:50003");
        assert!(config.grpc.ip().is_loopback());
        assert_eq!((config.bus, config.bus_group.to_string().as_str(), config.bus_port), (BusCards::Leased, "239.255.33.46", 3346));
        assert_eq!(config.bus_group_v6.to_string(), "ff12::8000:3346");
        assert_eq!(config.handed_back_after_ms, 300_000, "the protocol's own absence time: no flag changes it");
    }

    #[test]
    fn every_flag_overrides_its_default() {
        let config = parse(&[
            "--data-dir", "/x", "--trustd-url", "http://t:1", "--link-bind", "127.0.0.1", "--link-port", "4000", "--grpc", "127.0.0.1:4001", "--bus", "off", "--bus-port", "4002",
            "--bus-group", "239.1.2.3", "--bus-group-v6", "ff12::8000:4002",
        ]);
        assert_eq!((config.data_dir, config.trustd_url.as_str()), (PathBuf::from("/x"), "http://t:1"));
        assert_eq!((config.link_bind.to_string().as_str(), config.link_port, config.grpc.port()), ("127.0.0.1", 4000, 4001));
        assert_eq!((config.bus, config.bus_port, config.bus_group.to_string().as_str()), (BusCards::Off, 4002, "239.1.2.3"));
        assert_eq!(config.bus_group_v6.to_string(), "ff12::8000:4002");
        assert_eq!(parse(&["--bus", "eth1,wlan0"]).bus, BusCards::Named(vec!["eth1".into(), "wlan0".into()]));
        assert_eq!(parse(&["--bus", "cards"]).bus, BusCards::Leased);
    }
}
