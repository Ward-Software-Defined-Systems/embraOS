//! The swarm service's watch stream as the swarm page's feed
//! (embraOS-Epoch-Swarm, experimental): one step, with no I/O, from what
//! the service says (`embra.swarm`'s `Snapshot` and `WatchEvent`) to what
//! a page is sent (`embra_tools_core::swarm`).
//!
//! Almost every text here was written on another machine, some of it by a
//! machine that is no member of anything yet: a name in a beacon, a goal
//! in a charter, the first lines of a message. Each passes
//! [`embra_tools_core::swarm::shown`] or its kin on the way in, cut to the
//! feed's bounds, and an id is hex this module wrote. What the brain alone
//! is told on the same stream (a machine to keep as known, a charter for
//! its soul) is no page's business and becomes no message.

use std::path::Path;

use embra_boot::net::{Card, LinkLocal};
use embra_boot::net_lease::Lease;
use embra_common::proto::swarm as wire;
use embra_tools_core::swarm::{
    BUILD_MAX, Doing, End, Epoch, FrameKind, FrameTerm, FrameView, GOAL_MAX, CHARTER_MAX, HELD_APART_MAX, InviteStanding, Invitation, LedgerLine, LedgerStand, Link, MEANING_MAX, Member, NAME_MAX, PREVIEW_MAX, Peer, PeerStanding, Phase, REASON_MAX, Role, SOUL_LINE_MAX, Snapshot, VERDICT_REASON_MAX,
    SwarmMsg, TERM_MAX, Text, This, VerdictView, VerdictWord, WireRow, kind_number, shown, shown_block, shown_name, tasks_of,
};
use prost::Message as _;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// An epoch's id as the consoles show it and as its session is named:
/// its first twelve hex digits (the brain's `swarm::epoch_id`).
fn epoch_id(id: &[u8]) -> String {
    hex(id).chars().take(12).collect()
}

/// An entry's name on every instance: its author's number and its place
/// in that member's log (the brain's `swarm::MsgId`).
fn entry_id(at: &wire::EntryRef) -> String {
    format!("{}.{}", at.author, at.seq)
}

/// What the page is told of this machine itself: the addresses another
/// machine reaches it at, and its cards, which a link-local address names.
#[derive(Clone, Debug, Default)]
pub struct Here {
    pub leases: Vec<Lease>,
    pub link_locals: Vec<LinkLocal>,
    pub cards: Vec<Card>,
}

impl Here {
    /// The machine's own: its leases, best route first, its ready
    /// link-local addresses and its cards.
    pub fn machine() -> Self {
        Here {
            leases: embra_boot::net_lease::read(),
            link_locals: embra_boot::net::link_locals(Path::new(embra_boot::net::PROC_NET_IF_INET6)),
            cards: embra_boot::net::cards(Path::new(embra_boot::net::SYS_CLASS_NET)),
        }
    }
}

/// Where a machine is reached, as an operator reads it and types it after
/// `/swarm invite`, in the brain's spelling (`swarm::place_shown`): a
/// link-local address with the card of this machine it holds on, by the
/// card's name. Empty for what is no address.
pub fn address(reach: Option<&wire::Endpoint>, cards: &[Card]) -> String {
    match reach.and_then(|reach| Some((embra_boot::swarm::ip_of(&reach.ip)?, reach))) {
        Some((ip, reach)) => embra_boot::swarm::place_shown(ip, reach.scope, reach.port, cards),
        None => String::new(),
    }
}

/// Where another machine reaches this one: each address of its leases,
/// best route first, then its link-local addresses, each without a card (a
/// card names one of the machine that types it), with the port its links
/// listen on when that is not the links' own. Whole addresses only, within
/// a name's room. The address QEMU's user network gives every VM is left
/// out, as the banner leaves it out of its URLs: no other machine reaches a
/// VM at it, and on another VM it is that VM's own.
pub fn this_address(leases: &[Lease], link_locals: &[LinkLocal], link_port: u32) -> String {
    let port = if link_port == 0 { u32::from(embra_boot::swarm::LINK_PORT) } else { link_port };
    let leased = leases.iter().filter(|lease| lease.ip != embra_boot::net_lease::QEMU_USER_IP).filter_map(|lease| lease.ip.parse::<std::net::IpAddr>().ok());
    let local = link_locals.iter().map(|address| std::net::IpAddr::V6(address.address));
    let mut out = String::new();
    for ip in leased.chain(local) {
        let one = embra_boot::swarm::place_shown(ip, 0, port, &[]);
        if out.split(", ").any(|held| held == one) {
            continue;
        }
        let more = if out.is_empty() { one } else { format!("{out}, {one}") };
        if more.chars().count() > NAME_MAX {
            break;
        }
        out = more;
    }
    out
}

fn phase(of: i32) -> Phase {
    match wire::Phase::try_from(of) {
        Ok(wire::Phase::Idle) => Phase::Idle,
        Ok(wire::Phase::Forming) => Phase::Forming,
        Ok(wire::Phase::Invited) => Phase::Invited,
        Ok(wire::Phase::Running) => Phase::Running,
        Ok(wire::Phase::Paused) => Phase::Paused,
        Ok(wire::Phase::Suspended) => Phase::Suspended,
        Ok(wire::Phase::Ended) => Phase::Ended,
        // And a phase of a later release: the page waits.
        Ok(wire::Phase::Starting) | Err(_) => Phase::Starting,
    }
}

fn this(this: Option<wire::ThisMachine>, here: &Here) -> This {
    let this = this.unwrap_or_default();
    This {
        id: hex(&this.id),
        name: shown_name(&this.name),
        address: shown_name(&this_address(&here.leases, &here.link_locals, this.link_port)),
        release: shown_name(&this.release),
        role: match wire::Role::try_from(this.role) {
            Ok(wire::Role::Leader) => Role::Leader,
            Ok(wire::Role::Member) => Role::Member,
            Ok(wire::Role::None) | Err(_) => Role::None,
        },
        n: this.member,
        open: this.open,
        held: this.held,
        lost: epoch_id(&this.lost_epoch),
        judgment: verdict(this.judgment.map(|judgment| *judgment)).map(Box::new),
        forming_since_ms: this.forming_since_ms,
        build: shown(&this.build, BUILD_MAX).text,
        // The service's own sentence: why the epoch it holds is not taken
        // up, and what takes it up or puts it away.
        not_taken_up: shown(&this.not_taken_up, HELD_APART_MAX),
        store_fault: shown(&this.store_fault, REASON_MAX),
    }
}

fn peer(found: wire::FoundPeer, cards: &[Card]) -> Peer {
    Peer {
        id: hex(&found.id),
        name: shown_name(&found.name),
        address: address(found.reach.as_ref(), cards),
        release: shown_name(&found.release),
        // One word, the one that decides what an invitation needs: a
        // machine of another build is named for no epoch here (an epoch's
        // machines all run one build), one in an epoch takes none, a known
        // one needs no code, an open one takes one with a code.
        standing: if found.other_build {
            PeerStanding::OtherBuild
        } else if found.busy {
            PeerStanding::Busy
        } else if found.known {
            PeerStanding::Known
        } else if found.open {
            PeerStanding::Open
        } else {
            PeerStanding::Found
        },
        seen_ms: found.seen_ms,
        build: shown(&found.build, BUILD_MAX).text,
    }
}

/// A soul's judgment as a page shows it. None where none was recorded.
fn verdict(clearance: Option<wire::Clearance>) -> Option<VerdictView> {
    let clearance = clearance?;
    let word = match wire::Verdict::try_from(clearance.verdict) {
        Ok(wire::Verdict::Allow) => VerdictWord::Allow,
        Ok(wire::Verdict::Escalate) => VerdictWord::Escalate,
        Ok(wire::Verdict::Refuse) => VerdictWord::Refuse,
        Ok(wire::Verdict::Unjudged) => VerdictWord::Unjudged,
        Ok(wire::Verdict::NotHad) => VerdictWord::NotHad,
        Ok(wire::Verdict::NotAsked) => VerdictWord::NotAsked,
        Ok(wire::Verdict::Unspecified) | Err(_) => return None,
    };
    Some(VerdictView {
        word,
        reason: shown(&clearance.rationale, VERDICT_REASON_MAX),
        lines: clearance.soul_lines.iter().take(embra_tools_core::swarm::SOUL_LINES_MAX).map(|line| shown(line, SOUL_LINE_MAX)).collect(),
        judge: shown_name(&clearance.judge),
    })
}

