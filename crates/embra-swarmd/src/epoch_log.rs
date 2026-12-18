//! What the service's log says while an epoch goes on. The node hands its
//! watchers an event for each change; each is read here, and a line is
//! written for what an operator reading the log needs: the phase and the
//! term, the frame's version, each record of the epoch's own (a claim of
//! the lead, a member out, the end), a member's link as it changes, and an
//! entry that is not in effect, with why. The work's own messages are not
//! said: they are the epoch's, and the page and `swarm_status` show them.

use std::collections::{HashMap, HashSet};

use embra_swarm::proto::watch_event::Change;
use embra_swarm::proto::{EpochInfo, LedgerStand, MemberLink, Outcome, Phase, WatchEvent};

/// How a line is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    Warn,
}

/// How much of a text another machine wrote a line holds.
const TEXT_MAX: usize = 400;
const NAME_MAX: usize = 64;

/// What was said of the epoch so far, so that each change is said once: a
/// member's row is told again on any change of it, the epoch's on any
/// change of this machine, and an entry once for each verdict on it.
#[derive(Debug, Default)]
pub(crate) struct EpochLog {
    epoch: Vec<u8>,
    phase: Option<Phase>,
    term: u64,
    frame: Option<u32>,
    links: HashMap<u32, MemberLink>,
    names: HashMap<u32, String>,
    said: HashSet<(u32, u64, bool)>,
    /// This instance's intelligence drafts the frame of an epoch it forms.
    drafting: bool,
    /// The note of the last forming or invitation that ended without one.
    note: String,
    /// What was said of the epoch's ledger: where it stands, whether this
    /// instance closes it, and why its last close was not written.
    ledger: (Option<LedgerStand>, bool, String),
}

