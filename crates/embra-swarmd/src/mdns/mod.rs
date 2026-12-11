//! mDNS (experimental): the machine answers to its name under `.local` and
//! announces its consoles by DNS-SD while the operator has it switched on
//! (`embra_boot::mdns`), and asks for another machine's name for an
//! invitation whether it is on or not. The codec (`wire`), the responder
//! (`responder`) and the resolver (`resolver`) do no I/O: they are handed
//! the time, random bytes and what arrived, and hand back what to send, as
//! the swarm's own protocol is. `sockets` is their I/O.

pub mod resolver;
pub mod responder;
pub mod sockets;
pub mod wire;

#[cfg(test)]
mod guards {
    use std::path::Path;

    /// The codec, the responder and the resolver read no clock, open no
    /// file and no socket, start no thread and draw no random number: a test
    /// of them is the whole of what happens, and the same every time.
    #[test]
    fn the_responder_reads_no_clock_and_opens_nothing() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/mdns");
        for file in ["wire.rs", "responder.rs", "resolver.rs"] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            let code = text.split("#[cfg(test)]").next().unwrap_or_default();
            assert!(code.len() > 2_000, "{file}: its code is read");
            for forbidden in ["Instant::now", "SystemTime::now", "std::fs", "std::thread", "std::env", "tokio", "socket2", "UdpSocket", "SystemRandom", "rand::"] {
                assert!(!code.contains(forbidden), "{file} uses {forbidden}");
            }
        }
    }
}
