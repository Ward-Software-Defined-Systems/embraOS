//! Asking for a machine by its name under `.local` (mDNS, experimental),
//! for an invitation: the question a card sends, what of an answer is
//! taken, and the place the machine is invited at. No I/O: `sockets.rs`
//! sends the question on every card and gathers what comes back.
//!
//! The question is sent from a port that is not mDNS's, so it is a
//! one-shot question (RFC 6762 5.1): a responder answers it by unicast to
//! that port, with the question's id and the question repeated (6.7). This
//! machine listens on no group for it, and its own mDNS may be off.

use std::net::IpAddr;

use embra_swarm::proto::Endpoint;

use super::wire::{CLASS_IN, Message, Name, Question, Rdata, TYPE_A, TYPE_AAAA};

/// The question for a name's addresses, A and AAAA, under `id`.
pub fn question(name: &Name, id: u16) -> Message {
    let asked = |qtype| Question { name: name.clone(), qtype, class: CLASS_IN, unicast: true };
    Message { id, questions: vec![asked(TYPE_A), asked(TYPE_AAAA)], ..Message::default() }
}

/// The addresses an answer gives for `name`: its IPv4 addresses, and those
/// of its IPv6 ones that are link-local (over IPv6 the links take nothing
/// else). Nothing of a message that is no answer, that answers another
/// question's id or carries an error, and nothing of a record of another
/// name.
pub fn answers(message: &Message, name: &Name, id: u16) -> Vec<IpAddr> {
    if !message.response || message.id != id || message.opcode != 0 || message.rcode != 0 {
        return Vec::new();
    }
    message
        .answers
        .iter()
        .chain(&message.additional)
        .filter(|record| record.name == *name && record.class == CLASS_IN)
        .filter_map(|record| match &record.data {
            Rdata::A(v4) => Some(IpAddr::V4(*v4)),
            Rdata::Aaaa(v6) if v6.is_unicast_link_local() => Some(IpAddr::V6(*v6)),
            _ => None,
        })
        .collect()
}

