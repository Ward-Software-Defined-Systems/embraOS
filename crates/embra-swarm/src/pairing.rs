//! The pairing code: six digits that two operators compare, each on the
//! page of its own machine, before one machine is admitted by the other.
//!
//! The two machines have a TLS session in which each showed a certificate
//! and its CA's. Nothing yet says that the session's other end is the
//! machine the operator means: someone between the two could hold a
//! session with each. The code ties what each operator sees to the one
//! session its own machine is in:
//!
//! 1. The inviter draws a nonce and sends a commitment to it.
//! 2. The invited side draws a nonce and sends it.
//! 3. The inviter reveals its nonce, and the invited side checks it
//!    against the commitment.
//!
//! The code is made of the session's exported secret, both nonces, both
//! CA key fingerprints as each side saw them in TLS, and the invitation's
//! id. Someone in the middle has two sessions with two exported secrets,
//! and has to fix its own nonce toward each machine before it learns that
//! machine's: it cannot try values until two codes match, and the two
//! operators see different codes but for one chance in a million.
//!
//! The session's exported secret alone would not do: whoever plays the
//! TLS server chooses its part of every handshake, and could try
//! handshakes until a code of six digits matches.

use ring::hkdf;
use sha2::{Digest, Sha256};

use crate::crypto::Entropy;
use crate::id::KeyFp;
use crate::proto::{PairCommit, PairNonce, PairReveal};

pub const NONCE_LEN: usize = 32;
/// The invitation's id: random bytes of the inviter's.
pub const INVITE_ID_LEN: usize = 16;
/// How much is exported of the TLS session, and under which label; the
/// invitation's id is the export's context.
pub const EXPORT_LEN: usize = 32;
pub const EXPORT_LABEL: &[u8] = b"EXPERIMENTAL embra-swarm pairing";

/// Why a pairing ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingFault {
    /// A nonce or a commitment of another length than they have.
    Malformed,
    /// The nonce that was revealed is not the one that was committed to:
    /// the other end changed its mind after it saw this side's nonce.
    NotTheCommitted,
}

impl std::fmt::Display for PairingFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "the other machine sent a pairing message that is not one",
            Self::NotTheCommitted => "the other machine revealed another number than the one it had committed to",
        })
    }
}

fn commitment(nonce: &[u8], exported: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"embra-swarm pairing commitment v1\0");
    hash.update(nonce);
    hash.update(exported);
    hash.finalize().into()
}

/// What a code is made of, as one side has it.
pub struct Seen<'a> {
    /// The session's exported secret ([`EXPORT_LABEL`], with the
    /// invitation's id as context).
    pub exported: &'a [u8],
    pub inviter_nonce: &'a [u8],
    pub invited_nonce: &'a [u8],
    /// The CA key fingerprints, as this side saw them in TLS.
    pub inviter: &'a KeyFp,
    pub invited: &'a KeyFp,
    pub invite_id: &'a [u8],
}

struct Eight;

impl hkdf::KeyType for Eight {
    fn len(&self) -> usize {
        8
    }
}

/// The six digits.
pub fn code(seen: &Seen<'_>) -> String {
    let mut made_of = Vec::with_capacity(seen.exported.len() + 2 * NONCE_LEN + 64 + seen.invite_id.len());
    for part in [seen.exported, seen.inviter_nonce, seen.invited_nonce, &seen.inviter.0, &seen.invited.0, seen.invite_id] {
        // Each part with its length, so that no two sets of parts read as
        // the same bytes.
        made_of.extend_from_slice(&(part.len() as u32).to_be_bytes());
        made_of.extend_from_slice(part);
    }
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"embra-swarm pairing code v1").extract(&made_of);
    let mut eight = [0u8; 8];
    let info = [b"six digits".as_slice()];
    // Eight bytes are far below what HKDF with SHA-256 gives.
    prk.expand(&info, Eight).and_then(|okm| okm.fill(&mut eight)).unwrap_or_else(|_| unreachable!("eight bytes of HKDF-SHA256"));
    format!("{:06}", u64::from_be_bytes(eight) % 1_000_000)
}

/// The inviter's part: it commits first and reveals last.
pub struct Inviter {
    nonce: [u8; NONCE_LEN],
}

impl Inviter {
    pub fn new(entropy: &mut dyn Entropy) -> Self {
        let mut nonce = [0u8; NONCE_LEN];
        entropy.fill(&mut nonce);
        Self { nonce }
    }

    /// The commitment to this side's nonce, for the session whose
    /// exported secret is `exported`.
    pub fn commit(&self, exported: &[u8]) -> PairCommit {
        PairCommit { sha256: commitment(&self.nonce, exported).to_vec() }
    }