/// Text another machine wrote, as one line of the log holds it: no control
/// character, which could begin a line of its own, and `max` characters at
/// most.
fn plain(text: &str, max: usize) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect::<String>().trim().to_string()
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl EpochLog {
    /// The members' names by number, from the sealed charter: they are
    /// known before the members' rows are told, so the lines of an epoch's
    /// start name its leader.
    pub(crate) fn know(&mut self, names: impl Iterator<Item = (u32, String)>) {
        for (member, name) in names {
            self.names.insert(member, name);
        }
    }

    fn name(&self, member: u32) -> String {
        self.names.get(&member).map(|name| plain(name, NAME_MAX)).filter(|name| !name.is_empty()).unwrap_or_else(|| format!("member {member}"))
    }

    /// The lines `event` gives the log, in the order they are written.
    pub(crate) fn lines(&mut self, event: &WatchEvent) -> Vec<(Level, String)> {
        let mut lines = Vec::new();
        match &event.change {
            Some(Change::Epoch(change)) => {
                let info = change.epoch.as_ref();
                if let Some(info) = info
                    && !info.id.is_empty()
                    && info.id != self.epoch
                {
                    // Another epoch: its entries are numbered anew, and its
                    // term and its frame begin again.
                    self.epoch = info.id.clone();
                    self.said.clear();
                    self.term = 0;
                    self.frame = None;
                    self.ledger = (None, false, String::new());
                }
                // The epoch's ledger, where this service keeps one: where
                // it stands, and what became of the leader's close.
                if let Some(ledger) = info.and_then(|info| info.ledger.as_ref()) {
                    let stand = ledger.stand();
                    if self.ledger.0 != Some(stand) {
                        let was = self.ledger.0.replace(stand);
                        let line = match stand {
                            LedgerStand::Open if was.is_some() => Some("the epoch's ledger takes records again".to_string()),
                            LedgerStand::Paused => Some("the epoch's ledger takes no record while the epoch is paused".to_string()),
                            LedgerStand::Sealed => Some(format!("the epoch's ledger is sealed, at the last record of {}", counted(ledger.heads.len(), "stream", "streams"))),
                            LedgerStand::NotClosed => Some("the epoch's ledger takes no record more and is not closed".to_string()),
                            LedgerStand::Open | LedgerStand::Unspecified => None,
                        };
                        lines.extend(line.map(|line| (Level::Info, line)));
                    }
                    if ledger.closing != self.ledger.1 {
                        self.ledger.1 = ledger.closing;
                        if ledger.closing {
                            lines.push((Level::Info, "this instance closes the epoch's ledger: the end is written once the members' ledgers are gathered".to_string()));
                        }
                    }
                    if ledger.refused != self.ledger.2 {
                        self.ledger.2.clone_from(&ledger.refused);
                        let refused = plain(&ledger.refused, TEXT_MAX);
                        if !refused.is_empty() {
                            lines.push((Level::Warn, refused));
                        }
                    }
                }
                let phase = change.phase();
                if phase == Phase::Idle {
                    // In no epoch: the members were the epoch's.
                    self.links.clear();
                    self.names.clear();
                }
                if self.phase != Some(phase) {
                    let was = self.phase.replace(phase);
                    lines.extend(phase_line(was, phase, info).map(|line| (Level::Info, line)));
                }
                // The brain drafts the frame before the service is handed
                // the epoch: the phase says nothing of it yet.
                let drafting = change.this.as_ref().is_some_and(|this| this.forming_since_ms > 0);
                if drafting != self.drafting {
                    self.drafting = drafting;
                    if drafting {
                        lines.push((Level::Info, "this instance's intelligence drafts the frame of an epoch it forms".to_string()));
                    }
                }
                if change.note != self.note {
                    self.note.clone_from(&change.note);
                    let note = plain(&change.note, TEXT_MAX);
                    if !note.is_empty() {
                        lines.push((Level::Info, format!("a forming or an invitation here ended without an epoch: {note}")));
                    }
                }
                if let Some(info) = info
                    && matches!(phase, Phase::Running | Phase::Paused | Phase::Suspended)
                    && info.term != self.term
                {
                    self.term = info.term;
                    lines.push((Level::Info, format!("term {}: {} leads", info.term, self.name(info.leader))));
                }
            }
            Some(Change::Frame(frame)) => {
                if self.frame != Some(frame.version) {
                    self.frame = Some(frame.version);
                    lines.push((Level::Info, format!("the frame's version {} is in effect: {}, {}", frame.version, counted(frame.terms.len(), "term", "terms"), counted(frame.kinds.len(), "kind", "kinds"))));
                }
            }
            Some(Change::Member(row)) => {
                self.names.insert(row.member, row.name.clone());
                let link = row.link();
                let was = self.links.insert(row.member, link);
                if was != Some(link) {
                    let name = self.name(row.member);
                    let line = match link {
                        MemberLink::Own => None,
                        MemberLink::Up if was == Some(MemberLink::Lost) => Some(format!("{name} is heard again")),
                        MemberLink::Up => Some(format!("{name} is linked")),
                        MemberLink::Lost => Some(format!("{name} is not heard")),
                        MemberLink::Out => Some(format!("{name} is out of the epoch")),
                    };
                    lines.extend(line.map(|line| (Level::Info, line)));
                }
            }
            Some(Change::Entry(entry)) => {
                let Some(at) = entry.at else { return lines };
                let refused = !entry.refused.is_empty();
                if (refused || !entry.work) && self.said.insert((at.author, at.seq, refused)) {
                    let (who, kind) = (self.name(at.author), plain(&entry.kind, NAME_MAX));
                    if refused {
                        lines.push((Level::Warn, format!("entry {}.{} ({kind}) from {who} is not in effect: {}", at.author, at.seq, plain(&entry.refused, TEXT_MAX))));
                    } else {
                        // A record of the epoch's own: its row says what it records.
                        let said = plain(&String::from_utf8_lossy(&entry.preview), TEXT_MAX);
                        lines.push((Level::Info, if said.is_empty() { format!("{who}: {kind}") } else { format!("{who}: {kind}: {said}") }));
                    }
                }
            }
            _ => {}
        }
        lines
    }
}

