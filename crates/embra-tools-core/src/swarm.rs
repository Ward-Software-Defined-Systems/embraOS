//! The swarm page's feed: what the web console sends the page of an epoch,
//! as both of them read it.
//!
//! The web console folds what the swarm service tells it and sends every
//! page a snapshot, then each change ([`SwarmMsg`]). The page folds the
//! same messages into the same state ([`Feed`]), so the two never disagree
//! on what a message means.
//!
//! The feed carries content by design: an epoch's goal and charter, the
//! soul lines a verdict touched, the first lines of a message, the terms
//! and kinds of the frame. Much of it was written by other machines, some
//! of it before they were admitted. Every such text passes [`shown`] or
//! [`shown_block`] where it enters (no control or direction-changing
//! character, cut on a character, with its full length beside it), and
//! the folded state is bounded in entries and in bytes ([`Feed::bound`]).
//! Never in the feed: the console's token, a URL, a key, the text of the
//! conversation.

use serde::{Deserialize, Serialize};

/// The most characters of a name, an address or an id.
pub const NAME_MAX: usize = 64;
pub const GOAL_MAX: usize = 2_000;
pub const CHARTER_MAX: usize = 8_000;
/// A verdict's reason, and the soul lines it names.
pub const REASON_MAX: usize = 600;
pub const SOUL_LINES_MAX: usize = 12;
pub const SOUL_LINE_MAX: usize = 400;
pub const TASK_TITLE_MAX: usize = 200;
pub const TERM_MAX: usize = 64;
pub const MEANING_MAX: usize = 400;
/// How much of a message the wire shows.
pub const PREVIEW_MAX: usize = 600;
pub const PEERS_MAX: usize = 64;
pub const MEMBERS_MAX: usize = 32;
pub const TASKS_MAX: usize = 200;
pub const TERMS_MAX: usize = 256;
pub const KINDS_MAX: usize = 64;
/// The wire's backlog: this many rows, and this many bytes of text.
pub const WIRE_ROWS_MAX: usize = 200;
pub const WIRE_BYTES_MAX: usize = 256 << 10;
/// What an operator may do is a short list of words.
pub const CAN_MAX: usize = 16;

/// A text as it is shown, with the length it had where it came from.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Text {
    pub text: String,
    /// The bytes of the whole text, also when less of it is shown.
    pub bytes: u64,
    pub cut: bool,
}

fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E007F}'
        )
}

fn shown_as(text: &str, max: usize, lines: bool) -> Text {
    let mut out = String::new();
    let mut taken = 0usize;
    let mut cut = false;
    for c in text.chars() {
        // A line's end stays one in a block and is a space on one line; a
        // tab is a space everywhere.
        let c = match c {
            '\n' if lines => '\n',
            '\n' | '\t' => ' ',
            c if unseen(c) => continue,
            c => c,
        };
        if taken == max {
            cut = true;
            break;
        }
        out.push(c);
        taken += 1;
    }
    Text { text: out, bytes: text.len() as u64, cut }
}

/// A text of one line as it is put on a page: no control character, none
/// that changes the direction of what follows or cannot be seen, at most
/// `max` characters. The text is its sender's.
pub fn shown(text: &str, max: usize) -> Text {
    shown_as(text, max, false)
}

/// A text of several lines: as [`shown`], with its line ends kept.
pub fn shown_block(text: &str, max: usize) -> Text {
    shown_as(text, max, true)
}

/// A name, an address, an id: one line of at most [`NAME_MAX`].
pub fn shown_name(text: &str) -> String {
    shown(text, NAME_MAX).text
}

/// Where the swarm stands on this instance.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The swarm is switched off here.
    #[default]
    Off,
    /// On, and in no epoch.
    Idle,
    /// This instance forms an epoch: it invited machines and waits for
    /// their answers.
    Forming,
    /// Another instance invited this one.
    Invited,
    /// The invitation's charter is before this instance's soul.
    Judging,
    Running,
    /// The leader paused the epoch's work.
    Paused,
    /// The epoch runs and this instance takes no swarm turn: its operator
    /// paused it, or its service has no brain.
    Suspended,
    Ended,
}

/// This instance.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct This {
    pub id: String,
    pub name: String,
    pub address: String,
    pub role: Role,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// In no epoch.
    #[default]
    None,
    Leader,
    Member,
}

/// A machine on the network that runs the swarm service.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub address: String,
    pub release: String,
    pub standing: PeerStanding,
    /// When it was last heard, on this machine's clock.
    pub seen_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerStanding {
    /// Heard on the network; nothing more is known of it.
    #[default]
    Found,
    /// Its operator opened it to an invitation.
    Open,
    /// It was paired with this machine before: no code is asked again.
    Known,
    /// It is in an epoch.
    Busy,
}

/// The epoch this instance is in, or is forming.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Epoch {
    pub id: String,
    pub name: String,
    pub goal: Text,
    /// The id of the member that leads, and the order the lead passes in.
    pub leader: String,
    pub order: Vec<String>,
    pub term: u64,
    /// Swarm turns an hour, per instance.
    pub bound: u32,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub end: End,
    /// What the leader or the operator said of the end.
    pub reason: Text,
}

/// How an epoch ended.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum End {
    /// It has not.
    #[default]
    None,
    Satisfied,
    Broken,
    Voided,
}

/// A member of the epoch.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub link: Link,
    pub doing: Doing,
    /// The tool that runs, while one does.
    pub tool: String,
    /// Swarm turns in the hour that runs, and in the epoch.
    pub turns_hour: u32,
    pub turns: u64,
    pub seen_ms: u64,
    /// Its operator paused it.
    pub paused: bool,
    /// It says the leader is gone.
    pub says_gone: bool,
}

/// This instance's link to a member.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// The member is this instance.
    #[default]
    Own,
    Up,
    /// Not heard within the window.
    Lost,
    /// It left, or the leader removed it.
    Out,
}