fn member(row: wire::MemberRow) -> Member {
    Member {
        n: row.member,
        id: hex(&row.id),
        name: shown_name(&row.name),
        role: if row.leads { Role::Leader } else { Role::Member },
        link: match wire::MemberLink::try_from(row.link) {
            Ok(wire::MemberLink::Own) => Link::Own,
            Ok(wire::MemberLink::Up) => Link::Up,
            Ok(wire::MemberLink::Out) => Link::Out,
            Ok(wire::MemberLink::Lost) | Err(_) => Link::Lost,
        },
        doing: match wire::BrainState::try_from(row.brain) {
            Ok(wire::BrainState::Idle) => Doing::Idle,
            Ok(wire::BrainState::Turn) => Doing::Turn,
            Ok(wire::BrainState::Tool) => Doing::Tool,
            Ok(wire::BrainState::Away) | Err(_) => Doing::Away,
        },
        turns_hour: row.turns_hour,
        seen_ms: row.seen_ms,
        clock_min: row.clock_ahead_min,
        paused: row.paused,
        says_gone: row.says_gone,
        forked: row.forked,
        dates_refused: row.dates_refused,
        verdict: verdict(row.clearance),
    }
}

fn invitation(row: wire::InvitationRow, cards: &[Card]) -> Invitation {
    Invitation {
        peer: hex(&row.peer),
        name: shown_name(&row.name),
        address: address(row.reach.as_ref(), cards),
        code: shown_name(&row.code),
        asks_code: row.asks_code,
        standing: match wire::InviteStanding::try_from(row.standing) {
            Ok(wire::InviteStanding::Pairing) => InviteStanding::Pairing,
            Ok(wire::InviteStanding::Paired) => InviteStanding::Paired,
            Ok(wire::InviteStanding::Proposed) => InviteStanding::Proposed,
            Ok(wire::InviteStanding::Accepted) => InviteStanding::Accepted,
            Ok(wire::InviteStanding::Declined) => InviteStanding::Declined,
            Ok(wire::InviteStanding::Failed) => InviteStanding::Failed,
            Ok(wire::InviteStanding::Calling) | Err(_) => InviteStanding::Calling,
        },
        verdict: verdict(row.clearance),
        why: shown(&row.why, REASON_MAX).text,
    }
}

fn frame(frame: wire::Frame) -> FrameView {
    FrameView {
        version: frame.version,
        terms: frame.terms.iter().map(|term| FrameTerm { name: shown(&term.term, TERM_MAX).text, meaning: shown(&term.meaning, MEANING_MAX).text, by: term.by }).collect(),
        // A kind's number is its look on every page; the service gives
        // every kind of a frame one, from 1.
        kinds: frame
            .kinds
            .iter()
            .filter_map(|kind| {
                Some(FrameKind {
                    n: kind_number(&kind.name, Some(kind.ordinal))?,
                    name: shown(&kind.name, TERM_MAX).text,
                    meaning: shown(&kind.meaning, MEANING_MAX).text,
                    by: kind.by,
                    leader_only: kind.may_send == wire::Sender::Leader as i32,
                    answered: kind.expects_answer,
                    max_bytes: kind.max_bytes,
                })
            })
            .collect(),
    }
}

/// One entry of the logs as a row of the page. None for one without a
/// place, which the service does not send.
fn row(entry: wire::WireEntry) -> Option<WireRow> {
    let at = entry.at?;
    // The service sends the first bytes of a message: where they end
    // inside a character, what is left of it is no text.
    let partial = entry.bytes > entry.preview.len() as u64;
    let lossy = String::from_utf8_lossy(&entry.preview);
    let text = shown_block(if partial { lossy.trim_end_matches('\u{FFFD}') } else { &lossy }, PREVIEW_MAX);
    Some(WireRow {
        id: entry_id(&at),
        re: entry.re.as_ref().map(entry_id).unwrap_or_default(),
        at_ms: entry.at_ms,
        from: at.author,
        to: entry.to,
        n: if entry.work { kind_number(&entry.kind, (entry.ordinal > 0).then_some(entry.ordinal)) } else { None },
        kind: shown(&entry.kind, TERM_MAX).text,
        bytes: entry.bytes,
        text: text.text,
        // A record of the epoch's own is the line its service says it in,
        // cut as a message's text is.
        cut: text.cut || partial,
        refused: shown(&entry.refused, REASON_MAX).text,
        work: entry.work,
    })
}

fn end(outcome: i32) -> End {
    match wire::Outcome::try_from(outcome) {
        Ok(wire::Outcome::Satisfied) => End::Satisfied,
        Ok(wire::Outcome::Broken) => End::Broken,
        Ok(wire::Outcome::Voided) => End::Voided,
        Ok(wire::Outcome::Unspecified) | Err(_) => End::None,
    }
}

/// The epoch's ledger as the page's line says it: where the service keeps
/// one. What it says of a refused close names members, whose names are
/// other machines' words, and the digest is a database's: both are shown
/// as any text from outside.
fn ledger_line(info: &wire::LedgerInfo) -> Option<LedgerLine> {
    let stand = match info.stand() {
        wire::LedgerStand::Unspecified => return None,
        wire::LedgerStand::Open => LedgerStand::Open,
        wire::LedgerStand::Paused => LedgerStand::Paused,
        wire::LedgerStand::Sealed => LedgerStand::Sealed,
        wire::LedgerStand::NotClosed => LedgerStand::NotClosed,
    };
    Some(LedgerLine { stand, closing: info.closing, refused: shown(&info.refused, REASON_MAX), records: info.records, settled: info.settled, digest: shown_name(&info.digest) })
}

/// The epoch of a page: the one this instance is in as the service tells
/// of it, or, while one is formed, the one the charter before this
/// instance proposes.
fn epoch(info: Option<wire::EpochInfo>, charter: Option<&wire::Charter>) -> Option<Epoch> {
    if let Some(info) = info {
        return Some(Epoch {
            id: epoch_id(&info.id),
            name: shown_name(&info.name),
            goal: shown_block(&info.goal, GOAL_MAX),
            leader: info.leader,
            order: info.order,
            term: info.term,
            bound: info.bound,
            started_ms: info.started_ms,
            ended_ms: info.ended_ms,
            end: end(info.end),
            reason: shown(&info.reason, REASON_MAX),
            taken_from: info.taken_back.map(|taken| taken.from),
            reading_log: info.taken_back.is_some_and(|taken| !taken.whole),
            ledger: info.ledger.as_ref().and_then(ledger_line),
        });
    }
    let charter = charter?;
    Some(Epoch {
        id: epoch_id(&charter.epoch_id),
        name: shown_name(&charter.name),
        goal: shown_block(&charter.goal, GOAL_MAX),
        leader: charter.order.first().copied().unwrap_or_default(),
        order: charter.order.clone(),
        bound: charter.turn_bound,
        started_ms: charter.formed_wall_ms,
        ..Epoch::default()
    })
}

