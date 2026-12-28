//! What the swarm service last said, folded.
//!
//! The service tells the brain a snapshot when its stream comes up and
//! every change after it. This is the fold: where the swarm stands, the
//! machines that were heard, the epoch and its members, the frame, the
//! newest entries of the logs. Nothing here is decided by the brain: the
//! service is the authority on all of it, and a new snapshot replaces what
//! was folded.

use std::collections::VecDeque;

use embra_common::proto::swarm as wire;

use super::{MsgId, Role};

/// The entries of the logs the brain keeps to list and to match answers
/// with: the service's own backlog.
pub(crate) const WIRE_KEPT: usize = 200;

#[derive(Debug, Clone, Default)]
pub(crate) struct View {
    pub seq: u64,
    pub phase: wire::Phase,
    pub this: wire::ThisMachine,
    pub peers: Vec<wire::FoundPeer>,
    pub epoch: Option<wire::EpochInfo>,
    pub members: Vec<wire::MemberRow>,
    pub invitations: Vec<wire::InvitationRow>,
    /// The charter that is proposed, or the epoch's: the bytes its members sign.
    pub charter: Vec<u8>,
    pub frame: wire::Frame,
    pub wire: VecDeque<wire::WireEntry>,
    pub wire_dropped: u64,
    /// What this instance's operator may do now, in the service's words.
    pub can: Vec<String>,
    /// Why what was last formed here ended.
    pub note: String,
}

/// What a change asks of the brain beyond the fold.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Asked {
    /// Two machines are paired: the other one is kept as known.
    Keep(wire::PairedMachine),
    /// A charter is before this instance's soul: it came, or a snapshot
    /// shows it with nothing said of it.
    Judge(wire::CharterBefore),
}

fn upsert<T>(rows: &mut Vec<T>, row: T, same: impl Fn(&T, &T) -> bool) {
    match rows.iter_mut().find(|held| same(held, &row)) {
        Some(held) => *held = row,
        None => rows.push(row),
    }
}

impl View {
    pub(crate) fn of(snapshot: wire::Snapshot) -> Self {
        let phase = snapshot.phase();
        let mut wire: VecDeque<wire::WireEntry> = snapshot.wire.into();
        let over = wire.len().saturating_sub(WIRE_KEPT);
        wire.drain(..over);
        View {
            seq: snapshot.seq,
            phase,
            this: snapshot.this.unwrap_or_default(),
            peers: snapshot.peers,
            epoch: snapshot.epoch,
            members: snapshot.members,
            invitations: snapshot.invitations,
            charter: snapshot.charter,
            frame: snapshot.frame.unwrap_or_default(),
            wire,
            wire_dropped: snapshot.wire_dropped + over as u64,
            can: snapshot.can,
            note: snapshot.note,
        }
    }

    /// One change. A change that is no newer than what is folded is
    /// dropped: the snapshot that came after it holds it.
    pub(crate) fn apply(&mut self, event: wire::WatchEvent) -> Option<Asked> {
        if event.seq <= self.seq {
            return None;
        }
        self.seq = event.seq;
        match event.change? {
            wire::watch_event::Change::Peer(peer) => upsert(&mut self.peers, peer, |held, new| held.id == new.id),
            wire::watch_event::Change::PeerGone(id) => self.peers.retain(|peer| peer.id != id),
            wire::watch_event::Change::Invitation(row) => {
                // A machine called by its address has no id until it answers: its row is the one at that address.
                upsert(&mut self.invitations, row, |held, new| if held.peer.is_empty() || new.peer.is_empty() { held.reach == new.reach } else { held.peer == new.peer });
            }
            wire::watch_event::Change::Member(row) => upsert(&mut self.members, row, |held, new| held.member == new.member),
            wire::watch_event::Change::Epoch(change) => {
                let phase = change.phase();
                // Another epoch, or none: what was of the one before goes.
                if self.epoch.as_ref().map(|held| &held.id) != change.epoch.as_ref().map(|new| &new.id) {
                    self.members.clear();
                    self.wire.clear();
                    self.wire_dropped = 0;
                    self.frame = wire::Frame::default();
                }
                // Nothing is formed and nothing is before this instance: no invitation is left.
                if !matches!(phase, wire::Phase::Forming | wire::Phase::Invited) {
                    self.invitations.clear();
                }
                self.phase = phase;
                self.this = change.this.unwrap_or_default();
                self.epoch = change.epoch;
                self.charter = change.charter;
                self.note = change.note;
            }
            wire::watch_event::Change::Entry(row) => {
                // An entry that is judged again takes its row's place.
                match self.wire.iter_mut().find(|held| held.at == row.at) {
                    Some(held) => *held = row,
                    None => {
                        self.wire.push_back(row);
                        if self.wire.len() > WIRE_KEPT {
                            self.wire.pop_front();
                            self.wire_dropped += 1;
                        }
                    }
                }
            }
            wire::watch_event::Change::Frame(frame) => self.frame = frame,
            wire::watch_event::Change::Can(can) => self.can = can.can,
            wire::watch_event::Change::Paired(machine) => return Some(Asked::Keep(machine)),
            wire::watch_event::Change::Charter(before) => return Some(Asked::Judge(before)),
        }
        None
    }

