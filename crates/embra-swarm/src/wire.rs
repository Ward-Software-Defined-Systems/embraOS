//! The bytes outside the messages: a datagram's header, a link's framing,
//! the bounds, and the contexts a signature is made under.

/// The first four bytes of every datagram of the swarm's.
pub const MAGIC: [u8; 4] = *b"ESW1";

/// The protocol's number, which a beacon carries.
pub const PROTOCOL: u32 = 1;

/// A beacon's header: the magic, the type, three zero bytes. An encoded
/// `Signed` follows.
pub const BEACON_HEADER_LEN: usize = 8;
/// A sealed datagram's header. It is the seal's associated data.
pub const HEADER_LEN: usize = 40;
/// The seal's tag, after the ciphertext.
pub const TAG_LEN: usize = 16;

/// No datagram is larger: it passes a link of 1280 bytes whole, the least
/// IPv6 asks of one, with room for the headers under it.
pub const DATAGRAM_MAX: usize = 1200;
/// What a sealed datagram holds at most, before the seal.
pub const SEALED_PLAIN_MAX: usize = DATAGRAM_MAX - HEADER_LEN - TAG_LEN;
/// An entry whose payload is larger goes over links alone.
pub const BUS_PAYLOAD_MAX: usize = 900;

/// The largest entry a log takes.
pub const ENVELOPE_MAX: usize = 1 << 20;
/// The largest frame a link takes: an entry, and what a frame holds around
/// several small ones.
pub const LINK_FRAME_MAX: usize = ENVELOPE_MAX + (64 << 10);

// An entry's payload leaves room in a datagram for what is around it, and
// a frame for an entry.
const _: () = assert!(BUS_PAYLOAD_MAX + 200 < SEALED_PLAIN_MAX);
const _: () = assert!(ENVELOPE_MAX < LINK_FRAME_MAX);

/// What a signature is made under, by what it signs: a signature for one
/// is no signature for another.
pub const CTX_ENTRY: &[u8] = b"embra-swarm entry v1\0";
pub const CTX_PULSE: &[u8] = b"embra-swarm pulse v1\0";
pub const CTX_BEACON: &[u8] = b"embra-swarm beacon v1\0";
pub const CTX_ACCEPTANCE: &[u8] = b"embra-swarm acceptance v1\0";
pub const CTX_BUS_KEY: &[u8] = b"embra-swarm bus key v1\0";
/// What a member signs when it says that a stream of the ledger is its own.
pub const CTX_LEDGER_STREAM: &[u8] = b"embra-swarm ledger stream v1\0";
/// What an epoch's leader signs when it seals the charter: the answers
/// it is sealed with, as a set.
pub const CTX_SEALED_SET: &[u8] = b"embra-swarm sealed set v1\0";

const TYPE_BEACON: u8 = 1;
const TYPE_SEALED: u8 = 2;

/// Why a datagram or a frame is not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// Shorter than its header.
    Short,
    /// Longer than a datagram of the swarm's is.
    Long,
    /// Not a datagram of the swarm's.
    NotOurs,
    /// A type this protocol does not have.
    Type(u8),
    /// A link's frame over the bound: the link is closed.
    FrameTooLong(usize),
}

/// A sealed datagram's header. It is read before anything is trusted, and
/// what it says is held to by the seal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The author's index in the charter.
    pub member: u8,
    pub epoch_tag: [u8; 8],
    pub key_term: u32,
    pub key_generation: u32,
    pub start_id: u64,
    pub counter: u64,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[..4].copy_from_slice(&MAGIC);
        out[4] = TYPE_SEALED;
        out[5] = self.member;
        out[8..16].copy_from_slice(&self.epoch_tag);
        out[16..20].copy_from_slice(&self.key_term.to_be_bytes());
        out[20..24].copy_from_slice(&self.key_generation.to_be_bytes());
        out[24..32].copy_from_slice(&self.start_id.to_be_bytes());
        out[32..40].copy_from_slice(&self.counter.to_be_bytes());
        out
    }
}

