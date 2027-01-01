//! The service's command line. embrad writes it (`embrad/src/qnm.rs`).

use std::net::SocketAddr;
use std::path::PathBuf;

use embra_common::args::Flags;
use embra_common::tls;

/// How many closed transitions the replay ring holds at most, in memory
/// and on the disk (the file is bounded in bytes as well,
/// `storage::MAX_REPLAY_RING_BYTES`).
pub const DEFAULT_REPLAY_CAPACITY: usize = 64;

/// The word `--roll-back` takes.
pub const ROLL_BACK_ONCE: &str = "once";

/// What one run of the service is started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The loopback address the service listens on (`127.0.0.1:50004`).
    pub grpc: SocketAddr,
    /// The trust service's address (`127.0.0.1:50001`): it mints the
    /// service's certificate and hands it the sealed soul.
    pub trust_addr: SocketAddr,
    /// Where the service's token and the CA's certificate are
    /// (`/run/embra/trust`).
    pub tokens_dir: PathBuf,
    /// The service's own directory (`embra_boot::qnm::STORE_DIR`). What it
    /// keeps for a soul lies in a directory of that soul's hash below it.
    pub store_dir: PathBuf,
    /// The replay ring's capacity in transitions.
    pub replay_capacity: usize,
    /// embrad's word that the model in use failed its invariant check: it
    /// is given up before anything is loaded (`--roll-back once`).
    pub roll_back: bool,
    /// A weight table for the soul's relations and node types, as JSON
    /// (`embraos.weights/1`). No flag and no file sets it: the OS has no
    /// way yet to supply a table and bind it to the seal, so the program
    /// always runs without one. A test hands one over here.
    pub weights: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            grpc: tls::QNM_ADDRESS,
            trust_addr: tls::TRUST_ADDRESS,
            tokens_dir: PathBuf::from(tls::TOKENS_DIR),
            store_dir: PathBuf::from(embra_boot::qnm::STORE_DIR),
            replay_capacity: DEFAULT_REPLAY_CAPACITY,
            roll_back: false,
            weights: None,
        }
    }
}

impl Config {
    pub fn from_args() -> Self {
        Self::from_args_iter(std::env::args())
    }

    /// The configuration a command line asks for. A flag that is not known
    /// is passed over (`embra_common::args`); a known one with a value that
    /// cannot be taken stops the program, naming it.
    pub fn from_args_iter<I: IntoIterator<Item = String>>(args: I) -> Self {
        let known = ["--grpc", "--trust-addr", "--tokens-dir", "--store-dir", "--replay-capacity", "--roll-back"];
        let flags = Flags::parse(args.into_iter().skip(1), &known).unwrap_or_else(|e| panic!("{e}"));
        let defaults = Self::default();

        let grpc = flags.value("--grpc").map_or(defaults.grpc, |v| v.parse().expect("--grpc is an address and a port"));
        assert!(grpc.ip().is_loopback(), "embra-qnmd listens on loopback alone, not {}", grpc.ip());
        let replay_capacity = flags.value("--replay-capacity").map_or(DEFAULT_REPLAY_CAPACITY, |v| {
            v.parse::<usize>().ok().filter(|n| (4..=8192).contains(n)).expect("--replay-capacity is a number from 4 to 8192")
        });
        let roll_back = match flags.value("--roll-back") {
            None => false,
            Some(ROLL_BACK_ONCE) => true,
            Some(other) => panic!("--roll-back takes `{ROLL_BACK_ONCE}`, not {other:?}"),
        };

        Self {
            grpc,
            trust_addr: flags.value("--trust-addr").map_or(defaults.trust_addr, |v| v.parse().expect("--trust-addr is an address and a port")),
            tokens_dir: flags.value("--tokens-dir").map_or(defaults.tokens_dir, PathBuf::from),
            store_dir: flags.value("--store-dir").map_or(defaults.store_dir, PathBuf::from),
            replay_capacity,
            roll_back,
            weights: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Config {
        Config::from_args_iter(std::iter::once("embra-qnmd".to_string()).chain(args.iter().map(|s| s.to_string())))
    }

    /// Without a flag the service is where the OS's contract says it is.
    #[test]
    fn the_defaults_are_the_contracts() {
        let config = parse(&[]);
        assert_eq!(config.grpc, embra_boot::qnm::LOOPBACK);
        assert_eq!(config.grpc.to_string(), "127.0.0.1:50004");
        assert_eq!(config.trust_addr.to_string(), "127.0.0.1:50001");
        assert_eq!(config.tokens_dir, PathBuf::from("/run/embra/trust"));
        assert_eq!(config.store_dir, PathBuf::from("/embra/data/qnm"));
        assert_eq!(config.replay_capacity, 64);
        assert!(!config.roll_back);
        assert_eq!(tls::QNM_SERVICE, embra_boot::qnm::SERVICE_NAME, "one name in the TLS table and in the contract");
        assert_eq!(tls::QNM_PORT, embra_boot::qnm::LOOPBACK_PORT);
    }

    #[test]
    fn a_listener_off_loopback_is_refused() {
        assert!(std::panic::catch_unwind(|| parse(&["--grpc", "0.0.0.0:50004"])).is_err());
    }

    /// The program takes its soul from the trust service and no table of
    /// weights from anywhere: no flag names a file of either, and a flag of
    /// a development build that did is passed over with its value.
    #[test]
    fn no_flag_names_a_soul_or_a_table_of_weights() {
        let config = parse(&["--soul-file", "/tmp/a.graph.json", "--weights-file", "/tmp/w.json", "--wardsondb-url", "http://127.0.0.1:1", "--store-dir", "/s"]);
        assert_eq!(config, Config { store_dir: PathBuf::from("/s"), ..Config::default() });
        assert_eq!(config.weights, None);
    }

    /// `--roll-back once` is embrad's word after a failed invariant check,
    /// and no other value is taken for it.
    #[test]
    fn roll_back_takes_its_one_word() {
        assert!(parse(&["--roll-back", "once"]).roll_back);
        assert!(std::panic::catch_unwind(|| parse(&["--roll-back", "twice"])).is_err());
        assert!(std::panic::catch_unwind(|| parse(&["--roll-back"])).is_err(), "a flag without its value stops the program");
    }
}
