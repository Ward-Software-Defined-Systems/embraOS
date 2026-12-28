//! A member's log: the entries it wrote, in the order it wrote them, each
//! naming the hash of the one before.
//!
//! Every member keeps every member's log. A log has one writer, so two
//! copies of it never have to be merged: a copy is the log's start, as far
//! as its holder has it. Two entries of one author at one place are no
//! difference of opinion between copies but the author's own doing (a
//! restored backup, a cloned machine), and are told as that.

use prost::Message as _;
use sha2::{Digest, Sha256};

use crate::crypto::SIGNATURE_LEN;
use crate::proto::{Envelope, EnvelopeBody};
use crate::wire::ENVELOPE_MAX;

/// An entry's hash.
pub type Hash = [u8; 32];

/// The hash of an entry: of its body and its signature, as they were
/// written. Never of a re-encoding: a field a later release adds to the
/// envelope would be lost in one.
pub fn hash_of(envelope: &Envelope) -> Hash {
    let mut hash = Sha256::new();
    hash.update(b"embra-swarm entry hash v1");
    hash.update(u32::try_from(envelope.body.len()).unwrap_or(u32::MAX).to_be_bytes());
    hash.update(&envelope.body);
    hash.update(&envelope.signature);
    hash.finalize().into()
}

/// Why an envelope is no entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogFault {
    /// Larger than a log takes.
    TooLarge(usize),
    /// Its body does not read.
    NotAnEntry(String),
    /// It has no place: an entry's number starts at 1.
    NoPlace,
}

/// An entry as it is held: the envelope as its author wrote it, its body
/// read, and its hash. Reading verifies nothing: whose signature it bears
/// and whether its kind is the frame's are the member's questions.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub envelope: Envelope,
    pub body: EnvelopeBody,
    pub hash: Hash,
}

impl Entry {
    pub fn read(envelope: Envelope) -> Result<Self, LogFault> {
        let size = envelope.body.len() + envelope.signature.len();
        if size > ENVELOPE_MAX {
            return Err(LogFault::TooLarge(size));
        }
        // Entries are kept before their signature can be read, while the
        // ones before them are fetched.
        if envelope.signature.len() != SIGNATURE_LEN {
            return Err(LogFault::NotAnEntry(format!("its signature is {} bytes and not {SIGNATURE_LEN}", envelope.signature.len())));
        }
        let body = EnvelopeBody::decode(envelope.body.as_slice()).map_err(|e| LogFault::NotAnEntry(e.to_string()))?;
        if body.seq == 0 {
            return Err(LogFault::NoPlace);
        }
        let hash = hash_of(&envelope);
        Ok(Self { envelope, body, hash })
    }
}

/// What an entry is to the log it is offered to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offered {
    /// The entry after the log's head, naming the head: it is taken.
    Next,
    /// The log holds this very entry.
    Held,
    /// Entries before it are missing here: they are fetched first.
    Ahead,
    /// The log holds another entry where this one says it is, or this one
    /// names a head the log does not have: its author wrote two histories.
    Fork,
}

/// One author's log, as far as its holder has it.
#[derive(Clone, Debug, Default)]
pub struct AuthorLog {
    entries: Vec<Entry>,
}

impl AuthorLog {
    /// The number of the last entry held; 0 for an empty log.
    pub fn head(&self) -> u64 {
        self.entries.len() as u64
    }

    pub fn head_hash(&self) -> Option<Hash> {
        self.entries.last().map(|entry| entry.hash)
    }

    pub fn get(&self, seq: u64) -> Option<&Entry> {
        seq.checked_sub(1).and_then(|index| self.entries.get(usize::try_from(index).ok()?))
    }

    /// The entries from `from` to `to`, both included, as far as the log
    /// has them.
    pub fn range(&self, from: u64, to: u64) -> &[Entry] {
        let start = usize::try_from(from.saturating_sub(1)).unwrap_or(usize::MAX).min(self.entries.len());
        let end = usize::try_from(to).unwrap_or(usize::MAX).min(self.entries.len());
        &self.entries[start..end.max(start)]
    }

    pub fn offered(&self, entry: &Entry) -> Offered {
        let seq = entry.body.seq;
        if let Some(held) = self.get(seq) {
            return if held.hash == entry.hash { Offered::Held } else { Offered::Fork };
        }
        if seq > self.head() + 1 {
            return Offered::Ahead;
        }
        // The entry after the head: it names the head, or its author has
        // another history than the one held here.
        let names_the_head = match self.head_hash() {
            Some(head) => entry.body.prev == head,
            None => entry.body.prev.is_empty(),
        };
        if names_the_head { Offered::Next } else { Offered::Fork }
    }

