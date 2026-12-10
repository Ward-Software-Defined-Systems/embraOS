//! The swarm's protocol (experimental): what the embraOS instances of one
//! epoch do with what they send each other.
//!
//! This crate does no I/O. It is handed what arrived (a datagram, a link's
//! frame, a command, the time) and hands back what is to be done (send
//! this, store that, tell the brain). `embra-swarmd` is the shell around
//! it: the sockets, TLS, the files and the loopback service. So the
//! protocol is tested as a whole, in a simulated network with its own
//! clock, losses and partitions, and a run is the same every time.
//!
//! The wire's messages are `embra_common::proto::swarm` (`proto/swarm.proto`).

pub mod crypto;
pub mod id;
pub mod time;
pub mod wire;

pub use embra_common::proto::swarm as proto;

#[cfg(test)]
mod source_guards {
    use std::path::Path;

    fn sources() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "rs") {
                out.push((path.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&path).unwrap()));
            }
        }
        assert!(out.len() >= 4, "the crate's sources are read");
        out
    }

    /// The code of a file without its tests and without this module: a
    /// test may read a file, and this module names what it looks for.
    fn code(name: &str, text: &str) -> String {
        if name == "lib.rs" {
            return text.split("#[cfg(test)]").next().unwrap_or_default().to_string();
        }
        text.split("#[cfg(test)]\nmod tests").next().unwrap_or_default().to_string()
    }

    /// The protocol is handed the time and what arrived, and hands back
    /// what is to be done. It reads no clock, opens no file and no socket,
    /// and starts no thread: a run in the simulated network is then the
    /// whole of what happens, and the same every time.
    #[test]
    fn the_protocol_core_reads_no_clock_and_opens_nothing() {
        for (name, text) in sources() {
            let code = code(&name, &text);
            for forbidden in ["Instant::now", "SystemTime::now", "std::fs", "std::net", "std::thread", "std::env", "SystemRandom"] {
                assert!(!code.contains(forbidden), "{name} uses {forbidden}");
            }
        }
    }

    /// The crate's own manifest names no runtime, no socket library and no
    /// TLS library: what does I/O is `embra-swarmd`.
    #[test]
    fn the_protocol_core_names_no_runtime_and_no_socket_among_its_dependencies() {
        let manifest = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
        let named: Vec<&str> = manifest
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_once('=').map(|(name, _)| name.trim()))
            .collect();
        for forbidden in ["tokio", "tonic", "socket2", "rustls", "tokio-rustls", "reqwest", "hyper", "mio"] {
            assert!(!named.contains(&forbidden), "the manifest names {forbidden}");
        }
        assert!(named.contains(&"ring") && named.contains(&"prost"), "it was read: {named:?}");
    }
}
