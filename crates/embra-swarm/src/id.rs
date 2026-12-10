//! What things are called on the wire: an epoch, a machine's CA key, a
//! start of the service, a key generation.

use sha2::{Digest, Sha256};

/// An epoch's id: sixteen random bytes, drawn when it is formed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EpochId(pub [u8; 16]);

impl EpochId {
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    /// What a datagram's header carries of the epoch: eight bytes of a hash
    /// of its id. A listener that is in no epoch learns nothing of an id
    /// from it; a member knows its own.
    pub fn tag(&self) -> [u8; 8] {
        let mut hash = Sha256::new();
        hash.update(b"embra-swarm tag v1");
        hash.update(self.0);
        let mut tag = [0u8; 8];
        tag.copy_from_slice(&hash.finalize()[..8]);
        tag
    }

    /// The id in the words a session and a directory are named with:
    /// lowercase hex.
    pub fn hex(&self) -> String {
        hex(&self.0)
    }
}

/// A machine, as the swarm knows it: the SHA-256 of its CA's public key
/// (the SubjectPublicKeyInfo). It stays the same when the CA's certificate
/// is issued again for a new hostname.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyFp(pub [u8; 32]);

impl KeyFp {
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    pub fn hex(&self) -> String {
        hex(&self.0)
    }
}

/// One start of the service on one machine: drawn at the start, so a
/// counter that begins at zero again never meets a key it was used with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StartId(pub u64);

/// A key generation of the bus: the term it was made in, and its number in
/// that term. A later one is greater.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Generation {
    pub term: u64,
    pub n: u64,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap_or('0'));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_epochs_tag_is_its_own_and_says_nothing_of_its_id() {
        let (one, other) = (EpochId([1; 16]), EpochId([2; 16]));
        assert_eq!(one.tag(), one.tag());
        assert_ne!(one.tag(), other.tag());
        assert_ne!(one.tag(), one.0[..8], "no part of the id itself");
        assert_eq!(one.hex(), "01".repeat(16));
        assert_eq!(EpochId::from_slice(&[0; 15]), None);
        assert_eq!(KeyFp::from_slice(&[7; 32]), Some(KeyFp([7; 32])));
        assert_eq!(KeyFp([0xab; 32]).hex(), "ab".repeat(32));
    }

    #[test]
    fn a_later_key_generation_is_the_greater_one() {
        let first = Generation { term: 1, n: 1 };
        assert!(Generation { term: 1, n: 2 } > first);
        assert!(Generation { term: 2, n: 1 } > Generation { term: 1, n: 9 }, "a later term's first is after an earlier term's last");
    }
}
