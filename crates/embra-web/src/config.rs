//! CLI/env configuration for embra-web.
//!
//! The flags come through the one parser of the services
//! (`embra_common::args`, #41) — no clap dependency, to keep the crate
//! lean and consistent with the rest of the workspace.

use embra_common::args::Flags;

#[derive(Clone, Debug)]
pub struct WebConfig {
    /// HTTPS listen port.
    pub port: u16,
    /// The swarm page's port (embraOS-Epoch-Swarm, experimental): a second
    /// door of this one process.
    pub swarm_port: u16,
    /// The two doors as embrad hands them over, each the number of a
    /// descriptor that listens on its port (`embra_boot::web`); `None`
    /// where nobody hands one over, and the port is bound here.
    pub console_door: Option<i32>,
    pub swarm_door: Option<i32>,
    /// embra-apid's gRPC address, reached over TLS under its own name: the
    /// web console's channels, and the PTY-hosted `embra-console`'s, which
    /// is told it and reaches it with its own certificate.
    pub apid_addr: std::net::SocketAddr,
    /// embra-trustd's address, reached over TLS under its own name: the
    /// serving certificate and the CA's for `/api/ca.crt`.
    pub trust_addr: std::net::SocketAddr,
    /// The swarm service's loopback address (embraOS-Epoch-Swarm,
    /// experimental): the swarm page's feed is its watch stream.
    pub swarmd_addr: std::net::SocketAddr,
    /// The QNM world-state co-processor's loopback address (`phase2-qnm`
    /// experimental): probed over verified TLS for its status strip pill.
    pub qnm_addr: std::net::SocketAddr,
    /// Path to the `embra-console` binary the PTY bridge spawns.
    pub console_bin: String,
    /// The access token, from `EMBRA_WEB_TOKEN` (embrad keeps it on STATE
    /// and prints the URL that carries it); `None` on the host, where
    /// embra-web mints its own. An environment variable, never an
    /// argument: `ps` shows arguments.
    pub token: Option<String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            port: embra_boot::web::CONSOLE_PORT,
            swarm_port: embra_boot::web::SWARM_PORT,
            console_door: None,
            swarm_door: None,
            apid_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 50000)),
            trust_addr: embra_common::tls::TRUST_ADDRESS,
            swarmd_addr: embra_boot::swarm::LOOPBACK,
            qnm_addr: embra_common::tls::QNM_ADDRESS,
            console_bin: "/usr/bin/embra-console".to_string(),
            token: None,
        }
    }
}

impl WebConfig {
    pub fn from_args() -> Self {
        let token = std::env::var(crate::access::TOKEN_ENV)
            .ok()
            .filter(|t| !t.trim().is_empty());
        Self::from_args_iter(std::env::args().skip(1), token)
    }

    /// The parser behind [`from_args`], over any argument list (the program
    /// name already skipped) and the token the environment gave. A flag
    /// without its value stops the service.
    pub fn from_args_iter<I: IntoIterator<Item = String>>(args: I, token: Option<String>) -> Self {
        let flags = Flags::parse(
            args,
            &["--port", "--swarm-port", "--apid-addr", "--trust-addr", "--swarmd-addr", "--qnm-addr", "--console-bin", embra_boot::web::CONSOLE_DOOR_FLAG, embra_boot::web::SWARM_DOOR_FLAG],
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut cfg = WebConfig { token, ..WebConfig::default() };
        if let Some(port) = flags.value("--port") {
            cfg.port = port.parse().expect("Invalid --port");
        }
        if let Some(port) = flags.value("--swarm-port") {
            cfg.swarm_port = port.parse().expect("Invalid --swarm-port");
        }
        cfg.console_door = flags.value(embra_boot::web::CONSOLE_DOOR_FLAG).map(|fd| fd.parse().expect("Invalid --console-door"));
        cfg.swarm_door = flags.value(embra_boot::web::SWARM_DOOR_FLAG).map(|fd| fd.parse().expect("Invalid --swarm-door"));
        if let Some(addr) = flags.value("--apid-addr") {
            cfg.apid_addr = addr.parse().expect("Invalid --apid-addr");
        }
        if let Some(addr) = flags.value("--trust-addr") {
            cfg.trust_addr = addr.parse().expect("Invalid --trust-addr");
        }
        if let Some(addr) = flags.value("--swarmd-addr") {
            cfg.swarmd_addr = addr.parse().expect("Invalid --swarmd-addr");
        }
        if let Some(addr) = flags.value("--qnm-addr") {
            cfg.qnm_addr = addr.parse().expect("Invalid --qnm-addr");
        }
        if let Some(bin) = flags.value("--console-bin") {
            cfg.console_bin = bin.to_string();
        }
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::WebConfig;

    fn parse(args: &[&str]) -> WebConfig {
        WebConfig::from_args_iter(args.iter().map(|s| s.to_string()), Some("tok".to_string()))
    }

    #[test]
    fn the_defaults_are_the_contract_and_every_flag_overrides_its_own() {
        let cfg = parse(&[]);
        assert_eq!(cfg.port, 3345);
        assert_eq!(cfg.swarm_port, 3346);
        assert_eq!(cfg.apid_addr.to_string(), "127.0.0.1:50000");
        assert_eq!(cfg.trust_addr.to_string(), "127.0.0.1:50001");
        assert_eq!(cfg.swarmd_addr.to_string(), "127.0.0.1:50003", "the swarm service's loopback port, by the shared contract");
        assert_eq!(cfg.console_bin, "/usr/bin/embra-console");
        assert_eq!(cfg.token.as_deref(), Some("tok"), "the token comes from the environment, never a flag");
        assert_eq!((cfg.console_door, cfg.swarm_door), (None, None), "no door is handed over unless embrad says so: the ports are bound here");
        let cfg = parse(&["--console-bin", "/x/console", "--port", "4", "--swarm-port", "5", "--trust-addr", "127.0.0.2:1", "--apid-addr", "127.0.0.3:2", "--swarmd-addr", "127.0.0.4:3", "--console-door", "7", "--swarm-door", "8"]);
        assert_eq!((cfg.console_door, cfg.swarm_door), (Some(7), Some(8)), "the doors embrad hands over, by the shared contract's flags");
        assert_eq!((embra_boot::web::CONSOLE_DOOR_FLAG, embra_boot::web::SWARM_DOOR_FLAG), ("--console-door", "--swarm-door"));
        assert_eq!((cfg.port, cfg.swarm_port, cfg.apid_addr.to_string().as_str(), cfg.trust_addr.to_string().as_str(), cfg.console_bin.as_str()), (4, 5, "127.0.0.3:2", "127.0.0.2:1", "/x/console"));
        assert_eq!(cfg.swarmd_addr.to_string(), "127.0.0.4:3");
    }

    #[test]
    #[should_panic(expected = "--port needs a value")]
    fn a_flag_without_its_value_stops_the_service() {
        parse(&["--port"]);
    }
}