/// A datagram as it was read, with nothing of it trusted yet.
#[derive(Debug, PartialEq, Eq)]
pub enum Datagram<'a> {
    /// A beacon: an encoded `Signed`, in the clear.
    Beacon(&'a [u8]),
    /// A sealed datagram: its header, the header's own bytes (the seal's
    /// associated data) and the ciphertext with its tag.
    Sealed { header: Header, associated: &'a [u8], sealed: &'a [u8] },
}

/// A beacon's datagram around its signed message.
pub fn beacon_datagram(signed: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(BEACON_HEADER_LEN + signed.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&[TYPE_BEACON, 0, 0, 0]);
    out.extend_from_slice(signed);
    out
}

fn array<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(bytes);
    out
}

/// Reads a datagram's outside: whose it is and of which type.
pub fn read(datagram: &[u8]) -> Result<Datagram<'_>, WireError> {
    if datagram.len() > DATAGRAM_MAX {
        return Err(WireError::Long);
    }
    if datagram.len() < BEACON_HEADER_LEN {
        return Err(WireError::Short);
    }
    if datagram[..4] != MAGIC {
        return Err(WireError::NotOurs);
    }
    match datagram[4] {
        TYPE_BEACON => Ok(Datagram::Beacon(&datagram[BEACON_HEADER_LEN..])),
        TYPE_SEALED => {
            if datagram.len() < HEADER_LEN + TAG_LEN {
                return Err(WireError::Short);
            }
            let header = Header {
                member: datagram[5],
                epoch_tag: array(&datagram[8..16]),
                key_term: u32::from_be_bytes(array(&datagram[16..20])),
                key_generation: u32::from_be_bytes(array(&datagram[20..24])),
                start_id: u64::from_be_bytes(array(&datagram[24..32])),
                counter: u64::from_be_bytes(array(&datagram[32..40])),
            };
            Ok(Datagram::Sealed { header, associated: &datagram[..HEADER_LEN], sealed: &datagram[HEADER_LEN..] })
        }
        other => Err(WireError::Type(other)),
    }
}