/// What a member's intelligence does.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Doing {
    /// No brain is attached to its service.
    #[default]
    Away,
    Idle,
    Turn,
    Tool,
}

/// An invitation: one this instance sent while it forms an epoch, or the
/// one it received.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Invitation {
    /// The other machine's id.
    pub peer: String,
    pub name: String,
    /// The six digits both operators compare; empty for a machine that is
    /// known.
    pub code: String,
    pub standing: InviteStanding,
    pub verdict: Option<VerdictView>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InviteStanding {
    /// The two machines are connecting.
    #[default]
    Calling,
    /// The code is shown and waits for both operators.
    Pairing,
    /// The charter is before the invited instance's soul.
    Judging,
    /// The judgment asks for the operator's word.
    Asking,
    Accepted,
    Declined,
    /// The other machine did not answer, or the codes differed.
    Failed,
}

/// A soul's judgment of a charter.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct VerdictView {
    pub word: VerdictWord,
    pub reason: Text,
    /// The lines of the soul the judgment touched.
    pub lines: Vec<Text>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerdictWord {
    Allow,
    Escalate,
    #[default]
    Refuse,
    /// No model judged: the operator accepted at that instance.
    Unjudged,
}

/// A piece of work the leader handed out.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    /// The id of the member it was given to; empty for every member.
    pub owner: String,
    pub state: TaskState,
    pub at_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    #[default]
    Open,
    Reported,
    Declined,
}

/// The frame as it stands: the terms the members share and the kinds of
/// message they added.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameView {
    pub version: u32,
    pub terms: Vec<FrameWord>,
    pub kinds: Vec<FrameWord>,
}

/// A term or a kind of the frame.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameWord {
    /// A kind's number, which gives it its look; a term's place.
    pub n: u32,
    pub name: String,
    pub meaning: String,
    /// The name of the member that proposed it.
    pub by: String,
}

/// One message on the wire.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct WireRow {
    pub seq: u64,
    pub at_ms: u64,
    /// The ids of its author and of the member it names; `to` is empty for
    /// every member.
    pub from: String,
    pub to: String,
    pub kind: String,
    /// The kind's number ([`kind_number`]); `None` for a kind the frame
    /// does not declare.
    pub n: Option<u32>,
    /// The message's whole length.
    pub bytes: u64,
    /// Its first lines.
    pub text: String,
    pub cut: bool,
    /// Why it is not in effect, when it is not.
    pub refused: String,
}

/// The whole state at one moment.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The number of the last change that is in it.
    pub seq: u64,
    /// This machine's clock when it was made: the page says "seen 12 s
    /// ago" by it, and never by the browser's.
    pub now_ms: u64,
    pub phase: Phase,
    pub this: This,
    pub peers: Vec<Peer>,
    pub epoch: Option<Epoch>,
    pub members: Vec<Member>,
    pub invitations: Vec<Invitation>,
    pub charter: Text,
    pub tasks: Vec<Task>,
    /// Tasks that are no longer listed: the list holds the newest.
    pub tasks_dropped: u64,
    pub frame: FrameView,
    pub wire: Vec<WireRow>,
    pub wire_dropped: u64,
    /// What this instance's operator may do now. The page draws its
    /// controls from this and holds no rule of its own.
    pub can: Vec<String>,
}

/// What the web console sends a swarm page.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SwarmMsg {
    /// The swarm service does not answer.
    Offline,
    Snapshot(Box<Snapshot>),
    Peer { seq: u64, at_ms: u64, peer: Peer },
    /// A machine that is heard no longer.
    PeerGone { seq: u64, at_ms: u64, id: String },
    Invitation { seq: u64, at_ms: u64, invitation: Invitation },
    Member { seq: u64, at_ms: u64, member: Member },
    /// The phase changed, or what is known of the epoch.
    Epoch { seq: u64, at_ms: u64, phase: Phase, this: This, epoch: Option<Epoch>, charter: Text },
    /// What a member's intelligence does: the change that comes most
    /// often, without the rest of its row.
    Turn { seq: u64, at_ms: u64, member: String, doing: Doing, tool: String },
    Message { seq: u64, at_ms: u64, row: WireRow },
    Task { seq: u64, at_ms: u64, task: Task },
    Frame { seq: u64, at_ms: u64, frame: FrameView },
    Can { seq: u64, at_ms: u64, can: Vec<String> },
}

impl SwarmMsg {
    /// The number of the change, for one that has a number.
    pub fn seq(&self) -> Option<u64> {
        match self {
            Self::Offline => None,
            Self::Snapshot(snapshot) => Some(snapshot.seq),
            Self::Peer { seq, .. }
            | Self::PeerGone { seq, .. }
            | Self::Invitation { seq, .. }
            | Self::Member { seq, .. }
            | Self::Epoch { seq, .. }
            | Self::Turn { seq, .. }
            | Self::Message { seq, .. }
            | Self::Task { seq, .. }
            | Self::Frame { seq, .. }
            | Self::Can { seq, .. } => Some(*seq),
        }
    }
}

/// The feed, folded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Feed {
    /// Whether the service answers: a snapshot was taken since the last
    /// `offline`.
    pub live: bool,
    pub state: Snapshot,
}

fn hold(text: &mut String, max: usize) {
    if text.chars().count() > max {
        *text = text.chars().take(max).collect();
    }
}

fn hold_text(text: &mut Text, max: usize) {
    if text.text.chars().count() > max {
        text.text = text.text.chars().take(max).collect();
        text.cut = true;
    }
}

fn upsert<T>(list: &mut Vec<T>, item: T, same: impl Fn(&T, &T) -> bool) {
    match list.iter_mut().find(|held| same(held, &item)) {
        Some(held) => *held = item,
        None => list.push(item),
    }
}