    /// The invited side's nonce arrived: this side's is revealed, and the
    /// code is known. Consumes the part, so a nonce is revealed once and
    /// for one nonce of the other side.
    pub fn reveal(self, exported: &[u8], invited_nonce: &PairNonce, inviter: &KeyFp, invited: &KeyFp, invite_id: &[u8]) -> Result<(PairReveal, String), PairingFault> {
        if invited_nonce.nonce.len() != NONCE_LEN {
            return Err(PairingFault::Malformed);
        }
        let code = code(&Seen { exported, inviter_nonce: &self.nonce, invited_nonce: &invited_nonce.nonce, inviter, invited, invite_id });
        Ok((PairReveal { nonce: self.nonce.to_vec() }, code))
    }
}

/// The invited side's part: it answers a commitment with its nonce, and
/// checks what is revealed against the commitment.
pub struct Invited {
    nonce: [u8; NONCE_LEN],
    committed: [u8; 32],
}

impl Invited {
    /// The inviter's commitment arrived: this side draws its nonce and
    /// sends it. No nonce is sent before a commitment is held.
    pub fn answer(commit: &PairCommit, entropy: &mut dyn Entropy) -> Result<(Self, PairNonce), PairingFault> {
        let committed: [u8; 32] = commit.sha256.as_slice().try_into().map_err(|_| PairingFault::Malformed)?;
        let mut nonce = [0u8; NONCE_LEN];
        entropy.fill(&mut nonce);
        Ok((Self { nonce, committed }, PairNonce { nonce: nonce.to_vec() }))
    }

