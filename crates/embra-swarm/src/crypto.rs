//! Signing and sealing.
//!
//! An entry, a pulse and a beacon are signed (Ed25519) by the bus key of
//! the start that wrote them. A datagram of an epoch is sealed
//! (ChaCha20-Poly1305) under a sub-key of the epoch's key generation that
//! is one member's and one start's: every start begins its counter at
//! zero, and no nonce is ever used twice with one key.

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf;
use ring::signature::{self, Ed25519KeyPair, KeyPair as _};
use sha2::{Digest, Sha256};

use crate::id::{EpochId, Generation, KeyFp, StartId};

pub const PUBLIC_KEY_LEN: usize = 32;
pub const SIGNATURE_LEN: usize = 64;
pub const KEY_LEN: usize = 32;

/// Where random bytes come from: the service's, from the system; a
/// simulated network's, from its seed.
pub trait Entropy {
    fn fill(&mut self, out: &mut [u8]);
}

/// One start's signing key for the bus. It lives as long as the start and
/// is never written anywhere.
pub struct BusKey {
    pair: Ed25519KeyPair,
}

impl BusKey {
    /// The key of a seed of 32 bytes.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        // A seed of 32 bytes is every seed ring takes.
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).unwrap_or_else(|_| unreachable!("a 32-byte seed"));
        Self { pair }
    }

    pub fn generate(entropy: &mut dyn Entropy) -> Self {
        let mut seed = [0u8; 32];
        entropy.fill(&mut seed);
        let key = Self::from_seed(&seed);
        seed.fill(0);
        key
    }

    pub fn public(&self) -> [u8; PUBLIC_KEY_LEN] {
        let mut out = [0u8; PUBLIC_KEY_LEN];
        out.copy_from_slice(self.pair.public_key().as_ref());
        out
    }

    /// The signature over `context` and `body`.
    pub fn sign(&self, context: &[u8], body: &[u8]) -> Vec<u8> {
        self.pair.sign(&[context, body].concat()).as_ref().to_vec()
    }
}

/// Whether `signature` is `public`'s over `context` and `body`.
pub fn verify(public: &[u8], context: &[u8], body: &[u8], signature: &[u8]) -> bool {
    public.len() == PUBLIC_KEY_LEN
        && signature.len() == SIGNATURE_LEN
        && signature::UnparsedPublicKey::new(&signature::ED25519, public).verify(&[context, body].concat(), signature).is_ok()
}

/// One key generation of an epoch's bus: 32 random bytes of the leader's.
/// Held in memory by the members and never written to disk.
#[derive(Clone, PartialEq, Eq)]
pub struct EpochKey([u8; KEY_LEN]);

impl EpochKey {
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    pub fn generate(entropy: &mut dyn Entropy) -> Self {
        let mut key = [0u8; KEY_LEN];
        entropy.fill(&mut key);
        Self(key)
    }

    pub fn bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }

    /// Eight bytes that tell a holder it has the generation's key, and say
    /// nothing else of it: what a `rekey` entry carries.
    pub fn check(&self) -> [u8; 8] {
        let mut hash = Sha256::new();
        hash.update(b"embra-swarm key check v1");
        hash.update(self.0);
        let mut out = [0u8; 8];
        out.copy_from_slice(&hash.finalize()[..8]);
        out
    }
}

impl Drop for EpochKey {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl std::fmt::Debug for EpochKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EpochKey(..)")
    }
}

/// The seal of one member's one start under one key generation.
pub struct Sealer {
    key: LessSafeKey,
}

/// The sub-key of `generation`'s `key` for `member`'s start `start`.
pub fn sealer(epoch: &EpochId, key: &EpochKey, generation: Generation, member: &KeyFp, start: StartId) -> Sealer {
    let mut info = Vec::with_capacity(18 + 8 + 8 + 32 + 8);
    info.extend_from_slice(b"embra-swarm bus v1");
    info.extend_from_slice(&generation.term.to_be_bytes());
    info.extend_from_slice(&generation.n.to_be_bytes());
    info.extend_from_slice(&member.0);
    info.extend_from_slice(&start.0.to_be_bytes());
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &epoch.0).extract(key.bytes());
    // The length asked for is the algorithm's own key length, which HKDF
    // with SHA-256 always gives.
    let info = [info.as_slice()];
    let okm = prk.expand(&info, &aead::CHACHA20_POLY1305).unwrap_or_else(|_| unreachable!("a 32-byte key of HKDF-SHA256"));
    Sealer { key: LessSafeKey::new(UnboundKey::from(okm)) }
}