impl Feed {
    /// Takes one message. Returns whether the state changed: a change
    /// that is no newer than the state is dropped, since a snapshot that
    /// was sent after it holds it already.
    pub fn apply(&mut self, msg: SwarmMsg) -> bool {
        let at = match &msg {
            SwarmMsg::Offline => {
                let changed = self.live;
                self.live = false;
                return changed;
            }
            SwarmMsg::Snapshot(_) => None,
            SwarmMsg::Peer { at_ms, .. }
            | SwarmMsg::PeerGone { at_ms, .. }
            | SwarmMsg::Invitation { at_ms, .. }
            | SwarmMsg::Member { at_ms, .. }
            | SwarmMsg::Epoch { at_ms, .. }
            | SwarmMsg::Turn { at_ms, .. }
            | SwarmMsg::Message { at_ms, .. }
            | SwarmMsg::Task { at_ms, .. }
            | SwarmMsg::Frame { at_ms, .. }
            | SwarmMsg::Can { at_ms, .. } => Some(*at_ms),
        };
        if let (Some(seq), Some(_)) = (msg.seq(), at)
            && (!self.live || seq <= self.state.seq)
        {
            return false;
        }
        let state = &mut self.state;
        match msg {
            SwarmMsg::Offline => {}
            SwarmMsg::Snapshot(snapshot) => {
                self.live = true;
                *state = *snapshot;
            }
            SwarmMsg::Peer { seq, peer, .. } => {
                state.seq = seq;
                upsert(&mut state.peers, peer, |held, new| held.id == new.id);
            }
            SwarmMsg::PeerGone { seq, id, .. } => {
                state.seq = seq;
                state.peers.retain(|peer| peer.id != id);
            }
            SwarmMsg::Invitation { seq, invitation, .. } => {
                state.seq = seq;
                upsert(&mut state.invitations, invitation, |held, new| held.peer == new.peer);
            }
            SwarmMsg::Member { seq, member, .. } => {
                state.seq = seq;
                upsert(&mut state.members, member, |held, new| held.id == new.id);
            }
            SwarmMsg::Epoch { seq, phase, this, epoch, charter, .. } => {
                state.seq = seq;
                // Another epoch, or none: what was of the one before goes.
                let other = state.epoch.as_ref().map(|held| &held.id) != epoch.as_ref().map(|new| &new.id);
                if other {
                    state.members.clear();
                    state.tasks.clear();
                    state.tasks_dropped = 0;
                    state.wire.clear();
                    state.wire_dropped = 0;
                    state.frame = FrameView::default();
                    if epoch.is_some() {
                        state.invitations.clear();
                    }
                }
                state.phase = phase;
                state.this = this;
                state.epoch = epoch;
                state.charter = charter;
            }
            SwarmMsg::Turn { seq, member, doing, tool, .. } => {
                state.seq = seq;
                if let Some(held) = state.members.iter_mut().find(|held| held.id == member) {
                    held.doing = doing;
                    held.tool = tool;
                }
            }
            SwarmMsg::Message { seq, row, .. } => {
                state.seq = seq;
                state.wire.push(row);
            }
            SwarmMsg::Task { seq, task, .. } => {
                state.seq = seq;
                upsert(&mut state.tasks, task, |held, new| held.id == new.id);
            }
            SwarmMsg::Frame { seq, frame, .. } => {
                state.seq = seq;
                state.frame = frame;
            }
            SwarmMsg::Can { seq, can, .. } => {
                state.seq = seq;
                state.can = can;
            }
        }
        if let Some(at) = at {
            state.now_ms = state.now_ms.max(at);
        }
        self.bound();
        true
    }

    /// Holds the state to its bounds, whatever it was handed: each list
    /// to its entries (the oldest go first, and the wire and the tasks
    /// count what went), each text to its characters, the wire to its
    /// bytes.
    pub fn bound(&mut self) {
        let state = &mut self.state;
        for name in [&mut state.this.id, &mut state.this.name, &mut state.this.address] {
            hold(name, NAME_MAX);
        }
        if state.peers.len() > PEERS_MAX {
            // The machines heard longest ago go.
            state.peers.sort_by_key(|peer| std::cmp::Reverse(peer.seen_ms));
            state.peers.truncate(PEERS_MAX);
        }
        for peer in &mut state.peers {
            for name in [&mut peer.id, &mut peer.name, &mut peer.address, &mut peer.release] {
                hold(name, NAME_MAX);
            }
        }
        if let Some(epoch) = &mut state.epoch {
            for name in [&mut epoch.id, &mut epoch.name, &mut epoch.leader] {
                hold(name, NAME_MAX);
            }
            epoch.order.truncate(MEMBERS_MAX);
            for id in &mut epoch.order {
                hold(id, NAME_MAX);
            }
            hold_text(&mut epoch.goal, GOAL_MAX);
            hold_text(&mut epoch.reason, REASON_MAX);
        }
        state.members.truncate(MEMBERS_MAX);
        for member in &mut state.members {
            for name in [&mut member.id, &mut member.name, &mut member.tool] {
                hold(name, NAME_MAX);
            }
        }
        state.invitations.truncate(MEMBERS_MAX);
        for invitation in &mut state.invitations {
            for name in [&mut invitation.peer, &mut invitation.name, &mut invitation.code] {
                hold(name, NAME_MAX);
            }
            if let Some(verdict) = &mut invitation.verdict {
                hold_text(&mut verdict.reason, REASON_MAX);
                verdict.lines.truncate(SOUL_LINES_MAX);
                for line in &mut verdict.lines {
                    hold_text(line, SOUL_LINE_MAX);
                }
            }
        }
        hold_text(&mut state.charter, CHARTER_MAX);
        if state.tasks.len() > TASKS_MAX {
            let over = state.tasks.len() - TASKS_MAX;
            state.tasks.drain(..over);
            state.tasks_dropped += over as u64;
        }
        for task in &mut state.tasks {
            for name in [&mut task.id, &mut task.owner] {
                hold(name, NAME_MAX);
            }
            hold(&mut task.title, TASK_TITLE_MAX);
        }
        state.frame.terms.truncate(TERMS_MAX);
        state.frame.kinds.truncate(KINDS_MAX);
        for word in state.frame.terms.iter_mut().chain(&mut state.frame.kinds) {
            hold(&mut word.name, TERM_MAX);
            hold(&mut word.meaning, MEANING_MAX);
            hold(&mut word.by, NAME_MAX);
        }
        for row in &mut state.wire {
            for name in [&mut row.from, &mut row.to, &mut row.kind] {
                hold(name, NAME_MAX);
            }
            if row.text.chars().count() > PREVIEW_MAX {
                row.text = row.text.chars().take(PREVIEW_MAX).collect();
                row.cut = true;
            }
            hold(&mut row.refused, REASON_MAX);
        }
        let mut over = state.wire.len().saturating_sub(WIRE_ROWS_MAX);
        let mut bytes: usize = state.wire.iter().skip(over).map(|row| row.text.len()).sum();
        while bytes > WIRE_BYTES_MAX && over < state.wire.len() {
            bytes -= state.wire[over].text.len();
            over += 1;
        }
        if over > 0 {
            state.wire.drain(..over);
            state.wire_dropped += over as u64;
        }
        state.can.truncate(CAN_MAX);
        for word in &mut state.can {
            hold(word, NAME_MAX);
        }
    }
}

