use embra_common::args::Flags;

#[derive(Clone)]
pub struct ApidConfig {
    /// The address the gRPC server binds. Loopback by default: every client
    /// (the console, embra-web, embrad's health check) dials `127.0.0.1`,
    /// and the stream it serves is the operator's whole surface, slash
    /// commands included, with no authentication of its own. The web
    /// console's token on 3345 is the way in from another machine.
    pub grpc_bind: String,
    pub grpc_port: u16,
    pub rest_port: u16,
    /// The brain, reached over TLS under its own name.
    pub brain_addr: std::net::SocketAddr,
    /// The trust service, reached over TLS under its own name.
    pub trust_addr: std::net::SocketAddr,
}

impl ApidConfig {
    pub fn from_args() -> Self {
        Self::from_args_iter(std::env::args().skip(1))
    }

    /// The parser behind [`from_args`], over any argument list (the program
    /// name already skipped), through the one flag parser of the services
    /// (`embra_common::args`, #41). The defaults are the literals embrad
    /// passes. A flag without its value stops the service.
    pub fn from_args_iter<I: IntoIterator<Item = String>>(args: I) -> Self {
        let flags = Flags::parse(args, &["--grpc-bind", "--grpc-port", "--rest-port", "--brain-addr", "--trust-addr"])
            .unwrap_or_else(|e| panic!("{e}"));
        Self {
            grpc_bind: flags.value("--grpc-bind").unwrap_or("127.0.0.1").to_string(),
            grpc_port: flags.value("--grpc-port").map_or(50000, |v| v.parse().expect("Invalid gRPC port")),
            rest_port: flags.value("--rest-port").map_or(8443, |v| v.parse().expect("Invalid REST port")),
            brain_addr: flags.value("--brain-addr").map_or(std::net::SocketAddr::from(([127, 0, 0, 1], 50002)), |v| v.parse().expect("Invalid brain address")),
            trust_addr: flags.value("--trust-addr").map_or(embra_common::tls::TRUST_ADDRESS, |v| v.parse().expect("Invalid trust address")),
        }
    }

    /// Where the gRPC server listens: the bind address and the port.
    pub fn grpc_listen(&self) -> String {
        format!("{}:{}", self.grpc_bind, self.grpc_port)
    }
}

#[cfg(test)]
mod tests {
    use super::ApidConfig;

    fn parse(args: &[&str]) -> ApidConfig {
        ApidConfig::from_args_iter(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn the_defaults_are_the_contract_and_every_flag_overrides_its_own() {
        let cfg = parse(&[]);
        assert_eq!((cfg.grpc_port, cfg.rest_port), (50000, 8443));
        assert_eq!((cfg.brain_addr.to_string().as_str(), cfg.trust_addr.to_string().as_str()), ("127.0.0.1:50002", "127.0.0.1:50001"));
        let cfg = parse(&["--trust-addr", "127.0.0.2:1", "--rest-port", "9", "--grpc-port", "8", "--brain-addr", "127.0.0.3:2"]);
        assert_eq!((cfg.grpc_port, cfg.rest_port), (8, 9));
        assert_eq!((cfg.brain_addr.to_string().as_str(), cfg.trust_addr.to_string().as_str()), ("127.0.0.3:2", "127.0.0.2:1"));
    }

    /// The conversation stream answers the machine alone unless the service
    /// is started with another address: it carries no authentication, and
    /// on a bridged VM or on hardware `0.0.0.0` put it on the network.
    #[test]
    fn the_grpc_listener_is_loopback_unless_told_otherwise() {
        let cfg = parse(&[]);
        assert_eq!(cfg.grpc_bind, "127.0.0.1");
        assert_eq!(cfg.grpc_listen(), "127.0.0.1:50000");
        assert!(cfg.grpc_listen().parse::<std::net::SocketAddr>().expect("a socket address").ip().is_loopback());
        let cfg = parse(&["--grpc-port", "7", "--grpc-bind", "0.0.0.0"]);
        assert_eq!(cfg.grpc_listen(), "0.0.0.0:7");
    }

    #[test]
    #[should_panic(expected = "--grpc-port needs a value")]
    fn a_flag_without_its_value_stops_the_service() {
        parse(&["--grpc-port"]);
    }
}