fn nonce(counter: u64) -> Nonce {
    let mut bytes = [0u8; aead::NONCE_LEN];
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

impl Sealer {
    /// `plain` sealed at `counter`, held to `header`: the ciphertext with
    /// its tag. A sender uses a counter once.
    pub fn seal(&self, counter: u64, header: &[u8], plain: &[u8]) -> Vec<u8> {
        let mut out = plain.to_vec();
        // Sealing fails only for an input longer than the algorithm takes,
        // gigabytes past a datagram.
        self.key
            .seal_in_place_append_tag(nonce(counter), Aad::from(header), &mut out)
            .unwrap_or_else(|_| unreachable!("a datagram is far below the algorithm's limit"));
        out
    }

    /// What `sealed` held, when it was sealed by this sub-key at `counter`
    /// with `header`, and not a byte of either was changed.
    pub fn open(&self, counter: u64, header: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let mut buffer = sealed.to_vec();
        let plain = self.key.open_in_place(nonce(counter), Aad::from(header), &mut buffer).ok()?.len();
        buffer.truncate(plain);
        Some(buffer)
    }
}

/// The counters seen of one member's one start: a counter is taken once,
/// and one that is older than the 64 before the newest never.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayWindow {
    top: Option<u64>,
    /// Bit `i`: the counter `top - i` was seen.
    seen: u64,
}

impl ReplayWindow {
    /// Whether `counter` was not seen and is not too old to tell. Asked
    /// before any cryptography.
    pub fn is_new(&self, counter: u64) -> bool {
        match self.top {
            None => true,
            Some(top) if counter > top => true,
            Some(top) => {
                let back = top - counter;
                back < 64 && self.seen & (1 << back) == 0
            }
        }
    }