/// A link's frame around a message: its length in four bytes, then the
/// message.
pub fn framed(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + message.len());
    out.extend_from_slice(&u32::try_from(message.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(message);
    out
}

/// A link's bytes as they arrive, cut into frames.
#[derive(Debug, Default)]
pub struct Frames {
    buffer: Vec<u8>,
    /// How much of the buffer's front was handed out as frames.
    read: usize,
}

impl Frames {
    /// What was handed out goes here, once a read: a read holds thousands of
    /// small frames, and the rest was moved to the front for each.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.drain(..std::mem::take(&mut self.read));
        self.buffer.extend_from_slice(bytes);
    }

    /// The next whole frame; `None` while the one that is arriving is not
    /// whole. A length over the bound is an error before a byte of the
    /// frame is kept for it: the link is to be closed.
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, WireError> {
        let held = &self.buffer[self.read..];
        if held.len() < 4 {
            return Ok(None);
        }
        let length = u32::from_be_bytes(array(&held[..4])) as usize;
        if length > LINK_FRAME_MAX {
            return Err(WireError::FrameTooLong(length));
        }
        if held.len() < 4 + length {
            return Ok(None);
        }
        let frame = held[4..4 + length].to_vec();
        self.read += 4 + length;
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: Header = Header {
        member: 3,
        epoch_tag: [1, 2, 3, 4, 5, 6, 7, 8],
        key_term: 2,
        key_generation: 5,
        start_id: 0x1122_3344_5566_7788,
        counter: 9,
    };

    /// A sealed datagram's header reads back field for field, with the
    /// header's own bytes beside it: they are what the seal holds.
    #[test]
    fn a_sealed_datagrams_header_reads_back_with_its_own_bytes() {
        let mut datagram = HEADER.encode().to_vec();
        datagram.extend_from_slice(&[0xaa; 24]);
        let Ok(Datagram::Sealed { header, associated, sealed }) = read(&datagram) else { panic!("a sealed datagram") };
        assert_eq!(header, HEADER);
        assert_eq!(associated, HEADER.encode());
        assert_eq!(sealed, [0xaa; 24]);
        assert_eq!(&datagram[..8], b"ESW1\x02\x03\x00\x00");
    }

    /// What is not the swarm's is told apart by its outside alone: another
    /// program's datagram on the group, a cut one, one of a type this
    /// protocol does not have, one that is too long.
    #[test]
    fn a_datagram_that_is_not_the_swarms_is_told_by_its_outside() {
        assert_eq!(read(b"mDNS....rest of it"), Err(WireError::NotOurs));
        assert_eq!(read(b"ESW1"), Err(WireError::Short));
        assert_eq!(read(&HEADER.encode()), Err(WireError::Short), "a header with no room for a tag");
        assert_eq!(read(b"ESW1\x07\x00\x00\x00...."), Err(WireError::Type(7)));
        assert_eq!(read(&vec![0u8; DATAGRAM_MAX + 1]), Err(WireError::Long));
        assert_eq!(read(&beacon_datagram(b"signed bytes")), Ok(Datagram::Beacon(b"signed bytes")));
    }

    /// A read that holds many frames is cut without moving what is left of
    /// it for each: what was handed out goes with the next read.
    #[test]
    fn a_read_of_many_frames_is_moved_once() {
        let mut frames = Frames::default();
        let many: Vec<u8> = (0..5_000u32).flat_map(|n| framed(&n.to_be_bytes())).collect();
        frames.push(&many);
        for n in 0..5_000u32 {
            assert_eq!(frames.next_frame().unwrap().unwrap(), n.to_be_bytes());
            assert_eq!(frames.buffer.len(), many.len(), "nothing is moved for frame {n}");
        }
        assert_eq!(frames.next_frame(), Ok(None));
        frames.push(&framed(b"next")[..6]);
        assert_eq!((frames.buffer.len(), frames.next_frame()), (6, Ok(None)), "what was handed out is gone");
        frames.push(&framed(b"next")[6..]);
        assert_eq!(frames.next_frame(), Ok(Some(b"next".to_vec())));
    }

    /// A link is a stream: a frame arrives in pieces, and several in one
    /// piece. The frames come out whole, in order, wherever the bytes were
    /// cut.
    #[test]
    fn a_links_bytes_are_cut_into_frames_wherever_they_were_split() {
        let mut stream = framed(b"first");
        stream.extend(framed(b""));
        stream.extend(framed(b"third, a little longer"));
        for cut in 0..=stream.len() {
            let mut frames = Frames::default();
            let mut out = Vec::new();
            for piece in [&stream[..cut], &stream[cut..]] {
                frames.push(piece);
                while let Some(frame) = frames.next_frame().unwrap() {
                    out.push(frame);
                }
            }
            assert_eq!(out, [b"first".to_vec(), Vec::new(), b"third, a little longer".to_vec()], "cut at {cut}");
        }
    }

    /// A frame that says it is longer than a link takes is refused when its
    /// length is read, and nothing is kept for it.
    #[test]
    fn a_frame_over_the_bound_is_refused_before_it_is_read() {
        let mut frames = Frames::default();
        frames.push(&u32::try_from(LINK_FRAME_MAX + 1).unwrap().to_be_bytes());
        assert_eq!(frames.next_frame(), Err(WireError::FrameTooLong(LINK_FRAME_MAX + 1)));
        let mut frames = Frames::default();
        frames.push(&u32::try_from(LINK_FRAME_MAX).unwrap().to_be_bytes());
        assert_eq!(frames.next_frame(), Ok(None), "a frame of the bound's own length is waited for");
    }

    #[test]
    fn a_datagram_holds_what_the_manual_says_and_no_context_is_the_start_of_another() {
        assert_eq!(SEALED_PLAIN_MAX, 1144);
        let contexts = [CTX_ENTRY, CTX_PULSE, CTX_BEACON, CTX_ACCEPTANCE, CTX_BUS_KEY, CTX_LEDGER_STREAM, CTX_SEALED_SET];
        for (i, a) in contexts.iter().enumerate() {
            assert!(a.ends_with(b"\0"), "a context ends where the body begins");
            for b in &contexts[i + 1..] {
                assert!(!a.starts_with(b) && !b.starts_with(a), "no context is the start of another");
            }
        }
    }
}