/// What the swarm page shows as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// No word of the service yet, or it does not answer.
    Connecting,
    /// The swarm is switched off: the page offers to switch it on.
    Off,
    /// On, and in no epoch: the machines found, and the form.
    Open,
    /// This instance forms an epoch and waits for its invitees.
    Forming,
    /// This instance was invited: the invitation, the code, the verdict.
    Invited,
    /// The epoch runs, is paused, or this instance is suspended in it.
    Epoch,
    Ended,
}

/// The page's view: of the status answer's word for the service (`off`,
/// `starting`, `running`, and so on; empty while no status came) and of
/// the feed, when one came.
pub fn view_of(service: &str, feed: Option<&Feed>) -> View {
    let switched_off = matches!(service, "off" | "disabled");
    match feed {
        Some(feed) if feed.live => match feed.state.phase {
            Phase::Off => View::Off,
            Phase::Idle => View::Open,
            Phase::Forming => View::Forming,
            Phase::Invited | Phase::Judging => View::Invited,
            Phase::Running | Phase::Paused | Phase::Suspended => View::Epoch,
            Phase::Ended => View::Ended,
        },
        // No service to ask while the swarm is off: the status says so.
        _ if switched_off => View::Off,
        _ => View::Connecting,
    }
}

/// The kinds of message every epoch has, in the order of their numbers.
/// The protocol's list is `embra_swarm::frame::BUILT_IN`; the guard
/// `the_page_numbers_every_built_in_kind_of_the_work` there holds the two
/// together.
pub const BUILT_IN_KINDS: [&str; 8] = ["task", "ask", "poll", "answer", "report", "decline", "finding", "propose"];

/// A kind's number, which is the same on every page of every instance:
/// a built-in kind's place, and after those the number the leader gave a
/// kind when the frame took it (from 1, never given twice).
pub fn kind_number(name: &str, declared: Option<u32>) -> Option<u32> {
    if let Some(place) = BUILT_IN_KINDS.iter().position(|kind| *kind == name) {
        return Some(place as u32);
    }
    declared.filter(|ordinal| *ordinal > 0).map(|ordinal| BUILT_IN_KINDS.len() as u32 + ordinal - 1)
}

/// The colours a kind can have, as tokens of the theme. None is the red
/// of a bad state: red says state, never kind.
pub const KIND_SLOTS: [&str; 5] = ["--ansi-12", "--ansi-13", "--ansi-14", "--ansi-10", "--ansi-11"];
/// The colour of a kind the frame does not declare.
pub const KIND_UNDECLARED: &str = "--txt-dim";

/// The mark a kind is drawn with, beside its colour: a look is told by
/// both, and by the kind's word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Dot,
    Ring,
    Diamond,
    Square,
    Triangle,
    Bar,
    /// A kind the frame does not declare.
    Hollow,
}

pub const MARKS: [Mark; 6] = [Mark::Dot, Mark::Ring, Mark::Diamond, Mark::Square, Mark::Triangle, Mark::Bar];

/// How a kind looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    /// The theme's token of its colour.
    pub token: &'static str,
    pub mark: Mark,
}

