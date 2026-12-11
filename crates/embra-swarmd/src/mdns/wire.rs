//! mDNS's messages (RFC 6762) are DNS messages (RFC 1035 4): their codec.
//! It reads what any machine on the link sends and writes what the
//! responder and the resolver send. A message that does not read is refused
//! whole; nothing in one is followed past its end, a name's compression
//! pointer is followed only to a byte before itself, and a name that goes
//! round a loop of them grows past what a name may be and is refused.

use std::net::{Ipv4Addr, Ipv6Addr};

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;
pub const TYPE_NSEC: u16 = 47;
pub const TYPE_ANY: u16 = 255;
pub const CLASS_IN: u16 = 1;

/// A question's class's top bit: the asker takes its answer by unicast
/// (RFC 6762 5.4). A record's class's top bit: the record is unique and
/// flushes what a cache holds of its name and type (10.2).
const TOP_BIT: u16 = 0x8000;
const FLAG_RESPONSE: u16 = 0x8000;
const FLAG_AUTHORITATIVE: u16 = 0x0400;

/// The largest message read (RFC 6762 17).
pub const MESSAGE_MAX: usize = 9000;
/// A name's bound on the wire, and a label's (RFC 1035 3.1).
const NAME_MAX: usize = 255;
const LABEL_MAX: usize = 63;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    Long,
    Short,
    /// A pointer that does not point backwards, a label of a kind that is
    /// not DNS's, or a name or label over its bound.
    BadName,
    /// Counts that the message's bytes cannot hold.
    BadCount,
    BadData,
}

/// A name, its labels as they were written. Names compare without regard
/// to case (RFC 1035 2.3.3; RFC 6762 16).
#[derive(Clone, Debug)]
pub struct Name(Vec<String>);

impl PartialEq for Name {
    fn eq(&self, other: &Name) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}

impl Eq for Name {}

impl Name {
    /// A name from its labels; `None` for a label that is empty or over
    /// its bound, or a name over its own.
    pub fn of(labels: &[&str]) -> Option<Name> {
        let name = Name(labels.iter().map(|label| label.to_string()).collect());
        name.fits().then_some(name)
    }

    /// A dotted name (`orrery.local`): every dot ends a label.
    pub fn dotted(text: &str) -> Option<Name> {
        Name::of(&text.trim_end_matches('.').split('.').collect::<Vec<_>>())
    }

    fn fits(&self) -> bool {
        self.0.iter().all(|label| !label.is_empty() && label.len() <= LABEL_MAX) && self.0.iter().map(|label| label.len() + 1).sum::<usize>() < NAME_MAX
    }

    /// The name's text, dotted.
    pub fn text(&self) -> String {
        self.0.join(".")
    }