/// The line a change of phase gives, from `was`.
fn phase_line(was: Option<Phase>, phase: Phase, info: Option<&EpochInfo>) -> Option<String> {
    let named = info.map_or_else(|| "the epoch".to_string(), |info| format!("the epoch {} ({})", plain(&info.name, NAME_MAX), crate::store::hex(&info.id)));
    Some(match phase {
        Phase::Starting => return None,
        Phase::Idle if matches!(was, None | Some(Phase::Starting)) => return None,
        Phase::Idle => "this instance is in no epoch".to_string(),
        Phase::Forming => "this instance forms an epoch".to_string(),
        Phase::Invited => "this instance is invited to an epoch".to_string(),
        Phase::Running if matches!(was, Some(Phase::Paused | Phase::Suspended)) => format!("the work of {named} goes on"),
        Phase::Running => format!("{named} runs"),
        Phase::Paused => format!("the work of {named} is paused by its leader"),
        Phase::Suspended => format!("this instance takes no swarm turn in {named}: its operator holds them"),
        Phase::Ended => {
            let how = match info.map(EpochInfo::end) {
                Some(Outcome::Satisfied) => "satisfied",
                Some(Outcome::Broken) => "broken",
                Some(Outcome::Voided) => "voided",
                _ if info.is_some_and(|info| info.left) => "this instance is no member any more",
                _ => "ended",
            };
            let reason = info.map(|info| plain(&info.reason, TEXT_MAX)).unwrap_or_default();
            if reason.is_empty() { format!("{named} is over: {how}") } else { format!("{named} is over: {how}: {reason}") }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_swarm::proto::{EntryRef, EpochChange, Frame, FrameTerm, KindDecl, MemberRow, ThisMachine, WireEntry};

    fn event(change: Change) -> WatchEvent {
        WatchEvent { seq: 1, at_ms: 1, change: Some(change) }
    }

    fn member(member: u32, name: &str, link: MemberLink) -> Change {
        Change::Member(MemberRow { member, name: name.into(), link: link as i32, ..Default::default() })
    }

    fn epoch(phase: Phase, term: u64, leader: u32) -> Change {
        let info = EpochInfo { id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0], name: "survey".into(), term, leader, ..Default::default() };
        Change::Epoch(EpochChange { phase: phase as i32, epoch: Some(info), ..Default::default() })
    }

    fn entry(author: u32, seq: u64, kind: &str, work: bool, preview: &str, refused: &str) -> Change {
        Change::Entry(WireEntry { at: Some(EntryRef { author, seq }), kind: kind.into(), work, preview: preview.as_bytes().to_vec(), refused: refused.into(), ..Default::default() })
    }

    /// Where the epoch's ledger stands, as the service's log says it: each
    /// change once, the leader's close when it begins, and why a close was
    /// not written, as a warning. A service that keeps no ledger says
    /// nothing of one.
    #[test]
    fn the_ledgers_stand_and_a_close_that_was_refused_are_said_in_the_services_log() {
        use embra_swarm::proto::{LedgerHead, LedgerInfo};
        let mut log = EpochLog::default();
        let with = |ledger: Option<LedgerInfo>| {
            let info = EpochInfo { id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0], name: "survey".into(), term: 1, leader: 0, ledger, ..Default::default() };
            event(Change::Epoch(EpochChange { phase: Phase::Running as i32, epoch: Some(info), ..Default::default() }))
        };
        let stands = |stand: LedgerStand| LedgerInfo { stand: stand as i32, ..LedgerInfo::default() };
        let info = |text: &str| (Level::Info, text.to_string());
        // The epoch's own lines first; an open ledger at the start says nothing.
        let first = log.lines(&with(Some(stands(LedgerStand::Open))));
        assert!(first.iter().all(|(_, line)| !line.contains("ledger")), "{first:?}");
        assert_eq!(log.lines(&with(Some(stands(LedgerStand::Open)))), []);
        assert_eq!(log.lines(&with(Some(stands(LedgerStand::Paused)))), [info("the epoch's ledger takes no record while the epoch is paused")]);
        assert_eq!(log.lines(&with(Some(stands(LedgerStand::Paused)))), [], "said once");
        assert_eq!(log.lines(&with(Some(stands(LedgerStand::Open)))), [info("the epoch's ledger takes records again")]);
        // The leader's close, and its refusal.
        let closing = LedgerInfo { closing: true, ..stands(LedgerStand::Paused) };
        assert_eq!(
            log.lines(&with(Some(closing.clone()))),
            [info("the epoch's ledger takes no record while the epoch is paused"), info("this instance closes the epoch's ledger: the end is written once the members' ledgers are gathered")]
        );
        assert_eq!(log.lines(&with(Some(closing))), []);
        let refused = LedgerInfo { refused: "The epoch's end was not written: the ledger of boreas was not gathered in time.\nThe epoch stays paused.".into(), ..stands(LedgerStand::Paused) };
        assert_eq!(
            log.lines(&with(Some(refused.clone()))),
            [(Level::Warn, "The epoch's end was not written: the ledger of boreas was not gathered in time. The epoch stays paused.".to_string())],
            "a warning, on one line"
        );
        assert_eq!(log.lines(&with(Some(refused))), []);
        // Sealed at the end, or not closed.
        let head = LedgerHead { origin: vec![1; 32], oseq: 3, hash: vec![2; 32] };
        let sealed = LedgerInfo { heads: vec![head.clone(), head.clone(), head], ..stands(LedgerStand::Sealed) };
        assert_eq!(log.lines(&with(Some(sealed))), [info("the epoch's ledger is sealed, at the last record of 3 streams")]);
        assert_eq!(log.lines(&with(Some(stands(LedgerStand::NotClosed)))), [info("the epoch's ledger takes no record more and is not closed")]);
        // Another epoch: what was said of the last one's ledger is not held against it.
        let another = |ledger: LedgerInfo| {
            let info = EpochInfo { id: vec![0x11; 6], name: "census".into(), term: 1, leader: 0, ledger: Some(ledger), ..Default::default() };
            event(Change::Epoch(EpochChange { phase: Phase::Running as i32, epoch: Some(info), ..Default::default() }))
        };
        let next = log.lines(&another(stands(LedgerStand::NotClosed)));
        assert!(next.contains(&info("the epoch's ledger takes no record more and is not closed")), "{next:?}");
        // No ledger kept: nothing.
        let mut none = EpochLog::default();
        assert!(none.lines(&with(None)).iter().all(|(_, line)| !line.contains("ledger")));
        assert_eq!(none.lines(&with(None)), []);
    }

    /// An epoch's life, as its service's log says it: each change once, the
    /// work's messages not at all, an entry that is not in effect as a
    /// warning, and another machine's text on one line.
    #[test]
    fn an_epochs_events_are_said_once_each_in_the_services_log() {
        let mut log = EpochLog::default();
        let mut said = |change: Change| log.lines(&event(change));
        let info = |text: &str| (Level::Info, text.to_string());

        assert_eq!(said(member(0, "atlas", MemberLink::Own)), []);
        assert_eq!(said(member(1, "boreas", MemberLink::Up)), [info("boreas is linked")]);
        assert_eq!(said(member(2, "cirrus", MemberLink::Up)), [info("cirrus is linked")]);
        assert_eq!(said(epoch(Phase::Running, 1, 0)), [info("the epoch survey (3f9a1c2e77b0) runs"), info("term 1: atlas leads")]);
        assert_eq!(said(epoch(Phase::Running, 1, 0)), [], "this machine's row changed, and nothing of the epoch");
        let frame = Frame { version: 0, terms: vec![FrameTerm { term: "K7".into(), ..Default::default() }, FrameTerm { term: "K8".into(), ..Default::default() }], kinds: vec![KindDecl { name: "challenge".into(), ..Default::default() }] };
        assert_eq!(said(Change::Frame(frame.clone())), [info("the frame's version 0 is in effect: 2 terms, 1 kind")]);
        assert_eq!(said(Change::Frame(frame)), []);

        assert_eq!(said(member(1, "boreas", MemberLink::Up)), [], "a row told again with its link as it was");
        assert_eq!(said(member(1, "boreas", MemberLink::Lost)), [info("boreas is not heard")]);
        assert_eq!(said(member(1, "boreas", MemberLink::Up)), [info("boreas is heard again")]);

        assert_eq!(said(entry(0, 3, "task", true, "Read K7.", "")), [], "the work's messages are not said");
        let refused = entry(1, 4, "report", true, "K7 has two gaps.", "its author was not in the epoch's term");
        assert_eq!(said(refused.clone()), [(Level::Warn, "entry 1.4 (report) from boreas is not in effect: its author was not in the epoch's term".to_string())]);
        assert_eq!(said(refused), [], "once for each verdict");

        assert_eq!(said(entry(2, 5, "claim", false, "takes the lead of term 2", "")), [info("cirrus: claim: takes the lead of term 2")]);
        assert_eq!(said(epoch(Phase::Running, 2, 2)), [info("term 2: cirrus leads")]);
        assert_eq!(said(entry(2, 6, "remove", false, "boreas is out of the epoch: it answers nothing", "")), [info("cirrus: remove: boreas is out of the epoch: it answers nothing")]);
        assert_eq!(said(member(1, "boreas", MemberLink::Out)), [info("boreas is out of the epoch")]);

        assert_eq!(said(epoch(Phase::Paused, 2, 2)), [info("the work of the epoch survey (3f9a1c2e77b0) is paused by its leader")]);
        assert_eq!(said(epoch(Phase::Running, 2, 2)), [info("the work of the epoch survey (3f9a1c2e77b0) goes on")]);

        let mut over = EpochInfo { id: vec![0x3f, 0x9a, 0x1c, 0x2e, 0x77, 0xb0], name: "survey".into(), term: 2, leader: 2, reason: "the map is whole\nINFO a line of its own".into(), ..Default::default() };
        over.set_end(Outcome::Satisfied);
        assert_eq!(
            said(Change::Epoch(EpochChange { phase: Phase::Ended as i32, epoch: Some(over), ..Default::default() })),
            [info("the epoch survey (3f9a1c2e77b0) is over: satisfied: the map is whole INFO a line of its own")]
        );
        assert_eq!(said(Change::Epoch(EpochChange { phase: Phase::Idle as i32, ..Default::default() })), [info("this instance is in no epoch")]);

        // A draft is said as it begins, and a forming that ended without an
        // epoch says why.
        let this = |forming_since_ms: u64| Some(ThisMachine { forming_since_ms, ..Default::default() });
        assert_eq!(said(Change::Epoch(EpochChange { phase: Phase::Idle as i32, this: this(1_800_000_000_000), ..Default::default() })), [info("this instance's intelligence drafts the frame of an epoch it forms")]);
        assert_eq!(said(Change::Epoch(EpochChange { phase: Phase::Idle as i32, this: this(1_800_000_000_000), ..Default::default() })), [], "once");
        let stopped = EpochChange { phase: Phase::Idle as i32, this: this(0), note: "the turn that drafts its frame was stopped.".into(), ..Default::default() };
        assert_eq!(said(Change::Epoch(stopped.clone())), [info("a forming or an invitation here ended without an epoch: the turn that drafts its frame was stopped.")]);
        assert_eq!(said(Change::Epoch(stopped)), [], "once");

        // Another epoch numbers its entries anew, and its term and its frame
        // are said though the one before had the same; its members are its
        // own, known by number until their rows come.
        let next = EpochInfo { id: vec![1, 2, 3, 4, 5, 6], name: "second".into(), term: 2, leader: 0, ..Default::default() };
        assert_eq!(said(Change::Epoch(EpochChange { phase: Phase::Running as i32, epoch: Some(next), ..Default::default() })), [info("the epoch second (010203040506) runs"), info("term 2: member 0 leads")]);
        assert_eq!(said(Change::Frame(Frame { version: 0, ..Default::default() })), [info("the frame's version 0 is in effect: 0 terms, 0 kinds")]);
        assert_eq!(said(entry(2, 5, "claim", false, "takes the lead of term 3", "")), [info("member 2: claim: takes the lead of term 3")]);
    }

    /// The members' names from the sealed charter name the leader in the
    /// lines of an epoch's start, before the members' rows are told.
    #[test]
    fn the_charters_names_are_said_before_the_rows_come() {
        let mut log = EpochLog::default();
        log.know([(0, "atlas".to_string()), (1, "boreas".to_string())].into_iter());
        assert_eq!(log.lines(&event(epoch(Phase::Running, 1, 0))), [(Level::Info, "the epoch survey (3f9a1c2e77b0) runs".to_string()), (Level::Info, "term 1: atlas leads".to_string())]);
        assert_eq!(log.lines(&event(entry(1, 2, "claim", false, "takes the lead of term 2", ""))), [(Level::Info, "boreas: claim: takes the lead of term 2".to_string())]);
    }
}