    /// The inviter revealed its nonce: it is the one it committed to, or
    /// the pairing ends. With it the code is known.
    pub fn revealed(self, exported: &[u8], reveal: &PairReveal, inviter: &KeyFp, invited: &KeyFp, invite_id: &[u8]) -> Result<String, PairingFault> {
        if reveal.nonce.len() != NONCE_LEN {
            return Err(PairingFault::Malformed);
        }
        if commitment(&reveal.nonce, exported) != self.committed {
            return Err(PairingFault::NotTheCommitted);
        }
        Ok(code(&Seen { exported, inviter_nonce: &reveal.nonce, invited_nonce: &self.nonce, inviter, invited, invite_id }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes from a counter: a pairing's two machines each have their own.
    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, out: &mut [u8]) {
            for byte in out {
                self.0 = self.0.wrapping_mul(31).wrapping_add(7);
                *byte = self.0;
            }
        }
    }

    const ASPEN: KeyFp = KeyFp([0xA1; 32]);
    const EMBRA: KeyFp = KeyFp([0xE3; 32]);
    const BETWEEN: KeyFp = KeyFp([0x66; 32]);
    const INVITE: [u8; INVITE_ID_LEN] = [9; INVITE_ID_LEN];

    /// One whole exchange between an inviter and an invited side that
    /// hold the sessions `at_inviter` and `at_invited`, and saw each
    /// other's CA keys as given. The two codes.
    fn exchange(seed: u8, at_inviter: (&[u8], &KeyFp, &KeyFp), at_invited: (&[u8], &KeyFp, &KeyFp)) -> (String, String) {
        let inviter = Inviter::new(&mut Counter(seed));
        let commit = inviter.commit(at_inviter.0);
        // Whoever is between the two can pass the commitment on only as it
        // is, or make one of its own for the session it holds with the
        // invited side. Here it is passed on, re-made for that session.
        let between = Inviter::new(&mut Counter(seed.wrapping_add(101)));
        let same_session = at_inviter.0 == at_invited.0;
        let commit = if same_session { commit } else { between.commit(at_invited.0) };
        let (invited, nonce) = Invited::answer(&commit, &mut Counter(seed.wrapping_add(53))).unwrap();
        if same_session {
            let (reveal, at_the_inviter) = inviter.reveal(at_inviter.0, &nonce, at_inviter.1, at_inviter.2, &INVITE).unwrap();
            let at_the_invited = invited.revealed(at_invited.0, &reveal, at_invited.1, at_invited.2, &INVITE).unwrap();
            return (at_the_inviter, at_the_invited);
        }
        // The one between answers the inviter with a nonce of its own, and
        // reveals its own to the invited side.
        let own = PairNonce { nonce: vec![seed; NONCE_LEN] };
        let (_, at_the_inviter) = inviter.reveal(at_inviter.0, &own, at_inviter.1, at_inviter.2, &INVITE).unwrap();
        let (reveal, _) = between.reveal(at_invited.0, &nonce, at_invited.1, at_invited.2, &INVITE).unwrap();
        let at_the_invited = invited.revealed(at_invited.0, &reveal, at_invited.1, at_invited.2, &INVITE).unwrap();
        (at_the_inviter, at_the_invited)
    }

    /// Two machines in one session derive one code: six digits, the same
    /// on both pages.
    #[test]
    fn both_ends_of_one_session_derive_one_code() {
        let session = [0x5E; EXPORT_LEN];
        let (at_the_inviter, at_the_invited) = exchange(1, (&session, &EMBRA, &ASPEN), (&session, &EMBRA, &ASPEN));
        assert_eq!(at_the_inviter, at_the_invited);
        assert_eq!(at_the_inviter.len(), 6);
        assert!(at_the_inviter.bytes().all(|digit| digit.is_ascii_digit()), "{at_the_inviter}");
        // Another exchange in the same session has another code: the nonces are new.
        let (again, _) = exchange(2, (&session, &EMBRA, &ASPEN), (&session, &EMBRA, &ASPEN));
        assert_ne!(again, at_the_inviter);
    }

    /// Someone between the two machines holds a session with each, shows
    /// each a CA of its own, and plays the exchange with both. The two
    /// operators see two codes.
    #[test]
    fn the_code_differs_when_someone_sits_between_the_two_machines() {
        for seed in 0..200u8 {
            let with_the_inviter = [seed; EXPORT_LEN];
            let with_the_invited = [seed.wrapping_add(1); EXPORT_LEN];
            let (at_the_inviter, at_the_invited) = exchange(seed, (&with_the_inviter, &EMBRA, &BETWEEN), (&with_the_invited, &BETWEEN, &ASPEN));
            assert_ne!(at_the_inviter, at_the_invited, "exchange {seed}");
        }
    }

    /// The code is of everything a side has: another session, another
    /// nonce, another CA key on either side or another invitation gives
    /// another code.
    #[test]
    fn the_code_is_of_everything_a_side_has() {
        let (exported, other) = ([1u8; EXPORT_LEN], [2u8; EXPORT_LEN]);
        let (first, second) = ([3u8; NONCE_LEN], [4u8; NONCE_LEN]);
        let seen = || Seen { exported: &exported, inviter_nonce: &first, invited_nonce: &second, inviter: &EMBRA, invited: &ASPEN, invite_id: &INVITE };
        let code_of = code(&seen());
        assert_eq!(code_of, code(&seen()), "the same of the same");
        let others = [
            Seen { exported: &other, ..seen() },
            Seen { inviter_nonce: &second, ..seen() },
            Seen { invited_nonce: &first, ..seen() },
            Seen { inviter: &BETWEEN, ..seen() },
            Seen { invited: &BETWEEN, ..seen() },
            Seen { inviter: &ASPEN, invited: &EMBRA, ..seen() },
            Seen { invite_id: &[8; INVITE_ID_LEN], ..seen() },
            // The parts are told apart: a byte moved from one to the next is another code.
            Seen { exported: &exported[..EXPORT_LEN - 1], ..seen() },
        ];
        for (n, another) in others.iter().enumerate() {
            assert_ne!(code(another), code_of, "case {n}");
        }
    }

    /// The invited side holds the inviter to its commitment: a nonce
    /// chosen after the invited side's was seen ends the pairing.
    #[test]
    fn a_nonce_that_does_not_match_its_commitment_ends_the_pairing() {
        let session = [0x5E; EXPORT_LEN];
        let inviter = Inviter::new(&mut Counter(1));
        let commit = inviter.commit(&session);
        let (invited, nonce) = Invited::answer(&commit, &mut Counter(2)).unwrap();
        let another = PairReveal { nonce: vec![0x77; NONCE_LEN] };
        assert_eq!(invited.revealed(&session, &another, &EMBRA, &ASPEN, &INVITE), Err(PairingFault::NotTheCommitted));

        // A commitment made for another session is none for this one.
        let (invited, nonce_again) = Invited::answer(&inviter.commit(&[0x11; EXPORT_LEN]), &mut Counter(2)).unwrap();
        assert_eq!(nonce, nonce_again);
        let (reveal, _) = inviter.reveal(&session, &nonce, &EMBRA, &ASPEN, &INVITE).unwrap();
        assert_eq!(invited.revealed(&session, &reveal, &EMBRA, &ASPEN, &INVITE), Err(PairingFault::NotTheCommitted));

        // Messages of another length than they have.
        assert!(matches!(Invited::answer(&PairCommit { sha256: vec![1; 31] }, &mut Counter(3)), Err(PairingFault::Malformed)));
        let inviter = Inviter::new(&mut Counter(1));
        assert!(matches!(inviter.reveal(&session, &PairNonce { nonce: vec![1; 8] }, &EMBRA, &ASPEN, &INVITE), Err(PairingFault::Malformed)));
        let (invited, _) = Invited::answer(&Inviter::new(&mut Counter(1)).commit(&session), &mut Counter(2)).unwrap();
        assert_eq!(invited.revealed(&session, &PairReveal { nonce: Vec::new() }, &EMBRA, &ASPEN, &INVITE), Err(PairingFault::Malformed));
        assert_eq!(PairingFault::NotTheCommitted.to_string(), "the other machine revealed another number than the one it had committed to");
    }
}