/// A charter as an operator reads it before joining: the epoch, its goal,
/// the bound, each member with the machine and the soul it joins as, the
/// order the lead passes in, and the leader's first frame. The record
/// itself is the bytes the members sign; this is a reading of them, each
/// text to its last word: [`CHARTER_MAX`] holds the whole.
fn charter_lines(charter: &wire::Charter) -> String {
    let whole = |text: &str| shown(text, usize::MAX).text;
    let name_of = |member: u32| charter.members.get(member as usize).map_or_else(|| "?".to_string(), |member| shown_name(&member.instance));
    let mut text = format!(
        "Epoch \"{}\" ({})\nGoal: {}\nBound: {} swarm turns an hour for each instance; work past it waits\nMembers:",
        whole(&charter.name),
        epoch_id(&charter.epoch_id),
        whole(&charter.goal),
        charter.turn_bound
    );
    for (number, member) in charter.members.iter().enumerate() {
        let short = |bytes: &[u8]| hex(bytes).chars().take(16).collect::<String>();
        text.push_str(&format!("\n  {number}  {}  machine {}  soul {}", shown_name(&member.instance), short(&member.ca_key_sha256), short(&member.soul_sha256)));
    }
    text.push_str(&format!("\nThe lead passes in this order: {}", charter.order.iter().map(|member| name_of(*member)).collect::<Vec<_>>().join(", ")));
    let frame = charter.frame.clone().unwrap_or_default();
    text.push_str(&format!("\nFrame, version {}:", frame.version));
    if frame.terms.is_empty() && frame.kinds.is_empty() {
        text.push_str(" no shared term and no kind of message beyond the built-in ones.");
    }
    for term in &frame.terms {
        text.push_str(&format!("\n- term {}: {}", whole(&term.term), whole(&term.meaning)));
    }
    for kind in &frame.kinds {
        text.push_str(&format!(
            "\n- kind {} (from {}; {}; at most {} bytes): {}",
            whole(&kind.name),
            if kind.may_send == wire::Sender::Leader as i32 { "the leader" } else { "anyone" },
            if kind.expects_answer { "answered" } else { "not answered" },
            kind.max_bytes,
            whole(&kind.meaning)
        ));
    }
    text
}

/// The charter the service holds for this instance, read: the record for
/// the epoch's facts, and its text for the page. Bytes that are no
/// charter are said to be none.
fn charter(bytes: &[u8]) -> (Option<wire::Charter>, Text) {
    if bytes.is_empty() {
        return (None, Text::default());
    }
    match wire::Charter::decode(bytes) {
        Ok(charter) => {
            let text = shown_block(&charter_lines(&charter), CHARTER_MAX);
            (Some(charter), text)
        }
        Err(_) => (None, shown("The charter before this instance does not read.", CHARTER_MAX)),
    }
}

fn can(words: &[String]) -> Vec<String> {
    words.iter().map(|word| shown_name(word)).collect()
}

/// A snapshot of the service's as the page's. `here` reads what this
/// machine is: where it is reached, and its cards.
pub fn snapshot_msg(snapshot: wire::Snapshot, here: &dyn Fn() -> Here) -> SwarmMsg {
    let (record, text) = charter(&snapshot.charter);
    let rows: Vec<WireRow> = snapshot.wire.into_iter().filter_map(row).collect();
    let here = here();
    let members: Vec<Member> = snapshot.members.into_iter().map(member).collect();
    let frame = frame(snapshot.frame.unwrap_or_default());
    let tasks = tasks_of(&rows, &embra_tools_core::swarm::Roll::of(&members), &frame);
    SwarmMsg::Snapshot(Box::new(Snapshot {
        seq: snapshot.seq,
        now_ms: snapshot.now_ms,
        phase: phase(snapshot.phase),
        this: this(snapshot.this, &here),
        peers: snapshot.peers.into_iter().map(|found| peer(found, &here.cards)).collect(),
        epoch: epoch(snapshot.epoch, record.as_ref()),
        members,
        invitations: snapshot.invitations.into_iter().map(|row| invitation(row, &here.cards)).collect(),
        charter: text,
        note: shown(&snapshot.note, REASON_MAX),
        tasks,
        tasks_dropped: 0,
        frame,
        wire: rows,
        wire_dropped: snapshot.wire_dropped,
        can: can(&snapshot.can),
    }))
}

/// One change as the page's message. None for a change with nothing in
/// it, and for the two the service tells the brain alone.
pub fn event_msg(event: wire::WatchEvent, here: &dyn Fn() -> Here) -> Option<SwarmMsg> {
    use wire::watch_event::Change;
    let (seq, at_ms) = (event.seq, event.at_ms);
    Some(match event.change? {
        Change::Peer(found) => SwarmMsg::Peer { seq, at_ms, peer: peer(found, &here().cards) },
        Change::PeerGone(id) => SwarmMsg::PeerGone { seq, at_ms, id: hex(&id) },
        Change::Invitation(row) => SwarmMsg::Invitation { seq, at_ms, invitation: invitation(row, &here().cards) },
        Change::Member(row) => SwarmMsg::Member { seq, at_ms, member: member(row) },
        Change::Epoch(change) => {
            let (record, text) = charter(&change.charter);
            SwarmMsg::Epoch { seq, at_ms, phase: phase(change.phase), this: Box::new(this(change.this, &here())), epoch: epoch(change.epoch, record.as_ref()), charter: text, note: shown(&change.note, REASON_MAX) }
        }
        Change::Entry(entry) => SwarmMsg::Message { seq, at_ms, row: row(entry)? },
        Change::Frame(new) => SwarmMsg::Frame { seq, at_ms, frame: frame(new) },
        Change::Can(list) => SwarmMsg::Can { seq, at_ms, can: can(&list.can) },
        // The brain's: a machine it keeps as known, and a charter its
        // soul is asked about.
        Change::Paired(_) | Change::Charter(_) => return None,
    })
}