/// Where a machine is invited, of the addresses heard for its name, each
/// with the card it was heard on: the first IPv4 address heard before any
/// link-local one, and a link-local one with that card, the one it is
/// reached through. `None` when nothing was heard.
pub fn place_of(heard: &[(IpAddr, u32)], port: u16) -> Option<Endpoint> {
    let chosen = heard.iter().find(|(address, _)| address.is_ipv4()).or_else(|| heard.first())?;
    Some(match chosen {
        (IpAddr::V4(v4), _) => Endpoint { ip: v4.octets().to_vec(), scope: 0, port: u32::from(port) },
        (IpAddr::V6(v6), card) => Endpoint { ip: v6.octets().to_vec(), scope: *card, port: u32::from(port) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mdns::responder::{Card, Responder, To};
    use crate::mdns::wire::{self, Record};
    use embra_swarm::time::Time;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    const NONE: [IpAddr; 0] = [];

    fn orrery() -> Name {
        Name::dotted("orrery.local").unwrap()
    }

    fn link_local(last: u16) -> Ipv6Addr {
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5300 + last)
    }

    fn record(name: &Name, data: Rdata) -> Record {
        Record { name: name.clone(), class: CLASS_IN, flush: false, ttl: 10, data }
    }

    fn answer(id: u16, records: Vec<Record>) -> Message {
        Message { id, response: true, authoritative: true, questions: question(&orrery(), id).questions, answers: records, ..Message::default() }
    }

    /// One message asks for both families, for an answer by unicast, and
    /// reads back as it was written.
    #[test]
    fn the_question_asks_for_both_families_by_unicast() {
        let asked = question(&orrery(), 0x5a5a);
        assert_eq!(asked.questions.iter().map(|q| (q.qtype, q.unicast)).collect::<Vec<_>>(), [(TYPE_A, true), (TYPE_AAAA, true)]);
        assert!(!asked.response && asked.answers.is_empty());
        assert_eq!(wire::read(&wire::write(&asked)).unwrap(), asked);
    }

    /// Only an answer to this question for this name is taken: not one with
    /// another id, not a question, not an error, not a record of another
    /// name, and of IPv6 a link-local address alone.
    #[test]
    fn an_answer_for_another_name_or_with_another_id_is_not_taken() {
        let v4 = Ipv4Addr::new(192, 0, 2, 17);
        let whole = answer(7, vec![record(&orrery(), Rdata::A(v4)), record(&orrery(), Rdata::Aaaa(link_local(1)))]);
        assert_eq!(answers(&whole, &orrery(), 7), [IpAddr::V4(v4), IpAddr::V6(link_local(1))]);
        assert_eq!(answers(&whole, &Name::dotted("ORRERY.local").unwrap(), 7).len(), 2, "a name is the same in any case");
        assert_eq!(answers(&whole, &orrery(), 8), NONE, "another id");
        assert_eq!(answers(&whole, &Name::dotted("other.local").unwrap(), 7), NONE, "another name");
        let mut asked = whole.clone();
        asked.response = false;
        assert_eq!(answers(&asked, &orrery(), 7), NONE, "a question");
        let mut failed = whole.clone();
        failed.rcode = 3;
        assert_eq!(answers(&failed, &orrery(), 7), NONE, "an error");
        let mut other_op = whole.clone();
        other_op.opcode = 4;
        assert_eq!(answers(&other_op, &orrery(), 7), NONE);
        let elsewhere = answer(7, vec![record(&Name::dotted("other.local").unwrap(), Rdata::A(v4)), record(&orrery(), Rdata::Aaaa("2001:db8::17".parse().unwrap()))]);
        assert_eq!(answers(&elsewhere, &orrery(), 7), NONE, "another name's address, and an IPv6 address that is not link-local");
        let mut other_class = record(&orrery(), Rdata::A(v4));
        other_class.class = 3;
        assert_eq!(answers(&answer(7, vec![other_class]), &orrery(), 7), NONE);
        let additional = Message { additional: vec![record(&orrery(), Rdata::A(v4))], ..answer(7, Vec::new()) };
        assert_eq!(answers(&additional, &orrery(), 7), [IpAddr::V4(v4)], "an address among the additional records");
    }

    /// An IPv4 address is invited before a link-local one, whatever was
    /// heard first; a link-local one carries the card it was heard on.
    #[test]
    fn an_ipv4_answer_is_taken_before_a_link_local_one() {
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 17));
        let ll = IpAddr::V6(link_local(1));
        assert_eq!(place_of(&[(ll, 3), (v4, 4)], 3347), Some(Endpoint { ip: vec![192, 0, 2, 17], scope: 0, port: 3347 }));
        assert_eq!(place_of(&[(ll, 3)], 3347), Some(Endpoint { ip: link_local(1).octets().to_vec(), scope: 3, port: 3347 }));
        assert_eq!(place_of(&[(IpAddr::V6(link_local(2)), 4), (ll, 3)], 3400), Some(Endpoint { ip: link_local(2).octets().to_vec(), scope: 4, port: 3400 }), "the first heard");
        assert_eq!(place_of(&[], 3347), None);
    }

    /// The responder of another machine answers this question by unicast
    /// to the port it came from, and its answer is taken: its card's IPv4
    /// address and its link-local one.
    #[test]
    fn a_responders_answer_to_the_question_is_taken() {
        let card = Card { index: 3, v4: vec![Ipv4Addr::new(192, 0, 2, 17)], v6: vec![link_local(7)] };
        let mut responder = Responder::new(orrery(), Vec::new(), vec![card], Time(0), 1);
        for at in (0..4_000).step_by(10) {
            responder.tick(Time(at));
        }
        let asker: SocketAddr = "192.0.2.50:40000".parse().unwrap();
        let sends = responder.arrived(Time(4_000), 3, asker, &wire::write(&question(&orrery(), 0x1234)));
        let [send] = sends.as_slice() else { panic!("one answer: {sends:?}") };
        assert_eq!(send.to, To::Unicast(asker));
        let heard = wire::read(&wire::write(&send.message)).unwrap();
        assert_eq!(answers(&heard, &orrery(), 0x1234), [IpAddr::V4(Ipv4Addr::new(192, 0, 2, 17)), IpAddr::V6(link_local(7))]);
    }
}