    /// Marks `counter` as seen. Called only once the datagram's seal held
    /// and its message is its author's own and new on the bus
    /// (`Member::datagram`): a member that holds the epoch's key moves
    /// another member's window neither with a datagram it made up nor with
    /// one it sealed again around a message that member sent before.
    pub fn accept(&mut self, counter: u64) {
        match self.top {
            None => {
                self.top = Some(counter);
                self.seen = 1;
            }
            Some(top) if counter > top => {
                let ahead = counter - top;
                self.seen = if ahead >= 64 { 0 } else { self.seen << ahead };
                self.seen |= 1;
                self.top = Some(counter);
            }
            Some(top) => {
                let back = top - counter;
                if back < 64 {
                    self.seen |= 1 << back;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{CTX_ENTRY, CTX_PULSE};

    const EPOCH: EpochId = EpochId([9; 16]);
    const MEMBER: KeyFp = KeyFp([1; 32]);
    const OTHER: KeyFp = KeyFp([2; 32]);
    const FIRST: Generation = Generation { term: 1, n: 1 };

    fn key() -> EpochKey {
        EpochKey::from_slice(&[5; 32]).unwrap()
    }

    /// A signature is its key's over its context and its body, and over
    /// nothing else: a pulse's signature is none for an entry of the same
    /// bytes.
    #[test]
    fn a_signature_holds_for_its_key_its_context_and_its_body_alone() {
        let (mine, theirs) = (BusKey::from_seed(&[1; 32]), BusKey::from_seed(&[2; 32]));
        let signature = mine.sign(CTX_ENTRY, b"an entry");
        assert_eq!(signature.len(), SIGNATURE_LEN);
        assert!(verify(&mine.public(), CTX_ENTRY, b"an entry", &signature));
        assert!(!verify(&theirs.public(), CTX_ENTRY, b"an entry", &signature), "another key");
        assert!(!verify(&mine.public(), CTX_PULSE, b"an entry", &signature), "another context");
        assert!(!verify(&mine.public(), CTX_ENTRY, b"an entrY", &signature), "another body");
        assert!(!verify(&mine.public()[..31], CTX_ENTRY, b"an entry", &signature), "a short key is no key");
        assert!(!verify(&mine.public(), CTX_ENTRY, b"an entry", &signature[..63]), "a short signature is none");
        assert_eq!(BusKey::from_seed(&[1; 32]).public(), mine.public(), "a seed gives its key");
    }

    /// A datagram that was altered on its way is refused: a byte of the
    /// ciphertext, of the tag or of the header, or another counter.
    #[test]
    fn a_datagram_altered_on_the_way_is_refused() {
        let seal = sealer(&EPOCH, &key(), FIRST, &MEMBER, StartId(7));
        let header = [3u8; 40];
        let sealed = seal.seal(11, &header, b"a pulse");
        assert_eq!(sealed.len(), b"a pulse".len() + 16);
        assert_eq!(seal.open(11, &header, &sealed).as_deref(), Some(&b"a pulse"[..]));

        for at in 0..sealed.len() {
            let mut altered = sealed.clone();
            altered[at] ^= 1;
            assert_eq!(seal.open(11, &header, &altered), None, "byte {at} of the ciphertext and its tag");
        }
        let mut other_header = header;
        other_header[5] ^= 1;
        assert_eq!(seal.open(11, &other_header, &sealed), None, "the header is held to by the seal");
        assert_eq!(seal.open(12, &header, &sealed), None, "another counter");
        assert_eq!(seal.open(11, &header, &sealed[..15]), None, "shorter than a tag");
    }

    /// The sub-key is one member's and one start's, under one key
    /// generation of one epoch. A start that begins its counter at zero
    /// again seals under another key than the start before, and what one
    /// member sealed opens under no other member's sub-key.
    #[test]
    fn each_member_and_each_start_seals_under_a_key_of_its_own() {
        let header = [0u8; 40];
        let seal = sealer(&EPOCH, &key(), FIRST, &MEMBER, StartId(7));
        let sealed = seal.seal(0, &header, b"the same words");
        let others = [
            ("another start", sealer(&EPOCH, &key(), FIRST, &MEMBER, StartId(8))),
            ("another member", sealer(&EPOCH, &key(), FIRST, &OTHER, StartId(7))),
            ("the next generation", sealer(&EPOCH, &key(), Generation { term: 1, n: 2 }, &MEMBER, StartId(7))),
            ("a later term", sealer(&EPOCH, &key(), Generation { term: 2, n: 1 }, &MEMBER, StartId(7))),
            ("another epoch", sealer(&EpochId([8; 16]), &key(), FIRST, &MEMBER, StartId(7))),
            ("another key", sealer(&EPOCH, &EpochKey::from_slice(&[6; 32]).unwrap(), FIRST, &MEMBER, StartId(7))),
        ];
        for (what, other) in &others {
            assert_eq!(other.open(0, &header, &sealed), None, "{what}");
            assert_ne!(other.seal(0, &header, b"the same words"), sealed, "{what}: the counter 0 under another key");
        }
        assert_eq!(sealer(&EPOCH, &key(), FIRST, &MEMBER, StartId(7)).open(0, &header, &sealed).as_deref(), Some(&b"the same words"[..]));
    }

    /// A counter is taken once. One that arrives late is taken while it is
    /// among the 64 before the newest; an older one is refused, seen or
    /// not, since nobody can tell.
    #[test]
    fn a_replayed_datagram_is_refused() {
        let mut window = ReplayWindow::default();
        assert!(window.is_new(5));
        window.accept(5);
        assert!(!window.is_new(5), "the same counter again");
        assert!(window.is_new(3), "one that was overtaken on the way");
        window.accept(3);
        assert!(!window.is_new(3));
        assert!(window.is_new(4));

        window.accept(100);
        assert!(!window.is_new(5) && !window.is_new(3), "seen, and out of the window now");
        assert!(!window.is_new(36), "older than the 64 before the newest: refused unseen");
        assert!(window.is_new(37), "the oldest the window still tells");
        window.accept(37);
        assert!(!window.is_new(37));
        assert!(!window.is_new(100));

        window.accept(100 + 64);
        assert!(!window.is_new(100), "a jump of the window's whole width forgets nothing it must refuse");
        assert!(window.is_new(101));
        window.accept(u64::MAX);
        assert!(!window.is_new(u64::MAX));
    }

    /// The check a `rekey` entry carries is its key's own and shows nothing
    /// of the key; a key is not printed.
    #[test]
    fn a_keys_check_is_its_own_and_a_key_is_never_printed() {
        let (one, other) = (key(), EpochKey::from_slice(&[6; 32]).unwrap());
        assert_eq!(one.check(), key().check());
        assert_ne!(one.check(), other.check());
        assert_ne!(one.check(), one.bytes()[..8]);
        assert_eq!(format!("{one:?}"), "EpochKey(..)");
        assert_eq!(EpochKey::from_slice(&[0; 31]), None);
    }

    struct Counting(u8);
    impl Entropy for Counting {
        fn fill(&mut self, out: &mut [u8]) {
            for byte in out {
                self.0 = self.0.wrapping_add(1);
                *byte = self.0;
            }
        }
    }

    #[test]
    fn keys_are_made_of_the_entropy_they_are_handed() {
        let mut entropy = Counting(0);
        let first = BusKey::generate(&mut entropy);
        let second = BusKey::generate(&mut entropy);
        assert_ne!(first.public(), second.public());
        assert_ne!(EpochKey::generate(&mut entropy), EpochKey::generate(&mut entropy));
        let mut again = Counting(0);
        assert_eq!(BusKey::generate(&mut again).public(), first.public(), "the same bytes give the same key");
    }
}