    /// Whether the service shows something of what this instance's soul
    /// made of the charter before it: a judgment, or why there is none.
    /// `leads`: the charter is this instance's own.
    pub(crate) fn shows_a_judgment(&self, leads: bool) -> bool {
        let shown = |held: &wire::Clearance| held.verdict() != wire::Verdict::Unspecified;
        if leads { self.this.judgment.as_deref().is_some_and(shown) } else { self.invitations.iter().filter_map(|row| row.clearance.as_ref()).any(shown) }
    }

    /// The charter that waits for this instance's answer with nothing shown
    /// of what its soul made of it.
    pub(crate) fn unjudged(&self) -> Option<wire::CharterBefore> {
        if !matches!(self.phase, wire::Phase::Forming | wire::Phase::Invited) || !self.can.iter().any(|can| can == "accept") {
            return None;
        }
        super::charter::before(&self.charter, &self.this.id).filter(|before| !self.shows_a_judgment(before.leads))
    }

    /// The service's word for the standing: its phase, this instance's
    /// role and the epoch's id (empty outside one).
    pub(crate) fn said(&self) -> (wire::Phase, wire::Role, &[u8]) {
        (self.phase, self.this.role(), self.epoch.as_ref().map_or(&[][..], |epoch| epoch.id.as_slice()))
    }

    /// This instance's number in the charter.
    pub(crate) fn me(&self) -> u32 {
        self.this.member
    }

    pub(crate) fn role(&self) -> Role {
        if self.this.role() == wire::Role::Leader { Role::Leader } else { Role::Member }
    }

    /// A member's name; its number when the service named no such member.
    pub(crate) fn name_of(&self, member: u32) -> String {
        self.members.iter().find(|row| row.member == member).map_or_else(|| format!("member {member}"), |row| row.name.clone())
    }

    /// The member of that name who is still in the epoch.
    pub(crate) fn member_named(&self, name: &str) -> Option<u32> {
        self.members.iter().find(|row| row.name == name && row.link() != wire::MemberLink::Out).map(|row| row.member)
    }

    /// The names of the members who are in the epoch.
    pub(crate) fn names(&self) -> Vec<String> {
        self.members.iter().filter(|row| row.link() != wire::MemberLink::Out).map(|row| row.name.clone()).collect()
    }

    /// Whom an entry is for, as it is shown: the names, or `all`.
    pub(crate) fn to_of(&self, to: &[u32]) -> String {
        if to.is_empty() { "all".to_string() } else { to.iter().map(|member| self.name_of(*member)).collect::<Vec<_>>().join(", ") }
    }

    /// The entries of the work that are in effect, oldest first.
    pub(crate) fn work(&self) -> impl DoubleEndedIterator<Item = &wire::WireEntry> {
        self.wire.iter().filter(|entry| entry.work && entry.refused.is_empty())
    }

    /// The entry at `id`, when it is among those kept.
    pub(crate) fn entry(&self, id: MsgId) -> Option<&wire::WireEntry> {
        self.wire.iter().find(|entry| entry.at.as_ref().map(MsgId::of) == Some(id))
    }

    /// The members whose services hold entry `id`, as far as each said it
    /// holds the author's log (`MemberRow.heads`; this instance's own row:
    /// what its service holds). A message written is not one delivered:
    /// this says to whom it was (the swarm tracker's #47). A member that is
    /// out of the epoch is not counted.
    pub(crate) fn held_by(&self, id: MsgId) -> Vec<String> {
        self.members
            .iter()
            .filter(|row| row.link() != wire::MemberLink::Out && row.heads.get(id.author as usize).is_some_and(|head| *head >= id.seq))
            .map(|row| row.name.clone())
            .collect()
    }

