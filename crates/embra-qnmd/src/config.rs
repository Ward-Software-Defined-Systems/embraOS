//! CLI flag parsing and runtime defaults for `embra-qnmd`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use embra_common::args::Flags;
use embra_common::tls;

/// Default persistent directory exclusively owned by `embra-qnmd` (`GEMINI.md` Rule #3).
pub const DEFAULT_STATE_DIR: &str = "/embra/state/qnm";

/// Default maximum closed transitions retained in `replay.ring` and memory
/// (additionally bounded on disk by `storage::MAX_REPLAY_RING_BYTES` = 16 MiB).
pub const DEFAULT_REPLAY_CAPACITY: usize = 64;

/// Parsed configuration for an `embra-qnmd` daemon instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Loopback gRPC listen socket (`127.0.0.1:50004` by default).
    pub grpc: SocketAddr,
    /// `embra-trustd` loopback gRPC address (`127.0.0.1:50001`).
    pub trust_addr: SocketAddr,
    /// Directory containing `/run/embra/trust/<service>.token` and `ca.crt`.
    pub tokens_dir: PathBuf,
    /// QNM persistent directory (`/embra/state/qnm`).
    pub state_dir: PathBuf,
    /// `wardsondb` HTTPS base URL (`https://wardsondb.localhost:8090`).
    pub wardsondb_url: String,
    /// IP address `wardsondb.localhost` resolves to (`127.0.0.1`).
    pub wardsondb_addr: IpAddr,
    /// Path to `wardsondb` API bearer token (`/run/embra/keys/wardsondb-api.key`).
    pub wardsondb_key_file: PathBuf,
    /// Optional local `.graph.json` or `graph.v1` soul file override for offline tests.
    pub soul_file: Option<PathBuf>,
    /// Optional `*_WEIGHTS.table.json` (`embraos.weights/1`) companion path.
    pub weights_file: Option<PathBuf>,
    /// Bounded circular `replay.ring` capacity.
    pub replay_capacity: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            grpc: tls::QNM_ADDRESS,
            trust_addr: tls::TRUST_ADDRESS,
            tokens_dir: PathBuf::from(tls::TOKENS_DIR),
            state_dir: PathBuf::from(DEFAULT_STATE_DIR),
            wardsondb_url: tls::DATABASE_URL.to_string(),
            wardsondb_addr: tls::DATABASE_ADDRESS.ip(),
            wardsondb_key_file: PathBuf::from(tls::DATABASE_API_KEY),
            soul_file: None,
            weights_file: None,
            replay_capacity: DEFAULT_REPLAY_CAPACITY,
        }
    }
}

impl Config {
    pub fn from_args() -> Self {
        Self::from_args_iter(std::env::args())
    }

    pub fn from_args_iter<I: IntoIterator<Item = String>>(args: I) -> Self {
        let known = [
            "--grpc",
            "--trust-addr",
            "--tokens-dir",
            "--state-dir",
            "--wardsondb-url",
            "--wardsondb-addr",
            "--wardsondb-key-file",
            "--soul-file",
            "--weights-file",
            "--replay-capacity",
        ];
        let flags = Flags::parse(args.into_iter().skip(1), &known)
            .unwrap_or_else(|e| panic!("{e}"));

        let grpc = flags.value("--grpc").map_or(tls::QNM_ADDRESS, |v| {
            v.parse().expect("--grpc is an address and a port")
        });
        assert!(
            grpc.ip().is_loopback(),
            "embra-qnmd listens on loopback alone, not {}",
            grpc.ip()
        );

        let replay_capacity = flags
            .value("--replay-capacity")
            .map_or(DEFAULT_REPLAY_CAPACITY, |v| {
                v.parse::<usize>()
                    .ok()
                    .filter(|&n| (4..=8192).contains(&n))
                    .expect("--replay-capacity is an integer in 4..=8192")
            });

        Self {
            grpc,
            trust_addr: flags
                .value("--trust-addr")
                .map_or(tls::TRUST_ADDRESS, |v| {
                    v.parse().expect("--trust-addr is an address and a port")
                }),
            tokens_dir: flags
                .value("--tokens-dir")
                .map_or_else(|| PathBuf::from(tls::TOKENS_DIR), PathBuf::from),
            state_dir: flags
                .value("--state-dir")
                .map_or_else(|| PathBuf::from(DEFAULT_STATE_DIR), PathBuf::from),
            wardsondb_url: flags
                .value("--wardsondb-url")
                .map_or_else(|| tls::DATABASE_URL.to_string(), str::to_string),
            wardsondb_addr: flags
                .value("--wardsondb-addr")
                .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |v| {
                    v.parse().expect("--wardsondb-addr is an IP address")
                }),
            wardsondb_key_file: flags
                .value("--wardsondb-key-file")
                .map_or_else(|| PathBuf::from(tls::DATABASE_API_KEY), PathBuf::from),
            soul_file: flags.value("--soul-file").map(PathBuf::from),
            weights_file: flags.value("--weights-file").map(PathBuf::from),
            replay_capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Config {
        Config::from_args_iter(
            std::iter::once("embra-qnmd".to_string()).chain(args.iter().map(|s| s.to_string())),
        )
    }

    #[test]
    fn defaults_match_embraos_loopback_and_state_contract() {
        let cfg = parse(&[]);
        assert_eq!(cfg.grpc.to_string(), "127.0.0.1:50004");
        assert_eq!(cfg.trust_addr.to_string(), "127.0.0.1:50001");
        assert_eq!(cfg.tokens_dir, PathBuf::from("/run/embra/trust"));
        assert_eq!(cfg.state_dir, PathBuf::from("/embra/state/qnm"));
        assert_eq!(cfg.wardsondb_url, "https://wardsondb.localhost:8090");
        assert_eq!(cfg.replay_capacity, 64);
    }

    #[test]
    fn non_loopback_grpc_bind_is_refused() {
        assert!(std::panic::catch_unwind(|| parse(&["--grpc", "0.0.0.0:50004"])).is_err());
    }
}