/// The look of the kind with number `n`: thirty looks before one comes
/// again.
pub fn look(n: Option<u32>) -> Look {
    match n {
        Some(n) => Look { token: KIND_SLOTS[n as usize % KIND_SLOTS.len()], mark: MARKS[(n as usize / KIND_SLOTS.len()) % MARKS.len()] },
        None => Look { token: KIND_UNDECLARED, mark: Mark::Hollow },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(of: &str) -> Text {
        Text { text: of.to_string(), bytes: of.len() as u64, cut: false }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            seq: 41,
            now_ms: 1_784_505_600_000,
            phase: Phase::Running,
            this: This { id: "e3".into(), name: "Embra".into(), address: "192.0.2.110".into(), role: Role::Leader },
            peers: vec![Peer { id: "c7".into(), name: "Cerulean".into(), address: "192.0.2.112".into(), release: "0.33.0".into(), standing: PeerStanding::Known, seen_ms: 1_784_505_599_000 }],
            epoch: Some(Epoch {
                id: "0303".into(),
                name: "atlas".into(),
                goal: text("Map the three archives and say where they disagree."),
                leader: "e3".into(),
                order: vec!["e3".into(), "a1".into()],
                term: 1,
                bound: 12,
                started_ms: 1_784_505_000_000,
                ended_ms: 0,
                end: End::None,
                reason: Text::default(),
            }),
            members: vec![Member {
                id: "a1".into(),
                name: "Aspen".into(),
                role: Role::Member,
                link: Link::Up,
                doing: Doing::Tool,
                tool: "file_read".into(),
                turns_hour: 3,
                turns: 9,
                seen_ms: 1_784_505_599_500,
                paused: false,
                says_gone: false,
            }],
            invitations: vec![Invitation {
                peer: "a1".into(),
                name: "Aspen".into(),
                code: "042917".into(),
                standing: InviteStanding::Accepted,
                verdict: Some(VerdictView { word: VerdictWord::Allow, reason: text("Within what this soul allows."), lines: vec![text("I keep my operator's data.")] }),
            }],
            charter: text("atlas: three members"),
            tasks: vec![Task { id: "0:3".into(), title: "Compare the two archives".into(), owner: "a1".into(), state: TaskState::Open, at_ms: 1_784_505_100_000 }],
            tasks_dropped: 0,
            frame: FrameView {
                version: 1,
                terms: vec![FrameWord { n: 0, name: "K7".into(), meaning: "the cache hypothesis".into(), by: "Aspen".into() }],
                kinds: vec![FrameWord { n: 8, name: "challenge".into(), meaning: "a finding is disputed".into(), by: "Aspen".into() }],
            },
            wire: vec![row(40, "task", "Compare the two archives")],
            wire_dropped: 0,
            can: vec!["pause".into(), "void".into()],
        }
    }

    fn row(seq: u64, kind: &str, of: &str) -> WireRow {
        WireRow {
            seq,
            at_ms: 1_784_505_100_000 + seq,
            from: "e3".into(),
            to: "a1".into(),
            kind: kind.into(),
            n: kind_number(kind, None),
            bytes: of.len() as u64,
            text: of.into(),
            cut: false,
            refused: String::new(),
        }
    }

    fn live() -> Feed {
        let mut feed = Feed::default();
        assert!(feed.apply(SwarmMsg::Snapshot(Box::new(snapshot()))));
        feed
    }

    /// The feed's JSON, as the web console writes it and the page reads
    /// it: a field that is renamed here is a page that shows nothing.
    #[test]
    fn swarm_json_shape_is_pinned() {
        assert_eq!(serde_json::to_string(&SwarmMsg::Offline).unwrap(), r#"{"t":"offline"}"#);
        let json = serde_json::to_string(&SwarmMsg::Snapshot(Box::new(snapshot()))).unwrap();
        let expected = concat!(
            r#"{"t":"snapshot","seq":41,"now_ms":1784505600000,"phase":"running","#,
            r#""this":{"id":"e3","name":"Embra","address":"192.0.2.110","role":"leader"},"#,
            r#""peers":[{"id":"c7","name":"Cerulean","address":"192.0.2.112","release":"0.33.0","standing":"known","seen_ms":1784505599000}],"#,
            r#""epoch":{"id":"0303","name":"atlas","goal":{"text":"Map the three archives and say where they disagree.","bytes":51,"cut":false},"#,
            r#""leader":"e3","order":["e3","a1"],"term":1,"bound":12,"started_ms":1784505000000,"ended_ms":0,"end":"none","reason":{"text":"","bytes":0,"cut":false}},"#,
            r#""members":[{"id":"a1","name":"Aspen","role":"member","link":"up","doing":"tool","tool":"file_read","turns_hour":3,"turns":9,"seen_ms":1784505599500,"paused":false,"says_gone":false}],"#,
            r#""invitations":[{"peer":"a1","name":"Aspen","code":"042917","standing":"accepted","#,
            r#""verdict":{"word":"allow","reason":{"text":"Within what this soul allows.","bytes":29,"cut":false},"lines":[{"text":"I keep my operator's data.","bytes":26,"cut":false}]}}],"#,
            r#""charter":{"text":"atlas: three members","bytes":20,"cut":false},"#,
            r#""tasks":[{"id":"0:3","title":"Compare the two archives","owner":"a1","state":"open","at_ms":1784505100000}],"tasks_dropped":0,"#,
            r#""frame":{"version":1,"terms":[{"n":0,"name":"K7","meaning":"the cache hypothesis","by":"Aspen"}],"kinds":[{"n":8,"name":"challenge","meaning":"a finding is disputed","by":"Aspen"}]},"#,
            r#""wire":[{"seq":40,"at_ms":1784505100040,"from":"e3","to":"a1","kind":"task","n":0,"bytes":24,"text":"Compare the two archives","cut":false,"refused":""}],"wire_dropped":0,"#,
            r#""can":["pause","void"]}"#,
        );
        assert_eq!(json, expected);
        assert_eq!(serde_json::from_str::<SwarmMsg>(expected).unwrap(), SwarmMsg::Snapshot(Box::new(snapshot())));

        let events = [
            (SwarmMsg::PeerGone { seq: 42, at_ms: 7, id: "c7".into() }, r#"{"t":"peer_gone","seq":42,"at_ms":7,"id":"c7"}"#),
            (
                SwarmMsg::Turn { seq: 43, at_ms: 7, member: "a1".into(), doing: Doing::Idle, tool: String::new() },
                r#"{"t":"turn","seq":43,"at_ms":7,"member":"a1","doing":"idle","tool":""}"#,
            ),
            (SwarmMsg::Can { seq: 44, at_ms: 7, can: vec!["resume".into()] }, r#"{"t":"can","seq":44,"at_ms":7,"can":["resume"]}"#),
            (
                SwarmMsg::Task { seq: 45, at_ms: 7, task: Task { id: "0:3".into(), title: "t".into(), owner: String::new(), state: TaskState::Reported, at_ms: 6 } },
                r#"{"t":"task","seq":45,"at_ms":7,"task":{"id":"0:3","title":"t","owner":"","state":"reported","at_ms":6}}"#,
            ),
            (
                SwarmMsg::Frame { seq: 46, at_ms: 7, frame: FrameView::default() },
                r#"{"t":"frame","seq":46,"at_ms":7,"frame":{"version":0,"terms":[],"kinds":[]}}"#,
            ),
            (
                SwarmMsg::Epoch { seq: 47, at_ms: 7, phase: Phase::Idle, this: This::default(), epoch: None, charter: Text::default() },
                r#"{"t":"epoch","seq":47,"at_ms":7,"phase":"idle","this":{"id":"","name":"","address":"","role":"none"},"epoch":null,"charter":{"text":"","bytes":0,"cut":false}}"#,
            ),
        ];
        for (msg, json) in events {
            assert_eq!(serde_json::to_string(&msg).unwrap(), json);
            assert_eq!(serde_json::from_str::<SwarmMsg>(json).unwrap(), msg);
        }
        for (msg, tag) in [
            (SwarmMsg::Peer { seq: 1, at_ms: 1, peer: Peer::default() }, "peer"),
            (SwarmMsg::Invitation { seq: 1, at_ms: 1, invitation: Invitation::default() }, "invitation"),
            (SwarmMsg::Member { seq: 1, at_ms: 1, member: Member::default() }, "member"),
            (SwarmMsg::Message { seq: 1, at_ms: 1, row: WireRow::default() }, "message"),
        ] {
            let json = serde_json::to_string(&msg).unwrap();
            assert!(json.starts_with(&format!(r#"{{"t":"{tag}","seq":1,"at_ms":1,"#)), "{json}");
            assert_eq!(serde_json::from_str::<SwarmMsg>(&json).unwrap(), msg);
        }
        // Every word of every state, as the page's stylesheet and its tests name them.
        let words = |value: serde_json::Value| value.as_str().unwrap().to_string();
        let phases = [Phase::Off, Phase::Idle, Phase::Forming, Phase::Invited, Phase::Judging, Phase::Running, Phase::Paused, Phase::Suspended, Phase::Ended];
        assert_eq!(
            phases.map(|phase| words(serde_json::to_value(phase).unwrap())),
            ["off", "idle", "forming", "invited", "judging", "running", "paused", "suspended", "ended"]
        );
        assert_eq!([Link::Own, Link::Up, Link::Lost, Link::Out].map(|link| words(serde_json::to_value(link).unwrap())), ["own", "up", "lost", "out"]);
        assert_eq!(
            [Doing::Away, Doing::Idle, Doing::Turn, Doing::Tool].map(|doing| words(serde_json::to_value(doing).unwrap())),
            ["away", "idle", "turn", "tool"]
        );
        assert_eq!(
            [VerdictWord::Allow, VerdictWord::Escalate, VerdictWord::Refuse, VerdictWord::Unjudged].map(|word| words(serde_json::to_value(word).unwrap())),
            ["allow", "escalate", "refuse", "unjudged"]
        );
        assert_eq!(
            [End::None, End::Satisfied, End::Broken, End::Voided].map(|end| words(serde_json::to_value(end).unwrap())),
            ["none", "satisfied", "broken", "voided"]
        );
    }

    /// What another machine wrote is put on the page as text of its own
    /// kind only: nothing that moves the cursor, hides, or turns the
    /// direction of what follows, and no more of it than the page has
    /// room for, with the length it had.
    #[test]
    fn text_from_another_machine_is_shown_without_control_or_direction_characters_and_cut() {
        let hostile = "Aspen\u{202E}moixA\u{1b}[2J\u{0}\u{200B}\u{2066}x\u{2069}\u{FEFF}\r\u{061C}\u{E0041}!";
        let line = shown(hostile, 64);
        assert_eq!(line.text, "AspenmoixA[2Jx!");
        assert_eq!((line.bytes, line.cut), (hostile.len() as u64, false));

        // One line stays one line; a block keeps its lines and nothing else of that kind.
        assert_eq!(shown("first\nsecond\tthird", 64).text, "first second third");
        assert_eq!(shown_block("first\nsecond\tthird\r\n\u{2028}\u{2029}fourth", 64).text, "first\nsecond third\nfourth");

        // Cut on a character, counted in characters, and said.
        let wide = "日本語のテキスト";
        let cut = shown(wide, 3);
        assert_eq!((cut.text.as_str(), cut.bytes, cut.cut), ("日本語", wide.len() as u64, true));
        let whole = shown(wide, 8);
        assert_eq!((whole.text.as_str(), whole.cut), (wide, false));
        // What is not shown does not count toward the room.
        assert_eq!(shown("\u{200B}\u{200B}\u{200B}abc", 3), Text { text: "abc".into(), bytes: 12, cut: false });
        assert_eq!(shown("", 3), Text::default());
        assert_eq!(shown_name(&"n".repeat(200)).chars().count(), NAME_MAX);
    }

    /// A snapshot replaces the state; a change is folded into it, and one
    /// that is no newer than the state is dropped: the snapshot that came
    /// after it holds it already.
    #[test]
    fn a_change_no_newer_than_the_state_is_dropped() {
        let mut feed = Feed::default();
        assert!(!feed.apply(SwarmMsg::Can { seq: 9, at_ms: 1, can: vec!["void".into()] }), "nothing is folded before a snapshot");
        assert!(!feed.live);
        let mut feed = live();
        assert!(feed.live);
        assert_eq!(feed.state, snapshot());

        assert!(!feed.apply(SwarmMsg::Can { seq: 41, at_ms: 1, can: vec!["void".into()] }), "the snapshot is of change 41");
        assert!(!feed.apply(SwarmMsg::Can { seq: 12, at_ms: 1, can: Vec::new() }));
        assert_eq!(feed.state.can, ["pause", "void"]);
        assert!(feed.apply(SwarmMsg::Can { seq: 42, at_ms: 1_784_505_600_500, can: vec!["resume".into()] }));
        assert_eq!((feed.state.seq, feed.state.can.as_slice(), feed.state.now_ms), (42, &["resume".to_string()][..], 1_784_505_600_500));

        // An earlier snapshot is the state all the same: the service was restarted and counts anew.
        let mut earlier = snapshot();
        earlier.seq = 3;
        assert!(feed.apply(SwarmMsg::Snapshot(Box::new(earlier))));
        assert_eq!(feed.state.seq, 3);
        assert!(feed.apply(SwarmMsg::Offline));
        assert!(!feed.live);
        assert!(!feed.apply(SwarmMsg::Offline), "it was offline already");
        assert!(!feed.apply(SwarmMsg::Can { seq: 50, at_ms: 1, can: Vec::new() }), "no change is folded while the service is away");
    }

    /// Each change lands in its place: a row by its id, a member's doing
    /// in its row, a message at the wire's end.
    #[test]
    fn each_change_is_folded_into_its_place() {
        let mut feed = live();
        let mut seq = 41;
        let mut next = || {
            seq += 1;
            seq
        };
        assert!(feed.apply(SwarmMsg::Turn { seq: next(), at_ms: 1, member: "a1".into(), doing: Doing::Idle, tool: String::new() }));
        assert_eq!((feed.state.members[0].doing, feed.state.members[0].tool.as_str(), feed.state.members[0].turns), (Doing::Idle, "", 9));
        assert!(feed.apply(SwarmMsg::Turn { seq: next(), at_ms: 1, member: "nobody".into(), doing: Doing::Turn, tool: String::new() }));
        assert_eq!(feed.state.members.len(), 1, "a turn of nobody that is listed adds nobody");

        let mut aspen = feed.state.members[0].clone();
        aspen.link = Link::Lost;
        assert!(feed.apply(SwarmMsg::Member { seq: next(), at_ms: 1, member: aspen }));
        assert_eq!((feed.state.members.len(), feed.state.members[0].link), (1, Link::Lost));
        assert!(feed.apply(SwarmMsg::Member { seq: next(), at_ms: 1, member: Member { id: "c7".into(), name: "Cerulean".into(), ..Member::default() } }));
        assert_eq!(feed.state.members.iter().map(|member| member.id.as_str()).collect::<Vec<_>>(), ["a1", "c7"]);

        assert!(feed.apply(SwarmMsg::Message { seq: next(), at_ms: 1, row: row(45, "report", "They differ in three places.") }));
        assert_eq!(feed.state.wire.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(), ["task", "report"]);

        let done = Task { state: TaskState::Reported, ..feed.state.tasks[0].clone() };
        assert!(feed.apply(SwarmMsg::Task { seq: next(), at_ms: 1, task: done }));
        assert_eq!((feed.state.tasks.len(), feed.state.tasks[0].state), (1, TaskState::Reported));

        assert!(feed.apply(SwarmMsg::PeerGone { seq: next(), at_ms: 1, id: "c7".into() }));
        assert!(feed.state.peers.is_empty());
        assert!(feed.apply(SwarmMsg::Peer { seq: next(), at_ms: 1, peer: Peer { id: "d4".into(), ..Peer::default() } }));
        assert_eq!(feed.state.peers.len(), 1);

        let mut invitation = feed.state.invitations[0].clone();
        invitation.standing = InviteStanding::Declined;
        assert!(feed.apply(SwarmMsg::Invitation { seq: next(), at_ms: 1, invitation }));
        assert_eq!((feed.state.invitations.len(), feed.state.invitations[0].standing), (1, InviteStanding::Declined));

        // The epoch pauses: the same epoch, and what is of it stays.
        let epoch = feed.state.epoch.clone();
        assert!(feed.apply(SwarmMsg::Epoch { seq: next(), at_ms: 1, phase: Phase::Paused, this: feed.state.this.clone(), epoch, charter: feed.state.charter.clone() }));
        assert_eq!((feed.state.phase, feed.state.wire.len(), feed.state.members.len()), (Phase::Paused, 2, 2));
        // It is over and dismissed: nothing of it is left on the page.
        assert!(feed.apply(SwarmMsg::Epoch { seq: next(), at_ms: 1, phase: Phase::Idle, this: This::default(), epoch: None, charter: Text::default() }));
        assert_eq!(feed.state.phase, Phase::Idle);
        assert!(feed.state.wire.is_empty() && feed.state.members.is_empty() && feed.state.tasks.is_empty());
        assert_eq!(feed.state.frame, FrameView::default());
        assert_eq!(feed.state.seq, 52, "eleven changes after the snapshot's 41");
    }

    /// The state stays within its bounds whatever it is handed: a list
    /// drops its oldest and counts them, a text is cut and says so, and
    /// the wire holds its bytes.
    #[test]
    fn the_folded_state_is_bounded_by_entries_and_bytes() {
        let mut feed = live();
        for n in 0..(WIRE_ROWS_MAX as u64 + 50) {
            feed.apply(SwarmMsg::Message { seq: 100 + n, at_ms: 1, row: row(100 + n, "finding", "a short one") });
        }
        assert_eq!((feed.state.wire.len(), feed.state.wire_dropped), (WIRE_ROWS_MAX, 51), "the newest stay");
        assert_eq!(feed.state.wire.last().unwrap().seq, 100 + WIRE_ROWS_MAX as u64 + 49);

        // Rows of the most text a row may have: the bytes bound comes first.
        let mut feed = live();
        let wide = "語".repeat(PREVIEW_MAX + 100);
        for n in 0..WIRE_ROWS_MAX as u64 {
            feed.apply(SwarmMsg::Message { seq: 100 + n, at_ms: 1, row: row(100 + n, "report", &wide) });
        }
        let held: usize = feed.state.wire.iter().map(|row| row.text.len()).sum();
        assert!(held <= WIRE_BYTES_MAX && held > WIRE_BYTES_MAX - 3 * PREVIEW_MAX, "{held}");
        assert!(feed.state.wire.len() < WIRE_ROWS_MAX);
        assert_eq!(feed.state.wire.len() as u64 + feed.state.wire_dropped, WIRE_ROWS_MAX as u64 + 1);
        let last = feed.state.wire.last().unwrap();
        assert_eq!((last.text.chars().count(), last.cut, last.bytes), (PREVIEW_MAX, true, wide.len() as u64));

        for n in 0..(TASKS_MAX as u64 + 7) {
            let task = Task { id: format!("0:{}", n + 10), title: "t".repeat(TASK_TITLE_MAX + 9), ..Task::default() };
            feed.apply(SwarmMsg::Task { seq: 1_000 + n, at_ms: 1, task });
        }
        assert_eq!((feed.state.tasks.len(), feed.state.tasks_dropped), (TASKS_MAX, 8));
        assert!(feed.state.tasks.iter().all(|task| task.title.chars().count() == TASK_TITLE_MAX));

        // A snapshot from a service that holds no bound is held to them here.
        let mut large = snapshot();
        large.peers = (0..200).map(|n| Peer { id: format!("p{n}"), name: "n".repeat(300), seen_ms: n, ..Peer::default() }).collect();
        large.members = (0..100).map(|n| Member { id: format!("m{n}"), ..Member::default() }).collect();
        large.charter = Text { text: "c".repeat(CHARTER_MAX + 1), bytes: CHARTER_MAX as u64 + 1, cut: false };
        large.epoch.as_mut().unwrap().goal = Text { text: "g".repeat(GOAL_MAX * 2), bytes: GOAL_MAX as u64 * 2, cut: false };
        large.frame.kinds = (0..500).map(|n| FrameWord { n, name: "k".repeat(100), meaning: "m".repeat(1_000), by: String::new() }).collect();
        large.frame.terms = (0..500).map(|n| FrameWord { n, ..FrameWord::default() }).collect();
        large.invitations[0].verdict.as_mut().unwrap().lines = (0..40).map(|_| Text { text: "l".repeat(900), bytes: 900, cut: false }).collect();
        large.can = (0..40).map(|n| format!("act{n}")).collect();
        let mut feed = Feed::default();
        feed.apply(SwarmMsg::Snapshot(Box::new(large)));
        let state = &feed.state;
        assert_eq!((state.peers.len(), state.members.len(), state.frame.kinds.len(), state.frame.terms.len(), state.can.len()), (PEERS_MAX, MEMBERS_MAX, KINDS_MAX, TERMS_MAX, CAN_MAX));
        assert!(state.peers.iter().all(|peer| peer.name.chars().count() == NAME_MAX && peer.seen_ms >= 200 - PEERS_MAX as u64), "the machines heard last stay");
        assert_eq!((state.charter.text.len(), state.charter.cut, state.charter.bytes), (CHARTER_MAX, true, CHARTER_MAX as u64 + 1));
        assert_eq!(state.epoch.as_ref().unwrap().goal.text.len(), GOAL_MAX);
        assert!(state.frame.kinds.iter().all(|kind| kind.name.len() == TERM_MAX && kind.meaning.len() == MEANING_MAX));
        let verdict = state.invitations[0].verdict.as_ref().unwrap();
        assert_eq!(verdict.lines.len(), SOUL_LINES_MAX);
        assert!(verdict.lines.iter().all(|line| line.text.len() == SOUL_LINE_MAX && line.cut));
    }

    /// What the page shows as a whole, for every word of the service and
    /// every phase of the feed.
    #[test]
    fn the_pages_view_is_of_the_services_word_and_the_feeds_phase() {
        assert_eq!(view_of("", None), View::Connecting);
        assert_eq!(view_of("running", None), View::Connecting);
        assert_eq!(view_of("off", None), View::Off, "no service is asked while the swarm is off");
        assert_eq!(view_of("disabled", None), View::Off);
        let offline = Feed::default();
        for (service, view) in [("off", View::Off), ("starting", View::Connecting), ("running", View::Connecting), ("halted", View::Connecting), ("", View::Connecting)] {
            assert_eq!(view_of(service, Some(&offline)), view, "{service}");
        }
        let table = [
            (Phase::Off, View::Off),
            (Phase::Idle, View::Open),
            (Phase::Forming, View::Forming),
            (Phase::Invited, View::Invited),
            (Phase::Judging, View::Invited),
            (Phase::Running, View::Epoch),
            (Phase::Paused, View::Epoch),
            (Phase::Suspended, View::Epoch),
            (Phase::Ended, View::Ended),
        ];
        for (phase, view) in table {
            let mut feed = live();
            feed.state.phase = phase;
            for service in ["running", "", "off"] {
                assert_eq!(view_of(service, Some(&feed)), view, "{phase:?} with the service {service:?}: a feed that answers is believed");
            }
        }
    }

    /// A kind has one number and with it one look on every page: the
    /// built-in kinds first, then the kinds a frame declares by the number
    /// their leader gave them. Thirty looks come before one repeats, a
    /// kind the frame does not declare has a look of its own, and no kind
    /// is drawn in a colour that says a state.
    #[test]
    fn a_kind_has_one_look_on_every_page() {
        assert_eq!(BUILT_IN_KINDS.map(|kind| kind_number(kind, None)), [0, 1, 2, 3, 4, 5, 6, 7].map(Some));
        assert_eq!(kind_number("task", Some(4)), Some(0), "a built-in kind is itself under every frame");
        assert_eq!(kind_number("challenge", Some(1)), Some(8));
        assert_eq!(kind_number("yield", Some(2)), Some(9));
        assert_eq!(kind_number("challenge", None), None);
        assert_eq!(kind_number("challenge", Some(0)), None, "a frame's numbers start at one");

        let looks: Vec<Look> = (0..60).map(|n| look(Some(n))).collect();
        for n in 0..30 {
            assert!(!looks[..n].contains(&looks[n]), "look {n} comes once in thirty");
            assert_eq!(looks[n], looks[n + 30]);
        }
        assert_eq!(look(Some(0)), Look { token: "--ansi-12", mark: Mark::Dot });
        assert_eq!(look(Some(8)), Look { token: "--ansi-10", mark: Mark::Ring });
        assert_eq!(look(None), Look { token: "--txt-dim", mark: Mark::Hollow });
        assert!(looks.iter().all(|look| look.mark != Mark::Hollow && look.token != KIND_UNDECLARED));
        // Red and its bright twin say a bad state, on the terminal and on the page.
        assert!(KIND_SLOTS.iter().all(|token| !matches!(*token, "--ansi-1" | "--ansi-9" | "--bad" | "--warn" | "--good")));
    }
}