    /// The labels lower-cased, as names are compared.
    fn folded(&self) -> Vec<String> {
        self.0.iter().map(|label| label.to_ascii_lowercase()).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rdata {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Ptr(Name),
    Srv { priority: u16, weight: u16, port: u16, target: Name },
    /// The strings of a TXT record; none is written as one empty string.
    Txt(Vec<Vec<u8>>),
    /// The name a record says has no record of the types it does not list
    /// (RFC 6762 6.1, with types under 256).
    Nsec { next: Name, types: Vec<u16> },
    Other { rtype: u16, data: Vec<u8> },
}

impl Rdata {
    pub fn rtype(&self) -> u16 {
        match self {
            Rdata::A(_) => TYPE_A,
            Rdata::Aaaa(_) => TYPE_AAAA,
            Rdata::Ptr(_) => TYPE_PTR,
            Rdata::Srv { .. } => TYPE_SRV,
            Rdata::Txt(_) => TYPE_TXT,
            Rdata::Nsec { .. } => TYPE_NSEC,
            Rdata::Other { rtype, .. } => *rtype,
        }
    }

    /// The data as the tiebreak of two probes compares it (RFC 6762 8.2):
    /// uncompressed, names lower-cased.
    pub fn canonical(&self) -> Vec<u8> {
        let mut writer = Writer { out: Vec::new(), names: Vec::new(), compress: false };
        writer.rdata(self);
        writer.out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub name: Name,
    pub class: u16,
    /// A unique record: it flushes what a cache holds of its name and type.
    pub flush: bool,
    pub ttl: u32,
    pub data: Rdata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub name: Name,
    pub qtype: u16,
    pub class: u16,
    /// The asker takes its answer by unicast.
    pub unicast: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub id: u16,
    pub response: bool,
    pub authoritative: bool,
    pub opcode: u8,
    pub rcode: u8,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authority: Vec<Record>,
    pub additional: Vec<Record>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], WireError> {
        let end = self.at.checked_add(n).ok_or(WireError::Short)?;
        let got = self.bytes.get(self.at..end).ok_or(WireError::Short)?;
        self.at = end;
        Ok(got)
    }

    fn u16(&mut self) -> Result<u16, WireError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, WireError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A name at the reader's place, its pointers followed: each must point
    /// at a byte before itself (a pointer at itself, or ahead, would be read
    /// for ever), and a name that goes round a loop of them is refused once
    /// it is longer than a name may be.
    fn name(&mut self) -> Result<Name, WireError> {
        let mut labels = Vec::new();
        let mut length = 0usize;
        let mut at = self.at;
        let mut back = None;
        loop {
            let byte = *self.bytes.get(at).ok_or(WireError::Short)?;
            match byte & 0xC0 {
                0x00 if byte == 0 => {
                    at += 1;
                    break;
                }
                0x00 => {
                    let n = usize::from(byte);
                    let label = self.bytes.get(at + 1..at + 1 + n).ok_or(WireError::Short)?;
                    length += n + 1;
                    if length >= NAME_MAX {
                        return Err(WireError::BadName);
                    }
                    labels.push(std::str::from_utf8(label).map_err(|_| WireError::BadName)?.to_string());
                    at += 1 + n;
                }
                0xC0 => {
                    let low = *self.bytes.get(at + 1).ok_or(WireError::Short)?;
                    let target = usize::from(byte & 0x3F) << 8 | usize::from(low);
                    if target >= at {
                        return Err(WireError::BadName);
                    }
                    back.get_or_insert(at + 2);
                    at = target;
                }
                _ => return Err(WireError::BadName),
            }
        }
        self.at = back.unwrap_or(at);
        Ok(Name(labels))
    }

    fn question(&mut self) -> Result<Question, WireError> {
        let name = self.name()?;
        let qtype = self.u16()?;
        let class = self.u16()?;
        Ok(Question { name, qtype, class: class & !TOP_BIT, unicast: class & TOP_BIT != 0 })
    }

    fn record(&mut self) -> Result<Record, WireError> {
        let name = self.name()?;
        let rtype = self.u16()?;
        let class = self.u16()?;
        let ttl = self.u32()?;
        let length = usize::from(self.u16()?);
        let start = self.at;
        let end = start.checked_add(length).filter(|end| *end <= self.bytes.len()).ok_or(WireError::Short)?;
        let data = match rtype {
            TYPE_A => {
                let b = self.take(4)?;
                Rdata::A(Ipv4Addr::new(b[0], b[1], b[2], b[3]))
            }
            TYPE_AAAA => Rdata::Aaaa(Ipv6Addr::from(<[u8; 16]>::try_from(self.take(16)?).map_err(|_| WireError::BadData)?)),
            TYPE_PTR => Rdata::Ptr(self.name()?),
            TYPE_SRV => {
                let (priority, weight, port) = (self.u16()?, self.u16()?, self.u16()?);
                Rdata::Srv { priority, weight, port, target: self.name()? }
            }
            TYPE_TXT => {
                let mut strings = Vec::new();
                while self.at < end {
                    let n = usize::from(self.take(1)?[0]);
                    strings.push(self.take(n)?.to_vec());
                }
                Rdata::Txt(strings)
            }
            TYPE_NSEC => {
                let next = self.name()?;
                let mut types = Vec::new();
                while self.at < end {
                    let head = self.take(2)?;
                    let (window, n) = (u16::from(head[0]), usize::from(head[1]));
                    if n == 0 || n > 32 {
                        return Err(WireError::BadData);
                    }
                    for (i, byte) in self.take(n)?.iter().enumerate() {
                        for bit in 0..8 {
                            if byte & (0x80 >> bit) != 0 {
                                types.push(window << 8 | (i * 8 + bit) as u16);
                            }
                        }
                    }
                }
                Rdata::Nsec { next, types }
            }
            other => Rdata::Other { rtype: other, data: self.take(length)?.to_vec() },
        };
        // The data is its length's, to the byte: a name in it read past it is refused.
        if self.at != end {
            return Err(WireError::BadData);
        }
        Ok(Record { name, class: class & !TOP_BIT, flush: class & TOP_BIT != 0, ttl, data })
    }
}

/// A message read whole, or refused.
pub fn read(bytes: &[u8]) -> Result<Message, WireError> {
    if bytes.len() > MESSAGE_MAX {
        return Err(WireError::Long);
    }
    let mut reader = Reader { bytes, at: 0 };
    let id = reader.u16()?;
    let flags = reader.u16()?;
    let counts = [reader.u16()?, reader.u16()?, reader.u16()?, reader.u16()?];
    // A question takes five bytes at least, a record eleven: counts the
    // bytes cannot hold are refused before anything is made for them.
    let least = usize::from(counts[0]) * 5 + counts[1..].iter().map(|n| usize::from(*n) * 11).sum::<usize>();
    if least > bytes.len() - 12 {
        return Err(WireError::BadCount);
    }
    let mut message = Message {
        id,
        response: flags & FLAG_RESPONSE != 0,
        authoritative: flags & FLAG_AUTHORITATIVE != 0,
        opcode: ((flags >> 11) & 0x0F) as u8,
        rcode: (flags & 0x0F) as u8,
        ..Message::default()
    };
    for _ in 0..counts[0] {
        message.questions.push(reader.question()?);
    }
    for (count, section) in counts[1..].iter().zip([&mut message.answers, &mut message.authority, &mut message.additional]) {
        for _ in 0..*count {
            section.push(reader.record()?);
        }
    }
    Ok(message)
}

struct Writer {
    out: Vec<u8>,
    /// The suffixes of names written, lower-cased, with where each began.
    names: Vec<(Vec<String>, u16)>,
    compress: bool,
}

impl Writer {
    fn u16(&mut self, value: u16) {
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn name(&mut self, name: &Name, compress: bool) {
        let folded = name.folded();
        for i in 0..folded.len() {
            if compress && self.compress {
                if let Some((_, at)) = self.names.iter().find(|(suffix, _)| suffix[..] == folded[i..]) {
                    self.u16(0xC000 | at);
                    return;
                }
                if self.out.len() < 0x3FFF {
                    self.names.push((folded[i..].to_vec(), self.out.len() as u16));
                }
            }
            let label = if self.compress { name.0[i].as_bytes() } else { folded[i].as_bytes() };
            self.out.push(label.len() as u8);
            self.out.extend_from_slice(label);
        }
        self.out.push(0);
    }

    fn rdata(&mut self, data: &Rdata) {
        match data {
            Rdata::A(ip) => self.out.extend_from_slice(&ip.octets()),
            Rdata::Aaaa(ip) => self.out.extend_from_slice(&ip.octets()),
            Rdata::Ptr(name) => self.name(name, true),
            // A target that is not compressed: what other resolvers read most surely (RFC 2782).
            Rdata::Srv { priority, weight, port, target } => {
                self.u16(*priority);
                self.u16(*weight);
                self.u16(*port);
                self.name(target, false);
            }
            Rdata::Txt(strings) if strings.is_empty() => self.out.push(0),
            Rdata::Txt(strings) => {
                for string in strings {
                    let string = &string[..string.len().min(255)];
                    self.out.push(string.len() as u8);
                    self.out.extend_from_slice(string);
                }
            }
            Rdata::Nsec { next, types } => {
                self.name(next, false);
                let mut bitmap = [0u8; 32];
                let mut last = 0;
                for t in types.iter().filter(|t| **t < 256) {
                    bitmap[usize::from(*t) / 8] |= 0x80 >> (t % 8);
                    last = last.max(usize::from(*t) / 8 + 1);
                }
                if last > 0 {
                    self.out.push(0);
                    self.out.push(last as u8);
                    self.out.extend_from_slice(&bitmap[..last]);
                }
            }
            Rdata::Other { data, .. } => self.out.extend_from_slice(data),
        }
    }

    fn record(&mut self, record: &Record) {
        self.name(&record.name, true);
        self.u16(record.data.rtype());
        self.u16(record.class | if record.flush { TOP_BIT } else { 0 });
        self.out.extend_from_slice(&record.ttl.to_be_bytes());
        let at = self.out.len();
        self.u16(0);
        self.rdata(&record.data);
        let length = (self.out.len() - at - 2) as u16;
        self.out[at..at + 2].copy_from_slice(&length.to_be_bytes());
    }
}

/// A message's bytes, its names compressed.
pub fn write(message: &Message) -> Vec<u8> {
    let mut writer = Writer { out: Vec::with_capacity(512), names: Vec::new(), compress: true };
    writer.u16(message.id);
    let flags = if message.response { FLAG_RESPONSE } else { 0 } | if message.authoritative { FLAG_AUTHORITATIVE } else { 0 } | u16::from(message.opcode & 0x0F) << 11 | u16::from(message.rcode & 0x0F);
    writer.u16(flags);
    for count in [message.questions.len(), message.answers.len(), message.authority.len(), message.additional.len()] {
        writer.u16(count.min(usize::from(u16::MAX)) as u16);
    }
    for question in &message.questions {
        writer.name(&question.name, true);
        writer.u16(question.qtype);
        writer.u16(question.class | if question.unicast { TOP_BIT } else { 0 });
    }
    for record in message.answers.iter().chain(&message.authority).chain(&message.additional) {
        writer.record(record);
    }
    writer.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Name {
        Name::dotted(text).unwrap()
    }

    fn sample() -> Message {
        let host = name("orrery.local");
        let instance = Name::of(&["orrery console", "_https", "_tcp", "local"]).unwrap();
        let record = |name: &Name, flush: bool, ttl: u32, data: Rdata| Record { name: name.clone(), class: CLASS_IN, flush, ttl, data };
        Message {
            id: 0,
            response: true,
            authoritative: true,
            answers: vec![
                record(&name("_https._tcp.local"), false, 4500, Rdata::Ptr(instance.clone())),
                record(&instance, true, 120, Rdata::Srv { priority: 0, weight: 0, port: 3345, target: host.clone() }),
                record(&instance, true, 4500, Rdata::Txt(vec![b"path=/embraOS".to_vec()])),
            ],
            additional: vec![
                record(&host, true, 120, Rdata::A(Ipv4Addr::new(192, 0, 2, 17))),
                record(&host, true, 120, Rdata::Aaaa("fe80::200:5eff:fe00:5317".parse().unwrap())),
                record(&host, true, 120, Rdata::Nsec { next: host.clone(), types: vec![TYPE_A, TYPE_AAAA] }),
            ],
            questions: vec![Question { name: name("_https._tcp.local"), qtype: TYPE_PTR, class: CLASS_IN, unicast: true }],
            ..Message::default()
        }
    }

    /// A message reads back as it was written, every kind of record and a
    /// question with the unicast bit; its names are compressed, a name of
    /// mixed case compares as the same name.
    #[test]
    fn a_message_reads_back_as_it_was_written_with_its_names_compressed() {
        let message = sample();
        let bytes = write(&message);
        assert_eq!(read(&bytes), Ok(message.clone()));
        // The instance's name is in three records and written once: the
        // others point back at it. The host's is in five, and written whole
        // only where a name is never compressed: an SRV's target and an
        // NSEC's next name.
        let times = |label: &[u8]| bytes.windows(label.len()).filter(|window| *window == label).count();
        assert_eq!((times(b"orrery console"), times(b"orrery\x05local")), (1, 2), "names point back at their first writing");
        assert_eq!(name("ORRERY.Local"), name("orrery.local"));
        assert_eq!(Rdata::Ptr(name("A.Local")).canonical(), Rdata::Ptr(name("a.local")).canonical(), "names lower-cased for the tiebreak");
        // An empty TXT record is one empty string (RFC 6763 6.1), and reads back as it.
        let empty = Message { answers: vec![Record { name: name("x.local"), class: CLASS_IN, flush: true, ttl: 1, data: Rdata::Txt(Vec::new()) }], ..Message::default() };
        assert_eq!(read(&write(&empty)).unwrap().answers[0].data, Rdata::Txt(vec![Vec::new()]));
        // Names over their bounds are no names.
        assert!(Name::of(&[&"a".repeat(64)]).is_none() && Name::of(&["a", ""]).is_none());
        assert!(Name::of(&vec!["abcdefghi"; 26]).is_none() && Name::of(&vec!["abcdefghi"; 25]).is_some());
    }

    fn header(qd: u16, an: u16) -> Vec<u8> {
        let mut out = vec![0, 0, 0x84, 0];
        for count in [qd, an, 0, 0] {
            out.extend_from_slice(&count.to_be_bytes());
        }
        out
    }

    /// A name's pointer that points at itself, forwards, or past the
    /// message's end is refused, and so is a name that goes round a loop:
    /// nothing is followed for ever or out of the message. A name over 255
    /// bytes, a label of the kinds DNS does not have, and a record whose
    /// name reads past its data are refused too.
    #[test]
    fn a_name_that_points_at_itself_or_past_the_end_is_refused_and_never_followed() {
        let question = |name: &[u8]| {
            let mut bytes = header(1, 0);
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(&[0, 1, 0, 1]);
            bytes
        };
        assert!(read(&question(&[1, b'a', 0])).is_ok());
        for (bytes, why) in [
            (question(&[0xC0, 12]), "itself"),
            (question(&[0xC0, 13]), "forwards"),
            (question(&[1, b'a', 0xC0, 12]), "back to its own start: a loop"),
            (question(&[0xC0, 0xFF]), "past the end"),
            (question(&[0xC0]), "a pointer cut"),
            (question(&[0x40, 0]), "an extended label"),
            (question(&[0x80, 0]), "a label type that is no DNS's"),
            (question(&[5, b'a']), "a label cut"),
            (question(&[1, 0xFF, 0]), "not UTF-8"),
        ] {
            assert!(read(&bytes).is_err(), "{why}");
        }
        let mut long = Vec::new();
        for _ in 0..26 {
            long.push(9);
            long.extend_from_slice(b"abcdefghi");
        }
        long.push(0);
        assert_eq!(read(&question(&long)), Err(WireError::BadName), "over 255 bytes");
        // A PTR whose name reads past the record's own length.
        let mut bytes = header(0, 1);
        bytes.extend_from_slice(&[1, b'a', 0, 0, 12, 0, 1, 0, 0, 0, 1, 0, 2, 1, b'b', 0]);
        assert_eq!(read(&bytes), Err(WireError::BadData));
        // Counts the bytes cannot hold.
        assert_eq!(read(&header(0xFFFF, 0)), Err(WireError::BadCount));
        assert_eq!(read(&vec![0; MESSAGE_MAX + 1]), Err(WireError::Long));
    }

    /// Every cut of a message, every byte in every place of it, and a
    /// stream of bytes from a seeded generator are read or refused, and
    /// never panic.
    #[test]
    fn a_message_of_every_byte_is_read_or_refused_and_never_panics() {
        let good = write(&sample());
        for end in 0..good.len() {
            let _ = read(&good[..end]);
        }
        for place in 0..good.len() {
            for byte in 0..=255u8 {
                let mut bytes = good.clone();
                bytes[place] = byte;
                let _ = read(&bytes);
            }
        }
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for length in 0..2_000 {
            let bytes: Vec<u8> = (0..length % 600)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let _ = read(&bytes);
        }
    }
}