    /// Takes the entry after the head. The caller asked `offered` first and
    /// verified the entry; any other entry is left out.
    pub fn append(&mut self, entry: Entry) -> bool {
        let next = self.offered(&entry) == Offered::Next;
        if next {
            self.entries.push(entry);
        }
        next
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::proto::EntryRef;

    /// An entry of `author` at `seq` after `prev`, of `kind`, with a
    /// signature that is its own bytes: the log does not verify one.
    pub(crate) fn entry(author: u32, seq: u64, prev: Option<Hash>, kind: &str, payload: &[u8]) -> Entry {
        let body = EnvelopeBody {
            epoch_id: vec![1; 16],
            author,
            seq,
            prev: prev.map(|hash| hash.to_vec()).unwrap_or_default(),
            start_id: 7,
            term: 1,
            leader_seq: 0,
            frame_version: 0,
            kind: kind.to_string(),
            to: Vec::new(),
            re: None::<EntryRef>,
            wall_ms: 0,
            payload: payload.to_vec(),
        };
        Entry::read(Envelope { body: body.encode_to_vec(), signature: vec![author as u8; 64] }).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::entry;
    use super::*;

    /// An entry that lies ahead is kept before its signature can be read:
    /// one with a signature of another length is no entry.
    #[test]
    fn an_entrys_signature_is_as_long_as_a_signature_is() {
        let body = EnvelopeBody { seq: 1, ..EnvelopeBody::default() }.encode_to_vec();
        assert!(Entry::read(Envelope { body: body.clone(), signature: vec![0; 64] }).is_ok());
        for length in [0, 63, 65, 100_000] {
            assert_eq!(Entry::read(Envelope { body: body.clone(), signature: vec![0; length] }), Err(LogFault::NotAnEntry(format!("its signature is {length} bytes and not 64"))));
        }
    }

    /// A log takes its author's entries in the order they were written,
    /// each naming the one before; an entry that is held is no news, and
    /// one that is ahead waits for those before it.
    #[test]
    fn a_log_takes_its_authors_entries_in_order_each_naming_the_one_before() {
        let mut log = AuthorLog::default();
        assert_eq!((log.head(), log.head_hash()), (0, None));
        let first = entry(2, 1, None, "key", b"k");
        let second = entry(2, 2, Some(first.hash), "finding", b"one");
        let third = entry(2, 3, Some(second.hash), "finding", b"two");

        assert_eq!(log.offered(&second), Offered::Ahead, "the first is missing");
        assert!(!log.append(second.clone()), "and it is not taken out of order");
        assert_eq!(log.offered(&first), Offered::Next);
        assert!(log.append(first.clone()));
        assert_eq!(log.offered(&first), Offered::Held);
        assert_eq!(log.offered(&third), Offered::Ahead);
        assert!(log.append(second.clone()) && log.append(third.clone()));
        assert_eq!((log.head(), log.head_hash()), (3, Some(third.hash)));
        assert_eq!(log.get(2), Some(&second));
        assert_eq!(log.get(0), None);
        assert_eq!(log.get(4), None);
        assert_eq!(log.range(2, 3), [second.clone(), third.clone()]);
        assert_eq!(log.range(2, 99), [second, third], "as far as the log has them");
        assert_eq!(log.range(4, 9), []);
        assert_eq!(log.range(3, 1), []);
    }

    /// Two entries of one author at one place are the author's own two
    /// histories, and so is an entry after the head that names another
    /// head. Neither is taken.
    #[test]
    fn two_entries_of_one_author_at_one_place_are_a_fork() {
        let mut log = AuthorLog::default();
        let first = entry(2, 1, None, "key", b"k");
        let second = entry(2, 2, Some(first.hash), "finding", b"one");
        log.append(first.clone());
        log.append(second.clone());

        let other_second = entry(2, 2, Some(first.hash), "finding", b"another");
        assert_ne!(other_second.hash, second.hash);
        assert_eq!(log.offered(&other_second), Offered::Fork, "another entry at a place that is held");
        let after_the_other = entry(2, 3, Some(other_second.hash), "finding", b"two");
        assert_eq!(log.offered(&after_the_other), Offered::Fork, "an entry that names a head this log does not have");
        assert!(!log.append(other_second) && !log.append(after_the_other));
        assert_eq!(log.head(), 2);

        let not_a_first = entry(2, 1, Some([9; 32]), "key", b"k");
        assert_eq!(AuthorLog::default().offered(&not_a_first), Offered::Fork, "a first entry names nothing before it");
    }

    /// An entry's hash is of its body and its signature as they were
    /// written: a change of either is another entry, and the split between
    /// the two is part of it.
    #[test]
    fn an_entrys_hash_is_of_its_body_and_its_signature_as_written() {
        let envelope = Envelope { body: b"body".to_vec(), signature: b"sig".to_vec() };
        let hash = hash_of(&envelope);
        assert_eq!(hash, hash_of(&envelope.clone()));
        assert_ne!(hash, hash_of(&Envelope { body: b"bodY".to_vec(), signature: b"sig".to_vec() }));
        assert_ne!(hash, hash_of(&Envelope { body: b"body".to_vec(), signature: b"sig2".to_vec() }));
        assert_ne!(hash, hash_of(&Envelope { body: b"bodys".to_vec(), signature: b"ig".to_vec() }), "the same bytes, split elsewhere");
    }

    /// An envelope that is no entry is told apart when it is read: one over
    /// the size a log takes, one whose body does not read, one without a
    /// place.
    #[test]
    fn an_envelope_that_is_no_entry_is_not_read_as_one() {
        let large = Envelope { body: vec![0; ENVELOPE_MAX], signature: vec![0; 64] };
        assert_eq!(Entry::read(large), Err(LogFault::TooLarge(ENVELOPE_MAX + 64)));
        let garbage = Envelope { body: vec![0xff; 12], signature: vec![0; 64] };
        assert!(matches!(Entry::read(garbage), Err(LogFault::NotAnEntry(_))));
        let no_place = Envelope { body: EnvelopeBody::default().encode_to_vec(), signature: vec![0; 64] };
        assert_eq!(Entry::read(no_place), Err(LogFault::NoPlace));
    }
}