/// One frame of the watch stream as the page's message.
pub fn frame_to_msg(frame: wire::WatchFrame, here: &dyn Fn() -> Here) -> Option<SwarmMsg> {
    match frame.frame? {
        wire::watch_frame::Frame::Snapshot(snapshot) => Some(snapshot_msg(snapshot, here)),
        wire::watch_frame::Frame::Event(event) => event_msg(event, here),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use embra_tools_core::swarm::{Feed, Task, TaskAnswer, TaskState};

    fn at(author: u32, seq: u64) -> Option<wire::EntryRef> {
        Some(wire::EntryRef { author, seq })
    }

    fn v4(ip: [u8; 4], port: u32) -> Option<wire::Endpoint> {
        Some(wire::Endpoint { ip: ip.to_vec(), scope: 0, port })
    }

    fn nowhere() -> Here {
        Here::default()
    }

    pub(crate) fn charter_of(members: &[&str]) -> wire::Charter {
        wire::Charter {
            epoch_id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            name: "atlas".into(),
            goal: "Map the three archives\nand say where they disagree.".into(),
            members: members
                .iter()
                .enumerate()
                .map(|(n, name)| wire::Member { instance: (*name).into(), ca_key_sha256: vec![0xa0 + n as u8; 32], ca_certificate: vec![1, 2, 3], soul_sha256: vec![0x50 + n as u8; 32] })
                .collect(),
            order: (0..members.len() as u32).collect(),
            turn_bound: 12,
            frame: Some(wire::Frame {
                version: 0,
                terms: vec![wire::FrameTerm { term: "K7".into(), meaning: "the cache hypothesis".into(), by: 0 }],
                kinds: vec![wire::KindDecl { name: "challenge".into(), may_send: wire::Sender::Any as i32, expects_answer: true, max_bytes: 4096, meaning: "a finding is disputed".into(), ordinal: 1, by: 0 }],
            }),
            formed_wall_ms: 1_784_505_000_000,
            sealed_as_a_set: true,
            build: "0.36.0-phase2 0a1b2c3d4e".into(),
        }
    }

    fn clearance(verdict: wire::Verdict) -> Option<wire::Clearance> {
        Some(wire::Clearance { verdict: verdict as i32, rationale: "Within what this soul allows.".into(), soul_lines: vec!["I keep my operator's data.".into()], judge: "anthropic claude".into(), judged_wall_ms: 5 })
    }

    /// A running epoch of three, as the service of member 0 tells of it.
    pub(crate) fn running() -> wire::Snapshot {
        let charter = charter_of(&["Embra", "Aspen", "Cerulean"]);
        let member = |n: u32, name: &str, link: wire::MemberLink, brain: wire::BrainState| wire::MemberRow {
            member: n,
            id: vec![0xa0 + n as u8; 32],
            name: name.into(),
            leads: n == 0,
            link: link as i32,
            brain: brain as i32,
            paused: false,
            turns_hour: n,
            seen_ms: 1_784_505_599_000,
            says_gone: false,
            forked: false,
            dates_refused: n == 2,
            clearance: clearance(if n == 2 { wire::Verdict::Unjudged } else { wire::Verdict::Allow }),
            clock_ahead_min: if n == 2 { -3 } else { 0 },
            // The page does not show how far each member holds the logs.
            heads: vec![9, 4, 2],
        };
        wire::Snapshot {
            seq: 41,
            now_ms: 1_784_505_600_000,
            phase: wire::Phase::Running as i32,
            this: Some(wire::ThisMachine {
                id: vec![0xa0; 32],
                name: "Embra".into(),
                role: wire::Role::Leader as i32,
                member: 0,
                open: false,
                held: false,
                promised: 0,
                release: "0.33.0".into(),
                link_port: 3347,
                lost_epoch: Vec::new(),
                judgment: None,
                forming_since_ms: 0,
                build: "0.36.0-phase2 0a1b2c3d4e".into(),
                not_taken_up: String::new(),
                store_fault: String::new(),
            }),
            peers: vec![
                wire::FoundPeer { id: vec![0xd4; 32], name: "Delta".into(), reach: v4([192, 0, 2, 114], 3347), release: "0.33.0".into(), open: true, busy: false, known: false, seen_ms: 1_784_505_599_500, build: "0.36.0-phase2 0a1b2c3d4e".into(), other_build: false, known_as: String::new() },
                wire::FoundPeer { id: vec![0xe5; 32], name: "Echo".into(), reach: v4([192, 0, 2, 115], 3347), release: "0.33.0".into(), open: true, busy: false, known: true, seen_ms: 1_784_505_599_400, build: "0.37.0-phase2 ffffffffff".into(), other_build: true, known_as: String::new() },
            ],
            epoch: Some(wire::EpochInfo {
                id: charter.epoch_id.clone(),
                name: "atlas".into(),
                goal: charter.goal.clone(),
                leader: 0,
                order: vec![0, 1, 2],
                term: 1,
                bound: 12,
                started_ms: 1_784_505_000_000,
                ended_ms: 0,
                end: wire::Outcome::Unspecified as i32,
                reason: String::new(),
                paused: false,
                frame_version: 1,
                left: false,
                taken_back: None,
                ledger: None,
            }),
            members: vec![
                member(0, "Embra", wire::MemberLink::Own, wire::BrainState::Turn),
                member(1, "Aspen", wire::MemberLink::Up, wire::BrainState::Tool),
                member(2, "Cerulean", wire::MemberLink::Lost, wire::BrainState::Away),
            ],
            invitations: Vec::new(),
            charter: charter.encode_to_vec(),
            frame: Some(wire::Frame { version: 1, ..charter.frame.clone().unwrap() }),
            wire: vec![
                wire::WireEntry { at: at(0, 1), at_ms: 1, to: Vec::new(), kind: "ratify".into(), ordinal: 0, re: None, bytes: 42, preview: b"frame version 1: terms K7; kinds challenge".to_vec(), refused: String::new(), work: false, term: 1 },
                wire::WireEntry {
                    at: at(0, 3),
                    at_ms: 1_784_505_100_000,
                    to: vec![1],
                    kind: "task".into(),
                    ordinal: 0,
                    re: None,
                    bytes: 24,
                    preview: b"Compare the two archives".to_vec(),
                    refused: String::new(),
                    work: true,
                    term: 1,
                },
                wire::WireEntry {
                    at: at(1, 4),
                    at_ms: 1_784_505_200_000,
                    to: vec![0],
                    kind: "report".into(),
                    ordinal: 0,
                    re: at(0, 3),
                    bytes: 28,
                    preview: b"They differ in three places.".to_vec(),
                    refused: String::new(),
                    work: true,
                    term: 1,
                },
            ],
            wire_dropped: 7,
            can: vec!["void".into(), "pause".into(), "expel".into()],
            note: String::new(),
        }
    }

    fn snapshot_of(snapshot: wire::Snapshot) -> Snapshot {
        let here = || Here { leases: vec![embra_boot::net_lease::parse("interface=eth0\nip=192.0.2.110\nmask=24\nmetric=100\nsource=dhcp\n").unwrap()], ..Here::default() };
        match snapshot_msg(snapshot, &here) {
            SwarmMsg::Snapshot(snapshot) => *snapshot,
            other => panic!("a snapshot: {other:?}"),
        }
    }

    /// What the service says of a running epoch is what the page is sent:
    /// members by their numbers, ids in hex, the entries by their names,
    /// and the tasks the entries tell of.
    #[test]
    fn a_snapshot_of_the_service_is_the_pages_snapshot() {
        let page = snapshot_of(running());
        assert_eq!((page.seq, page.now_ms, page.phase), (41, 1_784_505_600_000, Phase::Running));
        assert_eq!(
            page.this,
            This {
                id: "a0".repeat(32),
                name: "Embra".into(),
                address: "192.0.2.110".into(),
                release: "0.33.0".into(),
                role: Role::Leader,
                n: 0,
                open: false,
                held: false,
                lost: String::new(),
                judgment: None,
                forming_since_ms: 0,
                build: "0.36.0-phase2 0a1b2c3d4e".into(),
                not_taken_up: Text::default(),
                store_fault: Text::default(),
            }
        );
        // A machine of another build is that before it is anything else:
        // named for no epoch here.
        assert_eq!(
            page.peers,
            [
                Peer { id: "d4".repeat(32), name: "Delta".into(), address: "192.0.2.114".into(), release: "0.33.0".into(), standing: PeerStanding::Open, seen_ms: 1_784_505_599_500, build: "0.36.0-phase2 0a1b2c3d4e".into() },
                Peer { id: "e5".repeat(32), name: "Echo".into(), address: "192.0.2.115".into(), release: "0.33.0".into(), standing: PeerStanding::OtherBuild, seen_ms: 1_784_505_599_400, build: "0.37.0-phase2 ffffffffff".into() },
            ]
        );
        let epoch = page.epoch.as_ref().unwrap();
        assert_eq!((epoch.id.as_str(), epoch.name.as_str(), epoch.leader, epoch.order.as_slice(), epoch.term, epoch.bound), ("3f9a1c2e77b0", "atlas", 0, &[0, 1, 2][..], 1, 12));
        assert_eq!(epoch.goal.text, "Map the three archives\nand say where they disagree.", "a goal keeps its lines");
        assert_eq!((epoch.started_ms, epoch.ended_ms, epoch.end), (1_784_505_000_000, 0, End::None));

        let rows: Vec<_> = page.members.iter().map(|member| (member.n, member.name.as_str(), member.role, member.link, member.doing, member.turns_hour)).collect();
        assert_eq!(rows, [(0, "Embra", Role::Leader, Link::Own, Doing::Turn, 0), (1, "Aspen", Role::Member, Link::Up, Doing::Tool, 1), (2, "Cerulean", Role::Member, Link::Lost, Doing::Away, 2)]);
        assert_eq!(page.members[1].id, "a1".repeat(32));
        assert_eq!(page.members.iter().map(|member| member.clock_min).collect::<Vec<_>>(), [0, 0, -3], "how far each member's clock is, in whole minutes");
        assert_eq!(page.members.iter().map(|member| member.dates_refused).collect::<Vec<_>>(), [false, false, true], "a call refused for a certificate's dates");
        assert_eq!((epoch.taken_from, epoch.reading_log), (None, false));
        // A machine that took its epoch back, and reads its log back; and one whose files are gone.
        let mut taken = running();
        taken.epoch.as_mut().unwrap().taken_back = Some(wire::TakenBack { from: 1, whole: false });
        assert_eq!(snapshot_of(taken).epoch.map(|epoch| (epoch.taken_from, epoch.reading_log)), Some((Some(1), true)));
        let mut lost = running();
        lost.this.as_mut().unwrap().lost_epoch = vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0];
        assert_eq!(snapshot_of(lost).this.lost, "3f9a1c2e77b0");
        // The forming instance's own judgment, and one that could not be had, with its reason.
        let mut own = running();
        own.this.as_mut().unwrap().judgment = Some(Box::new(wire::Clearance { verdict: wire::Verdict::NotHad as i32, rationale: "the provider did not answer".into(), ..Default::default() }));
        let mut forming = running();
        forming.this.as_mut().unwrap().forming_since_ms = 1_784_505_590_000;
        assert_eq!(snapshot_of(forming).this.forming_since_ms, 1_784_505_590_000, "the page is told since when an epoch is being formed here");
        let judgment = snapshot_of(own).this.judgment.unwrap();
        assert_eq!((judgment.word, judgment.reason.text.as_str(), judgment.judge.as_str()), (VerdictWord::NotHad, "the provider did not answer", ""));
        let verdict = page.members[1].verdict.as_ref().unwrap();
        assert_eq!((verdict.word, verdict.reason.text.as_str(), verdict.lines[0].text.as_str(), verdict.judge.as_str()), (VerdictWord::Allow, "Within what this soul allows.", "I keep my operator's data.", "anthropic claude"));
        assert_eq!(page.members[2].verdict.as_ref().unwrap().word, VerdictWord::Unjudged, "a member nobody judged for is shown as that");
        // Each verdict of the wire as the page's word for it.
        let shown = |word: i32| super::verdict(Some(wire::Clearance { verdict: word, ..Default::default() })).map(|verdict| verdict.word);
        for (sent, word) in [
            (wire::Verdict::Allow, VerdictWord::Allow),
            (wire::Verdict::Escalate, VerdictWord::Escalate),
            (wire::Verdict::Refuse, VerdictWord::Refuse),
            (wire::Verdict::Unjudged, VerdictWord::Unjudged),
            (wire::Verdict::NotHad, VerdictWord::NotHad),
            (wire::Verdict::NotAsked, VerdictWord::NotAsked),
        ] {
            assert_eq!(shown(sent as i32), Some(word), "{sent:?}");
        }
        assert_eq!((shown(wire::Verdict::Unspecified as i32), shown(99)), (None, None), "no judgment, and a word of a later build");
        // A record with no judgment in it is shown as none, never as a refusal.
        let mut unsaid = running();
        unsaid.members[1].clearance = Some(wire::Clearance::default());
        unsaid.members[2].clearance = None;
        let unsaid = snapshot_of(unsaid);
        assert_eq!((unsaid.members[1].verdict.clone(), unsaid.members[2].verdict.clone()), (None, None));

        let entries: Vec<_> = page.wire.iter().map(|row| (row.id.as_str(), row.re.as_str(), row.from, row.to.as_slice(), row.kind.as_str(), row.n, row.work, row.text.as_str(), row.cut)).collect();
        assert_eq!(
            entries,
            [
                ("0.1", "", 0, &[][..], "ratify", None, false, "frame version 1: terms K7; kinds challenge", false),
                ("0.3", "", 0, &[1][..], "task", Some(0), true, "Compare the two archives", false),
                ("1.4", "0.3", 1, &[0][..], "report", Some(4), true, "They differ in three places.", false),
            ]
        );
        assert_eq!(page.wire_dropped, 7);
        // A record's line longer than the service's preview is said as cut,
        // as a message's text is.
        let mut long = running();
        long.wire[0].bytes = 4_000;
        assert!(snapshot_of(long).wire[0].cut, "a record's line is cut as a message is");
        assert_eq!(
            page.tasks,
            [Task {
                id: "0.3".into(),
                title: "Compare the two archives".into(),
                to: vec![1],
                state: TaskState::Reported,
                answers: vec![TaskAnswer { member: 1, id: "1.4".into(), state: TaskState::Reported }],
                waiting: Vec::new(),
                at_ms: 1_784_505_100_000
            }]
        );
        // A task given to every member waits for each member of the
        // snapshot but its author.
        let mut every = running();
        every.wire.push(wire::WireEntry {
            at: at(0, 5),
            at_ms: 1_784_505_300_000,
            to: Vec::new(),
            kind: "task".into(),
            ordinal: 0,
            re: None,
            bytes: 18,
            preview: b"Map every archive".to_vec(),
            refused: String::new(),
            work: true,
            term: 1,
        });
        let tasks = snapshot_of(every).tasks;
        assert_eq!((tasks[1].id.as_str(), tasks[1].state, tasks[1].waiting.as_slice()), ("0.5", TaskState::Open, &[1, 2][..]));
        assert_eq!((page.frame.version, page.frame.terms.len(), page.frame.kinds.len()), (1, 1, 1));
        assert_eq!(page.frame.kinds[0], FrameKind { n: 8, name: "challenge".into(), meaning: "a finding is disputed".into(), by: 0, leader_only: false, answered: true, max_bytes: 4096 });
        assert_eq!(page.can, ["void", "pause", "expel"]);
        assert!(page.invitations.is_empty());

        let charter = &page.charter.text;
        for line in [
            "Epoch \"atlas\" (3f9a1c2e77b0)",
            "Goal: Map the three archives and say where they disagree.",
            "Bound: 12 swarm turns an hour for each instance; work past it waits",
            "  1  Aspen  machine a1a1a1a1a1a1a1a1  soul 5151515151515151",
            "The lead passes in this order: Embra, Aspen, Cerulean",
            "- term K7: the cache hypothesis",
            "- kind challenge (from anyone; answered; at most 4096 bytes): a finding is disputed",
        ] {
            assert!(charter.lines().any(|have| have == line), "{line:?} in:\n{charter}");
        }
    }

    /// The epoch's ledger reaches the page as the service's line of the
    /// epoch says it: where it stands, a close under way, the counts and
    /// the seal's digest. Why a close was refused names members, and a
    /// name is another machine's word: it is shown as one, on one line. A
    /// service that keeps no ledger gives the page no line.
    #[test]
    fn the_epochs_ledger_reaches_the_page_as_the_services_line_says_it() {
        let line = |ledger: Option<wire::LedgerInfo>| epoch(Some(wire::EpochInfo { id: vec![0x3f; 16], name: "atlas".into(), ledger, ..Default::default() }), None).unwrap().ledger;
        assert_eq!(line(None), None);
        assert_eq!(line(Some(wire::LedgerInfo::default())), None, "a stand that says nothing is no ledger");
        assert_eq!(
            line(Some(wire::LedgerInfo { stand: wire::LedgerStand::Open as i32, records: 7, settled: 5, ..Default::default() })),
            Some(LedgerLine { stand: LedgerStand::Open, closing: false, refused: shown("", REASON_MAX), records: 7, settled: 5, digest: String::new() })
        );
        let closing = line(Some(wire::LedgerInfo { stand: wire::LedgerStand::Paused as i32, closing: true, ..Default::default() })).unwrap();
        assert_eq!((closing.stand, closing.closing), (LedgerStand::Paused, true));
        let refused = line(Some(wire::LedgerInfo {
            stand: wire::LedgerStand::Paused as i32,
            refused: "The epoch's end was not written: the ledger of Aspen\u{202e}\nx was not gathered in time.".into(),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(refused.refused.text, "The epoch's end was not written: the ledger of Aspen x was not gathered in time.");
        let digest = "2d".repeat(32);
        let sealed = line(Some(wire::LedgerInfo { stand: wire::LedgerStand::Sealed as i32, records: 7, settled: 7, digest: format!("{digest}\n"), ..Default::default() })).unwrap();
        assert_eq!((sealed.stand, sealed.digest.as_str()), (LedgerStand::Sealed, digest.as_str()));
        assert_eq!(line(Some(wire::LedgerInfo { stand: wire::LedgerStand::NotClosed as i32, ..Default::default() })).map(|line| line.stand), Some(LedgerStand::NotClosed));
    }

    /// While an epoch is formed the service tells of no epoch yet: the
    /// page's is the one the charter proposes, so that an invited
    /// operator sees what is asked of the instance.
    #[test]
    fn while_an_epoch_is_formed_the_pages_epoch_is_the_charters() {
        let charter = charter_of(&["Embra", "Aspen"]);
        let mut invited = wire::Snapshot {
            seq: 9,
            phase: wire::Phase::Invited as i32,
            this: Some(wire::ThisMachine { id: vec![0xa1; 32], name: "Aspen".into(), link_port: 3447, open: true, ..Default::default() }),
            invitations: vec![wire::InvitationRow {
                peer: vec![0xa0; 32],
                name: "Embra".into(),
                reach: v4([192, 0, 2, 110], 3347),
                code: "042917".into(),
                asks_code: true,
                standing: wire::InviteStanding::Proposed as i32,
                clearance: clearance(wire::Verdict::Escalate),
                why: String::new(),
            }],
            charter: charter.encode_to_vec(),
            can: vec!["decline".into(), "accept".into(), "code".into()],
            ..Default::default()
        };
        let page = snapshot_of(invited.clone());
        assert_eq!(page.phase, Phase::Invited);
        assert_eq!((page.this.role, page.this.open, page.this.address.as_str()), (Role::None, true, "192.0.2.110:3447"));
        let epoch = page.epoch.as_ref().expect("the charter's epoch");
        assert_eq!((epoch.id.as_str(), epoch.name.as_str(), epoch.leader, epoch.order.as_slice(), epoch.bound, epoch.started_ms, epoch.term), ("3f9a1c2e77b0", "atlas", 0, &[0, 1][..], 12, 1_784_505_000_000, 0));
        assert!(page.members.is_empty(), "nobody is a member before the epoch starts");
        let row = &page.invitations[0];
        assert_eq!((row.peer.as_str(), row.name.as_str(), row.address.as_str(), row.code.as_str(), row.asks_code, row.standing), ("a0".repeat(32).as_str(), "Embra", "192.0.2.110", "042917", true, InviteStanding::Proposed));
        assert_eq!(row.verdict.as_ref().unwrap().word, VerdictWord::Escalate);
        assert!(page.charter.text.starts_with("Epoch \"atlas\""));

        // No charter yet: no epoch. Bytes that are none: said, and no epoch.
        invited.charter = Vec::new();
        let page = snapshot_of(invited.clone());
        assert_eq!((page.epoch, page.charter), (None, Text::default()));
        invited.charter = vec![0xff, 0xff, 0xff];
        let page = snapshot_of(invited);
        assert_eq!((page.epoch, page.charter.text.as_str()), (None, "The charter before this instance does not read."));
    }

    /// Each change of the service's is one message of the page's with the
    /// change's number, and folds into the state a snapshot would give.
    #[test]
    fn each_change_of_the_service_is_one_message_and_the_brains_two_are_none() {
        use wire::watch_event::Change;
        let event = |seq: u64, change: Change| wire::WatchEvent { seq, at_ms: 1_784_505_600_000 + seq, change: Some(change) };
        let mut feed = Feed::default();
        assert!(feed.apply(snapshot_msg(running(), &nowhere)));

        let mut aspen = running().members[1].clone();
        aspen.brain = wire::BrainState::Idle as i32;
        aspen.paused = true;
        let changes = vec![
            event(42, Change::Member(aspen)),
            event(43, Change::Peer(wire::FoundPeer { id: vec![0xe5; 32], name: "Echo".into(), reach: v4([192, 0, 2, 15], 3447), known: true, open: true, ..Default::default() })),
            event(44, Change::PeerGone(vec![0xd4; 32])),
            event(45, Change::Can(wire::CanList { can: vec!["void".into(), "resume".into(), "expel".into()] })),
            event(
                46,
                Change::Entry(wire::WireEntry { at: at(2, 2), at_ms: 9, to: Vec::new(), kind: "challenge".into(), ordinal: 1, re: at(1, 4), bytes: 5, preview: b"Which".to_vec(), refused: String::new(), work: true, term: 1 }),
            ),
            event(47, Change::Frame(wire::Frame { version: 2, terms: Vec::new(), kinds: Vec::new() })),
        ];
        let tags: Vec<String> = changes
            .into_iter()
            .map(|change| {
                let msg = event_msg(change, &nowhere).expect("a message");
                let tag = serde_json::to_value(&msg).unwrap()["t"].as_str().unwrap().to_string();
                assert!(feed.apply(msg), "{tag}");
                tag
            })
            .collect();
        assert_eq!(tags, ["member", "peer", "peer_gone", "can", "message", "frame"]);
        let state = &feed.state;
        assert_eq!((state.seq, state.now_ms), (47, 1_784_505_600_047));
        assert_eq!((state.members[1].doing, state.members[1].paused), (Doing::Idle, true));
        assert_eq!(state.peers.iter().map(|peer| (peer.name.as_str(), peer.address.as_str(), peer.standing)).collect::<Vec<_>>(), [("Echo", "192.0.2.15:3447", PeerStanding::Known)]);
        // A machine's one word is what an invitation to it needs: none is taken in an epoch, a known one needs no code.
        let standing = |busy: bool, known: bool, open: bool| peer(wire::FoundPeer { busy, known, open, ..Default::default() }, &[]).standing;
        assert_eq!(
            [standing(true, true, true), standing(true, false, false), standing(false, true, true), standing(false, true, false), standing(false, false, true), standing(false, false, false)],
            [PeerStanding::Busy, PeerStanding::Busy, PeerStanding::Known, PeerStanding::Known, PeerStanding::Open, PeerStanding::Found]
        );
        assert_eq!(state.can, ["void", "resume", "expel"]);
        let last = state.wire.last().unwrap();
        assert_eq!((last.id.as_str(), last.re.as_str(), last.kind.as_str(), last.n, last.to.as_slice()), ("2.2", "1.4", "challenge", Some(8), &[][..]), "a declared kind has the number its frame gave it");
        assert_eq!(state.frame.version, 2);

        // The epoch pauses, then ends and is dismissed.
        let mut paused = running().epoch.unwrap();
        paused.paused = true;
        let change = wire::EpochChange { phase: wire::Phase::Paused as i32, this: running().this, epoch: Some(paused), charter: running().charter, note: String::new() };
        assert!(feed.apply(event_msg(event(48, Change::Epoch(change)), &nowhere).unwrap()));
        assert_eq!((feed.state.phase, feed.state.members.len(), feed.state.wire.len()), (Phase::Paused, 3, 4));
        let gone = wire::EpochChange { phase: wire::Phase::Idle as i32, this: None, epoch: None, charter: Vec::new(), note: "Its operator voided it.".into() };
        assert!(feed.apply(event_msg(event(49, Change::Epoch(gone)), &nowhere).unwrap()));
        assert_eq!((feed.state.phase, feed.state.epoch.clone(), feed.state.note.text.as_str()), (Phase::Idle, None, "Its operator voided it."));
        assert!(feed.state.members.is_empty() && feed.state.wire.is_empty());

        // What the brain alone is told is no page's message, and neither is a change with nothing in it.
        let paired = Change::Paired(wire::PairedMachine { id: vec![1; 32], name: "Echo".into(), ca_certificate: vec![9; 400] });
        let before = Change::Charter(wire::CharterBefore { charter: running().charter, member: 1, leads: false });
        assert_eq!(event_msg(event(50, paired), &nowhere), None);
        assert_eq!(event_msg(event(51, before), &nowhere), None);
        assert_eq!(event_msg(wire::WatchEvent { seq: 52, at_ms: 1, change: None }, &nowhere), None);
        assert_eq!(frame_to_msg(wire::WatchFrame { frame: None }, &nowhere), None);
        let framed = wire::WatchFrame { frame: Some(wire::watch_frame::Frame::Snapshot(running())) };
        assert!(matches!(frame_to_msg(framed, &nowhere), Some(SwarmMsg::Snapshot(_))));
    }

    /// Whatever another machine put in a name, a goal, a reason or a
    /// message reaches the page as plain text within the feed's bounds:
    /// no control character, nothing that turns the direction of what
    /// follows, and a preview that ends inside a character ends before
    /// it.
    #[test]
    fn text_from_another_machine_reaches_the_page_plain_and_within_its_bounds() {
        let hostile = "As\u{202E}pen\u{1b}[2J\u{0}\u{200B}";
        let mut snapshot = running();
        snapshot.members[1].name = hostile.to_string();
        snapshot.members[1].clearance = Some(wire::Clearance {
            verdict: wire::Verdict::Escalate as i32,
            rationale: format!("{hostile}{}", "r".repeat(VERDICT_REASON_MAX + 100)),
            soul_lines: (0..40).map(|_| format!("{hostile}{}", "l".repeat(900))).collect(),
            judge: "j".repeat(300),
            judged_wall_ms: 1,
        });
        snapshot.peers[0].name = "n".repeat(500);
        snapshot.epoch.as_mut().unwrap().goal = format!("{hostile}\n{}", "g".repeat(5_000));
        snapshot.epoch.as_mut().unwrap().reason = "\u{2066}because\u{2069}".to_string();
        snapshot.note = "\r\nnote\u{FEFF}".to_string();
        snapshot.can = vec!["pa\u{1b}use".into()];
        // A message cut by the service inside its last character.
        let wide = "語".repeat(700);
        let preview = wide.as_bytes()[..2_048].to_vec();
        assert!(std::str::from_utf8(&preview).is_err(), "the cut is inside a character");
        snapshot.wire[1].preview = preview;
        snapshot.wire[1].bytes = wide.len() as u64;
        // And one of wider characters, which the service cut inside a
        // character before the page's own bound: an entry of the epoch's
        // own is given a text for it.
        let faces = format!("a{}", "😀".repeat(600));
        snapshot.wire[0] = wire::WireEntry { at: at(2, 9), kind: "finding".into(), bytes: faces.len() as u64, preview: faces.as_bytes()[..2_048].to_vec(), work: true, ..Default::default() };
        snapshot.wire[2].kind = format!("re\u{202E}port{}", "k".repeat(200));
        snapshot.wire[2].refused = format!("{hostile}{}", "w".repeat(2_000));
        snapshot.wire[2].preview = b"line one\r\nline\ttwo\x1b[2J".to_vec();

        let page = snapshot_of(snapshot);
        let member = &page.members[1];
        assert_eq!(member.name, "Aspen[2J");
        let verdict = member.verdict.as_ref().unwrap();
        assert!(verdict.reason.text.starts_with("Aspen[2Jrrr") && verdict.reason.text.chars().count() == VERDICT_REASON_MAX && verdict.reason.cut);
        assert_eq!(verdict.lines.len(), embra_tools_core::swarm::SOUL_LINES_MAX);
        assert!(verdict.lines.iter().all(|line| line.text.chars().count() == SOUL_LINE_MAX && line.cut));
        assert_eq!(verdict.judge.chars().count(), NAME_MAX);
        assert_eq!(page.peers[0].name.chars().count(), NAME_MAX);
        let epoch = page.epoch.as_ref().unwrap();
        assert!(epoch.goal.text.starts_with("Aspen[2J\nggg") && epoch.goal.text.chars().count() == GOAL_MAX && epoch.goal.cut);
        assert_eq!((epoch.reason.text.as_str(), page.note.text.as_str(), page.can[0].as_str()), ("because", " note", "pause"));

        let cut = &page.wire[1];
        assert_eq!((cut.text.chars().count(), cut.cut, cut.bytes), (PREVIEW_MAX, true, wide.len() as u64));
        assert!(cut.text.chars().all(|c| c == '語'), "no replacement mark where the service's cut fell");
        let short = &page.wire[0];
        assert_eq!((short.text.chars().count(), short.cut, short.bytes), (512, true, faces.len() as u64), "the whole characters of the service's 2048 bytes");
        assert!(short.text.starts_with("a😀") && short.text.ends_with('😀') && !short.text.contains('\u{FFFD}'), "what is left of a character is no text");
        let odd = &page.wire[2];
        assert_eq!(odd.text, "line one\nline two[2J");
        assert_eq!((odd.kind.chars().count(), odd.kind.starts_with("reportkkk")), (TERM_MAX, true));
        assert!(odd.refused.starts_with("Aspen[2Jwww") && odd.refused.chars().count() == REASON_MAX);
        assert_eq!(odd.n, None, "a kind that no frame declares has no number");
        for text in [&page.charter.text, &epoch.goal.text, &verdict.reason.text, &odd.text, &odd.refused, &member.name] {
            assert!(!text.chars().any(|c| (c.is_control() && c != '\n') || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200B}' | '\u{FEFF}')), "{text:?}");
        }
    }

    /// The operator answers for a charter by what the page shows of it: the
    /// largest one the protocol admits stands there to its last word, its
    /// goal, every term and every meaning of its frame. A goal was cut at
    /// the length of the epoch's head, with nothing beside it that said so.
    #[test]
    fn the_largest_charter_reaches_the_page_whole() {
        use embra_swarm::charter::{GOAL_MAX_BYTES, INSTANCE_MAX_BYTES, NAME_MAX_BYTES};
        use embra_swarm::frame::{FRAME_MAX_BYTES, FRAME_MAX_KINDS, FRAME_MAX_TERMS, KIND_NAME_MAX_BYTES, MEANING_MAX_BYTES, TERM_MAX_BYTES};
        let filled = |end: &str, max: usize| format!("{}{end}", "w".repeat(max - end.len()));
        // As many terms and kinds as a frame may have, since each is a line
        // of its own, and their meanings as long as its bytes let them be.
        let frame = |meaning: usize| wire::Frame {
            version: 1,
            terms: (0..FRAME_MAX_TERMS).map(|n| wire::FrameTerm { term: format!("term{n}"), meaning: filled(&format!(" meaning{n}."), meaning), by: 0 }).collect(),
            kinds: (0..FRAME_MAX_KINDS)
                .map(|n| wire::KindDecl { name: format!("k{n:0width$}", width = KIND_NAME_MAX_BYTES - 1), ordinal: n as u32 + 1, max_bytes: 65_536, meaning: filled(&format!(" kind{n}."), meaning), ..Default::default() })
                .collect(),
        };
        let many = frame((20..MEANING_MAX_BYTES).rev().find(|meaning| frame(*meaning).encoded_len() <= FRAME_MAX_BYTES).unwrap());
        // And one whose texts are each at their own bound.
        let long = wire::Frame { terms: vec![wire::FrameTerm { term: filled(" term.", TERM_MAX_BYTES), meaning: filled(" meaning.", MEANING_MAX_BYTES), by: 0 }], ..frame(20) };
        let names: Vec<String> = (0..embra_swarm::MAX_MEMBERS).map(|n| format!("n{n:0width$}", width = INSTANCE_MAX_BYTES - 1)).collect();
        for frame in [many, long] {
            assert_eq!(embra_swarm::frame::check(&frame), Ok(()));
            let mut charter = charter_of(&names.iter().map(String::as_str).collect::<Vec<_>>());
            (charter.name, charter.goal) = (filled(" name.", NAME_MAX_BYTES), filled(" goal.", GOAL_MAX_BYTES));
            charter.frame = Some(frame.clone());
            let mut forming = running();
            (forming.charter, forming.frame) = (charter.encode_to_vec(), Some(frame.clone()));
            let page = snapshot_of(forming.clone());
            let text = &page.charter;
            assert!(!text.cut, "{} characters", text.text.chars().count());
            assert!(text.text.contains(&format!("\nGoal: {}\nBound: ", charter.goal)) && text.text.starts_with(&format!("Epoch \"{}\"", charter.name)));
            for (term, shown) in frame.terms.iter().zip(&page.frame.terms) {
                assert!(text.text.contains(&format!("\n- term {}: {}", term.term, term.meaning)));
                assert_eq!((&shown.name, &shown.meaning), (&term.term, &term.meaning), "and in the epoch's frame");
            }
            for (kind, shown) in frame.kinds.iter().zip(&page.frame.kinds) {
                assert!(text.text.contains(&format!("65536 bytes): {}", kind.meaning)));
                assert_eq!((&shown.name, &shown.meaning), (&kind.name, &kind.meaning));
            }
            // The page holds what it is sent to its own bounds, and cuts none of it there.
            let mut feed = embra_tools_core::swarm::Feed::default();
            feed.apply(SwarmMsg::Snapshot(Box::new(page.clone())));
            assert_eq!((&feed.state.charter, &feed.state.frame), (&page.charter, &page.frame));
        }
    }

    /// A soul's reason reaches the page whole up to the bound it is sealed
    /// within: a judge's paragraph of a thousand bytes is not cut.
    #[test]
    fn a_verdicts_reason_reaches_the_page_whole() {
        let reason = "The charter asks each member for one account of its own work. ".repeat(17);
        assert!(reason.len() > REASON_MAX && reason.len() < VERDICT_REASON_MAX);
        let mut snapshot = running();
        snapshot.members[1].clearance = Some(wire::Clearance { verdict: wire::Verdict::Allow as i32, rationale: reason.clone(), judge: "scripted".into(), judged_wall_ms: 1, ..Default::default() });
        let page = snapshot_of(snapshot);
        let verdict = page.members[1].verdict.as_ref().unwrap();
        assert_eq!((verdict.reason.text.as_str(), verdict.reason.cut, verdict.reason.bytes), (reason.as_str(), false, reason.len() as u64));
    }

    /// An address reads as an operator types it after `/swarm invite`,
    /// in the brain's spelling: the port only where it is not the links'
    /// own, a link-local address with this machine's card by its name.
    #[test]
    fn an_address_is_shown_as_it_is_typed_for_an_invitation() {
        let cards = [Card { name: "eth1".into(), index: 3, mac: String::new(), kind: embra_boot::net::Kind::Wired }];
        assert_eq!(address(v4([192, 0, 2, 112], 3347).as_ref(), &cards), "192.0.2.112");
        assert_eq!(address(v4([192, 0, 2, 15], 3447).as_ref(), &cards), "192.0.2.15:3447");
        let mut v6 = vec![0u8; 16];
        v6[0] = 0xfe;
        v6[1] = 0x80;
        v6[15] = 1;
        assert_eq!(address(Some(&wire::Endpoint { ip: v6.clone(), scope: 3, port: 3347 }), &cards), "fe80::1%eth1");
        assert_eq!(address(Some(&wire::Endpoint { ip: v6.clone(), scope: 3, port: 3347 }), &[]), "fe80::1%3", "a card this machine does not list: its number");
        assert_eq!(address(Some(&wire::Endpoint { ip: v6, scope: 0, port: 3447 }), &cards), "[fe80::1]:3447");
        assert_eq!(address(Some(&wire::Endpoint { ip: vec![1, 2, 3], scope: 0, port: 3347 }), &cards), "");
        assert_eq!(address(None, &cards), "");
    }

    /// A machine heard, and one invited, at a link-local address are shown
    /// with the card of this machine they hold on, by its name.
    #[test]
    fn a_link_local_place_is_shown_with_this_machines_card_by_name() {
        let ll = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5307).octets().to_vec();
        let reach = Some(wire::Endpoint { ip: ll, scope: 3, port: 3347 });
        let mut snapshot = wire::Snapshot { phase: wire::Phase::Forming as i32, ..Default::default() };
        snapshot.peers.push(wire::FoundPeer { id: vec![7; 32], name: "boreas".into(), reach: reach.clone(), ..Default::default() });
        snapshot.invitations.push(wire::InvitationRow { peer: vec![7; 32], name: "boreas".into(), reach, ..Default::default() });
        let here = || Here { cards: vec![Card { name: "eth1".into(), index: 3, mac: String::new(), kind: embra_boot::net::Kind::Wired }], ..Here::default() };
        let SwarmMsg::Snapshot(page) = snapshot_msg(snapshot.clone(), &here) else { panic!("a snapshot") };
        assert_eq!((page.peers[0].address.as_str(), page.invitations[0].address.as_str()), ("fe80::200:5eff:fe00:5307%eth1", "fe80::200:5eff:fe00:5307%eth1"));
        // And each as a change of its own.
        use wire::watch_event::Change;
        let changed = |change: Change| event_msg(wire::WatchEvent { seq: 2, at_ms: 1, change: Some(change) }, &here);
        assert!(matches!(changed(Change::Peer(snapshot.peers[0].clone())), Some(SwarmMsg::Peer { peer, .. }) if peer.address == "fe80::200:5eff:fe00:5307%eth1"));
        assert!(matches!(changed(Change::Invitation(snapshot.invitations[0].clone())), Some(SwarmMsg::Invitation { invitation, .. }) if invitation.address == "fe80::200:5eff:fe00:5307%eth1"));
    }

    /// Where another machine reaches this one: the leases' addresses, best
    /// route first, then the link-local ones, which a machine with a cable
    /// and no lease has alone, without a card; whole and within a name's
    /// room.
    #[test]
    fn this_instances_own_addresses_include_its_link_local_ones_without_a_card() {
        use embra_boot::net_lease::parse;
        let lease = |card: &str, ip: &str| parse(&format!("interface={card}\nip={ip}\nmask=24\nmetric=102\nsource=static\n")).unwrap();
        let link_local = |card: &str, index: u32, last: u16| LinkLocal { card: card.into(), index, address: std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0x200, 0x5eff, 0xfe00, 0x5300 + last) };
        let leases = [lease("eth0", "192.0.2.5"), lease("eth1", "198.51.100.42")];
        assert_eq!(this_address(&leases, &[], 3347), "192.0.2.5, 198.51.100.42");
        assert_eq!(this_address(&leases, &[], 3447), "192.0.2.5:3447, 198.51.100.42:3447");
        assert_eq!(this_address(&leases, &[], 0), "192.0.2.5, 198.51.100.42", "a port not told yet is the links' own");
        assert_eq!(this_address(&[], &[], 3347), "");
        assert_eq!(this_address(&[], &[link_local("eth0", 2, 1)], 3347), "fe80::200:5eff:fe00:5301", "a cable and no lease");
        assert_eq!(this_address(&leases[..1], &[link_local("eth0", 2, 1)], 3447), "192.0.2.5:3447, [fe80::200:5eff:fe00:5301]:3447");
        assert_eq!(this_address(&[], &[link_local("eth0", 2, 1), link_local("eth1", 3, 1)], 3347), "fe80::200:5eff:fe00:5301", "one address on two cards is said once");
        // QEMU's user network gives every VM one address, at which no other
        // machine reaches it: the banner prints no URL for it and mDNS
        // answers nothing on its card. It was listed here, first, and typed
        // after `/swarm invite` on another VM it is that VM's own address
        // (the second look at the swarm, 2026-12-17).
        let qemus = [lease("eth0", embra_boot::net_lease::QEMU_USER_IP), lease("eth1", "192.0.2.5")];
        assert_eq!(this_address(&qemus, &[], 3347), "192.0.2.5");
        assert_eq!(this_address(&qemus[..1], &[link_local("eth1", 3, 1)], 3347), "fe80::200:5eff:fe00:5301");
        assert_eq!(this_address(&qemus[..1], &[], 3347), "", "nothing another machine reaches it at");
        let many: Vec<_> = (0..9).map(|n| lease(&format!("eth{n}"), &format!("203.0.113.10{n}"))).collect();
        let shown = this_address(&many, &[link_local("eth0", 2, 1)], 3347);
        assert!(shown.chars().count() <= NAME_MAX && shown.ends_with("203.0.113.103"), "whole addresses only: {shown}");
    }
}