    /// Whether this instance's own log answers `id` already: an answer, a
    /// report or a decline of its own that names it and is in effect. The
    /// service hands such work to no start again (`Member::answered`); a
    /// turn can answer another task than its own with `swarm_send`.
    pub(crate) fn answered_here(&self, id: MsgId) -> bool {
        let me = self.me();
        self.work().any(|entry| entry.at.as_ref().is_some_and(|at| at.author == me) && entry.re.as_ref().map(MsgId::of) == Some(id) && embra_swarm::frame::answers(&entry.kind))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn member(number: u32, name: &str, leads: bool, link: wire::MemberLink) -> wire::MemberRow {
        wire::MemberRow { member: number, id: vec![number as u8; 32], name: name.into(), leads, link: link as i32, brain: wire::BrainState::Idle as i32, ..Default::default() }
    }

    pub(crate) fn entry(author: u32, seq: u64, kind: &str, to: &[u32], re: Option<(u32, u64)>, text: &str) -> wire::WireEntry {
        wire::WireEntry {
            at: Some(wire::EntryRef { author, seq }),
            at_ms: 1_800_000_000_000 + seq,
            to: to.to_vec(),
            kind: kind.into(),
            ordinal: 0,
            re: re.map(|(author, seq)| wire::EntryRef { author, seq }),
            bytes: text.len() as u64,
            preview: text.as_bytes().to_vec(),
            refused: String::new(),
            work: true,
            term: 1,
        }
    }

    pub(crate) fn event(seq: u64, change: wire::watch_event::Change) -> wire::WatchEvent {
        wire::WatchEvent { seq, at_ms: 1_800_000_000_000, change: Some(change) }
    }

    /// An epoch of three that runs, as the service says it of `me`:
    /// atlas (0) leads, boreas (1) and cirrus (2) are members.
    pub(crate) fn running(me: u32) -> wire::Snapshot {
        let role = if me == 0 { wire::Role::Leader } else { wire::Role::Member };
        let link = |member: u32| if member == me { wire::MemberLink::Own } else { wire::MemberLink::Up };
        wire::Snapshot {
            seq: 10,
            now_ms: 1_800_000_000_000,
            phase: wire::Phase::Running as i32,
            this: Some(wire::ThisMachine { id: vec![me as u8; 32], name: ["atlas", "boreas", "cirrus"][me as usize].into(), role: role as i32, member: me, ..Default::default() }),
            epoch: Some(wire::EpochInfo {
                id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
                name: "survey".into(),
                goal: "Map the three archives and say where they disagree.".into(),
                leader: 0,
                order: vec![0, 1, 2],
                term: 1,
                bound: 20,
                frame_version: 0,
                ..Default::default()
            }),
            members: vec![member(0, "atlas", true, link(0)), member(1, "boreas", false, link(1)), member(2, "cirrus", false, link(2))],
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use wire::watch_event::Change;

    /// The fold: a snapshot is the state, a change after it moves one part
    /// of it, and a change that is no newer than the state is dropped.
    #[test]
    fn a_snapshot_is_the_state_and_each_change_moves_its_part() {
        let mut view = View::of(running(1));
        assert_eq!((view.seq, view.phase, view.me(), view.role()), (10, wire::Phase::Running, 1, Role::Member));
        assert_eq!(view.said(), (wire::Phase::Running, wire::Role::Member, &[0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10][..]));
        assert_eq!((view.name_of(0), view.name_of(7)), ("atlas".to_string(), "member 7".to_string()));
        assert_eq!((view.member_named("cirrus"), view.member_named("nobody")), (Some(2), None));
        assert_eq!((view.to_of(&[]), view.to_of(&[0, 2])), ("all".to_string(), "atlas, cirrus".to_string()));

        // An entry arrives; one that was sent before the snapshot is dropped.
        assert_eq!(view.apply(event(11, Change::Entry(entry(0, 1, "task", &[1], None, "Read K7.")))), None);
        assert_eq!(view.apply(event(9, Change::Entry(entry(0, 9, "task", &[1], None, "old")))), None);
        assert_eq!(view.wire.len(), 1);
        // The same entry, judged again, takes its row's place.
        let mut refused = entry(0, 1, "task", &[1], None, "Read K7.");
        refused.refused = "it lies past the term's fence".into();
        view.apply(event(12, Change::Entry(refused)));
        assert_eq!((view.wire.len(), view.work().count()), (1, 0), "a refused entry is no work in effect");

        // A member leaves: it is no member to send to, and keeps its name.
        view.apply(event(13, Change::Member(member(2, "cirrus", false, wire::MemberLink::Out))));
        assert_eq!((view.member_named("cirrus"), view.name_of(2), view.names()), (None, "cirrus".to_string(), vec!["atlas".to_string(), "boreas".to_string()]));

        view.apply(event(14, Change::Frame(wire::Frame { version: 1, ..Default::default() })));
        view.apply(event(15, Change::Can(wire::CanList { can: vec!["leave".into(), "promote".into(), "void".into()] })));
        assert_eq!((view.frame.version, view.can.len(), view.seq), (1, 3, 15));
    }

    /// An entry is found by its id among those kept. (What answers a
    /// message is the hub's: `hub::answers_it`, per member asked.)
    #[test]
    fn an_entry_is_found_by_its_id_among_those_kept() {
        let mut view = View::of(running(0));
        view.apply(event(13, Change::Entry(entry(1, 2, "report", &[0], Some((0, 3)), "K7 has two gaps."))));
        assert!(view.entry(MsgId { author: 1, seq: 2 }).is_some() && view.entry(MsgId { author: 1, seq: 9 }).is_none());
    }

    /// The epoch's own things go with the epoch, and an invitation's rows
    /// with what was formed: when the service says the instance is in
    /// another epoch or in none, nothing of the one before is left to be
    /// taken for the new one's.
    #[test]
    fn what_was_of_an_epoch_goes_with_it() {
        let mut view = View::of(running(1));
        view.apply(event(11, Change::Entry(entry(0, 1, "task", &[1], None, "Read K7."))));
        view.apply(event(12, Change::Epoch(wire::EpochChange { phase: wire::Phase::Idle as i32, this: Some(wire::ThisMachine { name: "boreas".into(), ..Default::default() }), epoch: None, charter: Vec::new(), note: "the epoch was put away".into() })));
        assert_eq!((view.phase, view.members.len(), view.wire.len(), view.frame.version), (wire::Phase::Idle, 0, 0, 0));
        assert_eq!((view.epoch.is_none(), view.note.as_str(), view.said()), (true, "the epoch was put away", (wire::Phase::Idle, wire::Role::None, &[][..])));

        // Forming: rows by the machine's id, or by its address until it answered.
        let row = |peer: &[u8], port: u32, standing: wire::InviteStanding| wire::InvitationRow { peer: peer.to_vec(), reach: Some(wire::Endpoint { ip: vec![10, 33, 46, 12], port, scope: 0 }), standing: standing as i32, ..Default::default() };
        view.apply(event(13, Change::Epoch(wire::EpochChange { phase: wire::Phase::Forming as i32, ..Default::default() })));
        view.apply(event(14, Change::Invitation(row(&[], 3347, wire::InviteStanding::Calling))));
        view.apply(event(15, Change::Invitation(row(&[9; 32], 3347, wire::InviteStanding::Pairing))));
        view.apply(event(16, Change::Invitation(row(&[8; 32], 3447, wire::InviteStanding::Calling))));
        assert_eq!(view.invitations.len(), 2, "the row at the address became the machine's own");
        view.apply(event(17, Change::Invitation(row(&[9; 32], 3347, wire::InviteStanding::Paired))));
        assert_eq!(view.invitations.iter().map(|row| row.standing()).collect::<Vec<_>>(), [wire::InviteStanding::Paired, wire::InviteStanding::Calling]);
        // What was formed is ended: the rows go.
        view.apply(event(18, Change::Epoch(wire::EpochChange { phase: wire::Phase::Idle as i32, note: "its operator ended it before it began".into(), ..Default::default() })));
        assert!(view.invitations.is_empty());
    }

    /// Two changes are the brain's to act on and no part of the fold: a
    /// machine that was paired, and a charter before this instance's soul.
    #[test]
    fn a_pairing_and_a_charter_are_handed_to_the_brain() {
        let mut view = View::of(wire::Snapshot { seq: 1, phase: wire::Phase::Invited as i32, ..Default::default() });
        let paired = wire::PairedMachine { id: vec![9; 32], name: "atlas".into(), ca_certificate: vec![1, 2, 3] };
        assert_eq!(view.apply(event(2, Change::Paired(paired.clone()))), Some(Asked::Keep(paired)));
        let before = wire::CharterBefore { charter: vec![4, 5, 6], member: 1, leads: false };
        assert_eq!(view.apply(event(3, Change::Charter(before.clone()))), Some(Asked::Judge(before.clone())));
        assert_eq!(view.apply(event(3, Change::Charter(before))), None, "told once");
        assert_eq!(view.seq, 3);
    }

    /// The brain keeps as many entries as the service does; what is older
    /// is counted.
    #[test]
    fn the_entries_kept_are_bounded_and_the_rest_is_counted() {
        let mut snapshot = running(0);
        snapshot.wire = (1..=250).map(|seq| entry(1, seq, "finding", &[], None, "x")).collect();
        snapshot.wire_dropped = 5;
        let mut view = View::of(snapshot);
        assert_eq!((view.wire.len(), view.wire_dropped, view.wire.front().and_then(|e| e.at.as_ref()).map(|at| at.seq)), (WIRE_KEPT, 55, Some(51)));
        view.apply(event(11, Change::Entry(entry(1, 251, "finding", &[], None, "x"))));
        assert_eq!((view.wire.len(), view.wire_dropped, view.wire.back().and_then(|e| e.at.as_ref()).map(|at| at.seq)), (WIRE_KEPT, 56, Some(251)));
    }
}
