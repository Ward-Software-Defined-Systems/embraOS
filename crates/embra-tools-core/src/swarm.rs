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
/// A charter as its operator reads it before answering for it: the largest
/// one the protocol admits fits whole (embra-web's
/// `the_largest_charter_reaches_the_page_whole`).
pub const CHARTER_MAX: usize = 24_000;
/// A note, a refusal's reason, the reason an epoch ended.
pub const REASON_MAX: usize = 600;
/// A build is said in this many characters at most: the protocol's own
/// bound (`embra_swarm::builds::BUILD_MAX_BYTES`, printable ASCII).
pub const BUILD_MAX: usize = 96;
/// The service's sentence on an epoch it holds apart (another build's), in
/// characters.
pub const HELD_APART_MAX: usize = 1024;
/// A soul's judgment's reason, whole: the brain seals none longer
/// (its clearance's record).
pub const VERDICT_REASON_MAX: usize = 8_000;
pub const SOUL_LINES_MAX: usize = 12;
pub const SOUL_LINE_MAX: usize = 400;
pub const TASK_TITLE_MAX: usize = 200;
pub const TERM_MAX: usize = 64;
/// The protocol's own bound of a meaning (`embra_swarm::frame`).
pub const MEANING_MAX: usize = 512;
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
    /// The service runs and has no certificate of its own yet, or no
    /// brain.
    Starting,
    /// On, and in no epoch.
    Idle,
    /// This instance forms an epoch: it invited machines and waits for
    /// their answers.
    Forming,
    /// Another instance invited this one.
    Invited,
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
    /// Where another machine reaches it: its addresses, each with the
    /// port of its links.
    pub address: String,
    pub release: String,
    pub role: Role,
    /// Its number in the epoch's charter, in an epoch.
    pub n: u32,
    /// Its operator opened it to an invitation, and the time has not run
    /// out.
    pub open: bool,
    /// It leads and no majority of the members follows it: it sends
    /// nothing a leader alone may send.
    pub held: bool,
    /// The epoch its brain says goes on, by its id as shown, when nothing
    /// of it is on this machine: its swarm directory was lost. Empty for
    /// none.
    #[serde(default)]
    pub lost: String,
    /// Where it forms an epoch: its own soul's judgment of the charter,
    /// while its operator decides and once it answered. None while the
    /// soul is being asked. Boxed: it is seldom there, and every message
    /// of the feed is as large as its largest kind.
    #[serde(default)]
    pub judgment: Option<Box<VerdictView>>,
    /// Since when its brain forms an epoch and drafts its frame (this
    /// machine's clock, ms): the service is handed the epoch when that
    /// turn has ended. 0: none is.
    #[serde(default)]
    pub forming_since_ms: u64,
    /// The build it runs: an epoch's machines all run one build. Empty
    /// where its service knows none, and then it forms and joins no epoch.
    #[serde(default)]
    pub build: String,
    /// Why the epoch its service holds was not taken up at the service's
    /// start, in the service's words (another build's): the instance is in
    /// no epoch and holds that one apart. Empty for none.
    #[serde(default)]
    pub not_taken_up: Text,
    /// Why its service cannot store what it is handed now, in the service's
    /// words (DATA under its reserve). Empty while it stores.
    #[serde(default)]
    pub store_fault: Text,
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
    /// The build it says it runs.
    #[serde(default)]
    pub build: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerStanding {
    /// Heard on the network; nothing more is known of it.
    #[default]
    Found,
    /// Its operator opened it to an invitation.
    Open,
    /// It was paired with this machine before: no code is asked here. It
    /// asks its own operator where it took this machine off its list.
    Known,
    /// It is in an epoch.
    Busy,
    /// It says another build than this instance runs: an epoch's machines
    /// all run one build, and it is named for no epoch here.
    OtherBuild,
}

/// The epoch this instance is in, or the one a charter that is before it
/// proposes.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Epoch {
    pub id: String,
    pub name: String,
    pub goal: Text,
    /// The member that leads, and the order the lead passes in, by the
    /// members' numbers.
    pub leader: u32,
    pub order: Vec<u32>,
    pub term: u64,
    /// Swarm turns an hour, per instance.
    pub bound: u32,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub end: End,
    /// What the leader or the operator said of the end.
    pub reason: Text,
    /// The member this machine took the epoch back from, after its swarm
    /// directory was lost.
    #[serde(default)]
    pub taken_from: Option<u32>,
    /// It reads its own log back from the members: it writes nothing and
    /// takes no swarm turn until it has.
    #[serde(default)]
    pub reading_log: bool,
    /// The epoch's ledger, where this machine's swarm service keeps one.
    #[serde(default)]
    pub ledger: Option<LedgerLine>,
}

/// Where the epoch's ledger stands.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerStand {
    /// It takes this instance's records.
    #[default]
    Open,
    /// The epoch is paused: it takes none.
    Paused,
    /// The epoch ended, and every member's ledger ends at the same
    /// records.
    Sealed,
    /// The epoch ended without a close: each member keeps what it holds.
    NotClosed,
}

/// The epoch's ledger as the page's one line says it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct LedgerLine {
    pub stand: LedgerStand,
    /// This instance leads and closes the ledger on its way to the
    /// epoch's end.
    pub closing: bool,
    /// Why the end this instance last asked for was not written.
    pub refused: Text,
    /// The records this machine's database holds of it, the OS's own
    /// among them, and how many of them a majority of the members holds.
    pub records: u64,
    pub settled: u64,
    /// The seal's digest, once this machine's database took the seal.
    pub digest: String,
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
    /// Its number in the charter: a message names its author and whom it
    /// is for by this.
    pub n: u32,
    pub id: String,
    pub name: String,
    pub role: Role,
    pub link: Link,
    pub doing: Doing,
    /// Swarm turns in the hour that runs.
    pub turns_hour: u32,
    pub seen_ms: u64,
    /// How far its wall clock is ahead of this machine's, in whole
    /// minutes (behind below 0); 0 within a minute, or not told.
    #[serde(default)]
    pub clock_min: i32,
    /// Its operator paused it.
    pub paused: bool,
    /// It says the leader is gone.
    pub says_gone: bool,
    /// Its log has two histories: nothing it writes is in effect.
    pub forked: bool,
    /// This machine's last call to it failed on its certificate's dates,
    /// by this machine's clock: one of the two clocks is off.
    #[serde(default)]
    pub dates_refused: bool,
    /// Its soul's judgment of the charter, as its acceptance carries it.
    pub verdict: Option<VerdictView>,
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
    /// The other machine's id; empty while nothing answered at an
    /// address.
    pub peer: String,
    pub name: String,
    /// Where the other machine is called.
    pub address: String,
    /// The six digits both operators compare, while they matter.
    pub code: String,
    /// This side's operator has the code to compare.
    pub asks_code: bool,
    pub standing: InviteStanding,
    /// The soul's judgment: the invited machine's, with its answer; on an
    /// invited machine its own, while its operator decides.
    pub verdict: Option<VerdictView>,
    /// Why it failed, when it did.
    pub why: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InviteStanding {
    /// The other machine is being called.
    #[default]
    Calling,
    /// The code is shown and waits for both operators.
    Pairing,
    /// Paired; the charter is not before it yet.
    Paired,
    /// The charter is before the invited machine: its soul, then its
    /// operator.
    Proposed,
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
    /// The provider and the model that judged; empty when none did.
    pub judge: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerdictWord {
    Allow,
    Escalate,
    #[default]
    Refuse,
    /// No model judged: a native one was asked and gave no usable verdict.
    /// The charter is joined on the word of the operator at that instance,
    /// and the record says so. An operator's decline without a judgment is
    /// recorded as this too, whether or not a model was asked.
    Unjudged,
    /// No judgment was had (the soul could not be asked, a judge that is no
    /// native model gave no verdict, or the judgment was stopped): shown
    /// while the operator decides, and nothing is joined on it.
    NotHad,
    /// The soul was not asked: it was asked about a charter of that machine
    /// before, and this one is put to it on the operator's word. Nothing is
    /// joined on it.
    NotAsked,
}

/// A piece of work the leader handed out, and what became of it with
/// each member it was given to.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Task {
    /// The id of the message that handed it out.
    pub id: String,
    pub title: String,
    /// The numbers of the members it was given to; empty for every
    /// member.
    pub to: Vec<u32>,
    /// `open` while a member it was given to has not answered it; then
    /// `reported` or `declined` when every answer is one, and `answered`
    /// when they differ.
    pub state: TaskState,
    /// Each member's first answer that is in effect, as they arrived.
    #[serde(default)]
    pub answers: Vec<TaskAnswer>,
    /// The members it was given to that have not answered it.
    #[serde(default)]
    pub waiting: Vec<u32>,
    pub at_ms: u64,
}

/// One member's answer to a task.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskAnswer {
    /// The member, by its number in the charter.
    pub member: u32,
    /// The id of its answer.
    pub id: String,
    /// `reported` for a report, `declined` for a decline, `answered` for
    /// any other answer.
    pub state: TaskState,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    #[default]
    Open,
    Reported,
    Declined,
    Answered,
}

/// The frame as it stands: the terms the members share and the kinds of
/// message they added.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameView {
    pub version: u32,
    pub terms: Vec<FrameTerm>,
    pub kinds: Vec<FrameKind>,
}

/// A term of the frame.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameTerm {
    pub name: String,
    pub meaning: String,
    /// The number of the member that proposed it.
    pub by: u32,
}

/// A kind of message the frame adds to the built-in ones.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameKind {
    /// Its number, which gives it its look ([`kind_number`]).
    pub n: u32,
    pub name: String,
    pub meaning: String,
    /// The number of the member that proposed it.
    pub by: u32,
    /// Only the leader may send it.
    pub leader_only: bool,
    /// It is answered: one that arrives starts a turn of its receiver.
    pub answered: bool,
    /// The most bytes a message of it may have.
    pub max_bytes: u32,
}

/// One entry of the epoch's logs: a message of the work, or a record of
/// the epoch's own (a pause, a new frame, the end).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct WireRow {
    /// Its name on every instance: its author's number and its place in
    /// that member's log, `<member>.<place>`.
    pub id: String,
    /// The entry it answers, when it answers one.
    pub re: String,
    /// Its author's clock.
    pub at_ms: u64,
    /// Its author, and the members it names, by their numbers; `to` is
    /// empty for every member.
    pub from: u32,
    pub to: Vec<u32>,
    pub kind: String,
    /// The kind's number ([`kind_number`]); `None` for a kind the frame
    /// does not declare and for a record of the epoch's own.
    pub n: Option<u32>,
    /// The message's whole length.
    pub bytes: u64,
    /// Its first lines.
    pub text: String,
    pub cut: bool,
    /// Why it is not in effect, when it is not.
    pub refused: String,
    /// A message of the work.
    pub work: bool,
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
    /// The charter that is before this instance, or its epoch's, as text.
    pub charter: Text,
    /// Why what was last formed here ended.
    pub note: Text,
    /// The tasks the wire's entries tell of ([`tasks_of`]).
    pub tasks: Vec<Task>,
    /// Tasks that are no longer listed: the list holds the newest.
    pub tasks_dropped: u64,
    pub frame: FrameView,
    pub wire: Vec<WireRow>,
    pub wire_dropped: u64,
    /// What this instance's operator may do now, in the words of
    /// `/swarm`. The page draws the controls of an epoch from this.
    pub can: Vec<String>,
}

/// What the web console sends a swarm page.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SwarmMsg {
    /// The swarm service does not answer. `service` is what the machine
    /// says of it (`off`, `disabled`, `starting`, `running`, `halted`,
    /// `unavailable`; empty where nothing says), `reason` what it says
    /// with that.
    Offline { service: String, reason: String },
    Snapshot(Box<Snapshot>),
    Peer { seq: u64, at_ms: u64, peer: Peer },
    /// A machine that is heard no longer.
    PeerGone { seq: u64, at_ms: u64, id: String },
    Invitation { seq: u64, at_ms: u64, invitation: Invitation },
    Member { seq: u64, at_ms: u64, member: Member },
    /// The phase changed, or what is known of the epoch.
    Epoch { seq: u64, at_ms: u64, phase: Phase, this: Box<This>, epoch: Option<Epoch>, charter: Text, note: Text },
    /// An entry of the logs: a new one, or one that was judged again.
    Message { seq: u64, at_ms: u64, row: WireRow },
    Frame { seq: u64, at_ms: u64, frame: FrameView },
    Can { seq: u64, at_ms: u64, can: Vec<String> },
}

impl SwarmMsg {
    /// The number of the change, for one that has a number.
    pub fn seq(&self) -> Option<u64> {
        match self {
            Self::Offline { .. } => None,
            Self::Snapshot(snapshot) => Some(snapshot.seq),
            Self::Peer { seq, .. }
            | Self::PeerGone { seq, .. }
            | Self::Invitation { seq, .. }
            | Self::Member { seq, .. }
            | Self::Epoch { seq, .. }
            | Self::Message { seq, .. }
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
    /// What the machine says of the service while it does not answer,
    /// and what it says with that.
    pub service: String,
    pub reason: String,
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

fn hold_verdict(verdict: Option<&mut VerdictView>) {
    if let Some(verdict) = verdict {
        hold_text(&mut verdict.reason, VERDICT_REASON_MAX);
        verdict.lines.truncate(SOUL_LINES_MAX);
        for line in &mut verdict.lines {
            hold_text(line, SOUL_LINE_MAX);
        }
        hold(&mut verdict.judge, NAME_MAX);
    }
}

fn upsert<T>(list: &mut Vec<T>, item: T, same: impl Fn(&T, &T) -> bool) {
    match list.iter_mut().find(|held| same(held, &item)) {
        Some(held) => *held = item,
        None => list.push(item),
    }
}

/// Whether two rows are one invitation: the same machine, or the same
/// address while nothing has answered there yet. A machine that is
/// invited by its address has no id until it answers.
fn same_invitation(held: &Invitation, new: &Invitation) -> bool {
    if !held.peer.is_empty() && held.peer == new.peer {
        return true;
    }
    held.peer.is_empty() && !held.address.is_empty() && held.address == new.address
}

/// Whether a message of `kind` answers the task it names, as the brain's
/// list of tasks reads it (`swarm_status`): one that asks for no answer
/// itself (a task, an ask, a poll, a kind of the frame's that is
/// answered) and is no finding, which is for every member.
fn answers_a_task(kind: &str, frame: &FrameView) -> bool {
    !matches!(kind, "task" | "ask" | "poll" | "finding") && !frame.kinds.iter().any(|declared| declared.name == kind && declared.answered)
}

/// The member that handed a task out, by the task's id (`<author>.<seq>`).
fn author_of(task: &str) -> Option<u32> {
    task.split('.').next()?.parse().ok()
}

/// Takes `row` into `task`'s answers: the first answer in effect of each
/// member it names, a member's answer that is not in effect any more
/// dropped (and its next one in `wire` taken), an answer judged again
/// kept as it was judged. A task's answers are taken as they arrive and
/// kept: the page holds the newest entries alone, and an answer read from
/// them again would be lost with the entry.
fn take_answer(task: &mut Task, row: &WireRow, wire: &[WireRow], frame: &FrameView) {
    let author = author_of(&task.id);
    let answers = |row: &WireRow| row.work && row.refused.is_empty() && row.re == task.id && Some(row.from) != author && answers_a_task(&row.kind, frame);
    let state = |row: &WireRow| match row.kind.as_str() {
        "report" => TaskState::Reported,
        "decline" => TaskState::Declined,
        _ => TaskState::Answered,
    };
    let held = task.answers.iter().position(|answer| answer.id == row.id);
    let fresh = answers(row).then(|| TaskAnswer { member: row.from, id: row.id.clone(), state: state(row) });
    match (held, fresh) {
        (Some(at), Some(answer)) => task.answers[at] = answer,
        (Some(at), None) => {
            let member = task.answers.remove(at).member;
            let next = wire.iter().find(|other| other.from == member && other.id != row.id && answers(other)).map(|other| TaskAnswer { member, id: other.id.clone(), state: state(other) });
            task.answers.extend(next);
        }
        (None, Some(answer)) if !task.answers.iter().any(|held| held.member == answer.member) => task.answers.push(answer),
        (None, _) => {}
    }
}

/// The epoch's machines as a task counts them: every one known, by
/// number, and those among them that are out of the epoch (one that
/// declined its invitation, left, or was removed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roll {
    pub members: Vec<u32>,
    pub out: Vec<u32>,
}

impl Roll {
    pub fn of(members: &[Member]) -> Roll {
        Roll { members: members.iter().map(|member| member.n).collect(), out: members.iter().filter(|member| member.link == Link::Out).map(|member| member.n).collect() }
    }
}

/// The members `task` waits for, and its state: `open` while one it was
/// given to has not answered (every member but its author when it names
/// none, as far as they are known), then by what they answered. A machine
/// that is out of the epoch answers nothing more and is waited for no
/// more, named or not: a task to every member stayed open for good once
/// one machine had declined its invitation. What it answered while it was
/// a member stays.
fn settle_task(task: &mut Task, roll: &Roll) {
    let author = author_of(&task.id);
    let asked = if task.to.is_empty() { &roll.members } else { &task.to };
    task.waiting = asked
        .iter()
        .copied()
        .filter(|member| Some(*member) != author && !roll.out.contains(member) && !task.answers.iter().any(|answer| answer.member == *member))
        .collect();
    let every = |state: TaskState| task.answers.iter().all(|answer| answer.state == state);
    task.state = if !task.waiting.is_empty() || task.answers.is_empty() {
        TaskState::Open
    } else if every(TaskState::Reported) {
        TaskState::Reported
    } else if every(TaskState::Declined) {
        TaskState::Declined
    } else {
        TaskState::Answered
    };
}

/// What an entry means for the list of tasks. A `task` that is in effect
/// is listed with the answers `wire` holds of it already: the members'
/// logs arrive in any order, so an answer may be held before its task.
/// One that is not in effect is no task. Any other entry that names a
/// task is taken into its answers. `wire` holds `row`; `members` are the
/// epoch's, by number.
pub fn note_task(tasks: &mut Vec<Task>, wire: &[WireRow], roll: &Roll, frame: &FrameView, row: &WireRow) {
    if row.work && row.kind == "task" {
        if !row.refused.is_empty() {
            tasks.retain(|task| task.id != row.id);
            return;
        }
        let title: String = row.text.lines().next().unwrap_or_default().chars().take(TASK_TITLE_MAX).collect();
        let mut task = tasks.iter().find(|held| held.id == row.id).cloned().unwrap_or_default();
        (task.id, task.title, task.to, task.at_ms) = (row.id.clone(), title, row.to.clone(), row.at_ms);
        for held in wire.iter().filter(|held| held.re == row.id) {
            take_answer(&mut task, held, wire, frame);
        }
        settle_task(&mut task, roll);
        upsert(tasks, task, |held, new| held.id == new.id);
    } else if !row.re.is_empty()
        && let Some(task) = tasks.iter_mut().find(|task| task.id == row.re)
    {
        take_answer(task, row, wire, frame);
        settle_task(task, roll);
    }
}

/// The tasks a list of entries tells of, in the entries' order.
pub fn tasks_of(wire: &[WireRow], roll: &Roll, frame: &FrameView) -> Vec<Task> {
    let mut tasks = Vec::new();
    for row in wire {
        note_task(&mut tasks, wire, roll, frame, row);
    }
    tasks
}

impl Feed {
    /// Takes one message. Returns whether the state changed: a change
    /// that is no newer than the state is dropped, since a snapshot that
    /// was sent after it holds it already.
    pub fn apply(&mut self, msg: SwarmMsg) -> bool {
        let at = match &msg {
            SwarmMsg::Offline { service, reason } => {
                let changed = self.live || self.service != *service || self.reason != *reason;
                self.live = false;
                self.service.clone_from(service);
                self.reason.clone_from(reason);
                hold(&mut self.service, NAME_MAX);
                hold(&mut self.reason, REASON_MAX);
                return changed;
            }
            SwarmMsg::Snapshot(_) => None,
            SwarmMsg::Peer { at_ms, .. }
            | SwarmMsg::PeerGone { at_ms, .. }
            | SwarmMsg::Invitation { at_ms, .. }
            | SwarmMsg::Member { at_ms, .. }
            | SwarmMsg::Epoch { at_ms, .. }
            | SwarmMsg::Message { at_ms, .. }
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
            SwarmMsg::Offline { .. } => {}
            SwarmMsg::Snapshot(snapshot) => {
                self.live = true;
                self.service.clear();
                self.reason.clear();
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
                upsert(&mut state.invitations, invitation, same_invitation);
            }
            SwarmMsg::Member { seq, member, .. } => {
                state.seq = seq;
                upsert(&mut state.members, member, |held, new| held.n == new.n);
                // A task given to every member waits for each one known,
                // and no task for a machine that is out of the epoch.
                let roll = Roll::of(&state.members);
                for task in &mut state.tasks {
                    settle_task(task, &roll);
                }
            }
            SwarmMsg::Epoch { seq, phase, this, epoch, charter, note, .. } => {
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
                }
                // Invitations are of the time an epoch is formed in.
                if !matches!(phase, Phase::Forming | Phase::Invited) {
                    state.invitations.clear();
                }
                state.phase = phase;
                state.this = *this;
                state.epoch = epoch;
                state.charter = charter;
                state.note = note;
            }
            SwarmMsg::Message { seq, row, .. } => {
                state.seq = seq;
                upsert(&mut state.wire, row.clone(), |held, new| held.id == new.id);
                let roll = Roll::of(&state.members);
                note_task(&mut state.tasks, &state.wire, &roll, &state.frame, &row);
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
        for name in [&mut state.this.id, &mut state.this.name, &mut state.this.address, &mut state.this.release, &mut state.this.lost] {
            hold(name, NAME_MAX);
        }
        hold(&mut state.this.build, BUILD_MAX);
        hold_text(&mut state.this.not_taken_up, HELD_APART_MAX);
        hold_text(&mut state.this.store_fault, REASON_MAX);
        hold_verdict(state.this.judgment.as_deref_mut());
        if state.peers.len() > PEERS_MAX {
            // The machines heard longest ago go.
            state.peers.sort_by_key(|peer| std::cmp::Reverse(peer.seen_ms));
            state.peers.truncate(PEERS_MAX);
        }
        for peer in &mut state.peers {
            for name in [&mut peer.id, &mut peer.name, &mut peer.address, &mut peer.release] {
                hold(name, NAME_MAX);
            }
            hold(&mut peer.build, BUILD_MAX);
        }
        if let Some(epoch) = &mut state.epoch {
            for name in [&mut epoch.id, &mut epoch.name] {
                hold(name, NAME_MAX);
            }
            epoch.order.truncate(MEMBERS_MAX);
            hold_text(&mut epoch.goal, GOAL_MAX);
            hold_text(&mut epoch.reason, REASON_MAX);
            if let Some(ledger) = &mut epoch.ledger {
                hold_text(&mut ledger.refused, REASON_MAX);
                hold(&mut ledger.digest, NAME_MAX);
            }
        }
        state.members.truncate(MEMBERS_MAX);
        for member in &mut state.members {
            for name in [&mut member.id, &mut member.name] {
                hold(name, NAME_MAX);
            }
            hold_verdict(member.verdict.as_mut());
        }
        state.invitations.truncate(MEMBERS_MAX);
        for invitation in &mut state.invitations {
            for name in [&mut invitation.peer, &mut invitation.name, &mut invitation.address, &mut invitation.code] {
                hold(name, NAME_MAX);
            }
            hold(&mut invitation.why, REASON_MAX);
            hold_verdict(invitation.verdict.as_mut());
        }
        hold_text(&mut state.charter, CHARTER_MAX);
        hold_text(&mut state.note, REASON_MAX);
        if state.tasks.len() > TASKS_MAX {
            let over = state.tasks.len() - TASKS_MAX;
            state.tasks.drain(..over);
            state.tasks_dropped += over as u64;
        }
        for task in &mut state.tasks {
            hold(&mut task.id, NAME_MAX);
            hold(&mut task.title, TASK_TITLE_MAX);
            task.to.truncate(MEMBERS_MAX);
            task.answers.truncate(MEMBERS_MAX);
            task.waiting.truncate(MEMBERS_MAX);
            for answer in &mut task.answers {
                hold(&mut answer.id, NAME_MAX);
            }
        }
        state.frame.terms.truncate(TERMS_MAX);
        state.frame.kinds.truncate(KINDS_MAX);
        for term in &mut state.frame.terms {
            hold(&mut term.name, TERM_MAX);
            hold(&mut term.meaning, MEANING_MAX);
        }
        for kind in &mut state.frame.kinds {
            hold(&mut kind.name, TERM_MAX);
            hold(&mut kind.meaning, MEANING_MAX);
        }
        for row in &mut state.wire {
            for name in [&mut row.id, &mut row.re, &mut row.kind] {
                hold(name, NAME_MAX);
            }
            row.to.truncate(MEMBERS_MAX);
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
    /// No word of the service yet, or it is coming up.
    Connecting,
    /// The swarm is switched off: the page offers to switch it on.
    Off,
    /// The service was started and cannot be kept: the page says why.
    Down,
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

/// The page's view, of the feed when one came: what the service says
/// while it answers, and what the machine says of the service while it
/// does not.
pub fn view_of(feed: Option<&Feed>) -> View {
    match feed {
        None => View::Connecting,
        Some(feed) if feed.live => match feed.state.phase {
            Phase::Off => View::Off,
            Phase::Starting => View::Connecting,
            Phase::Idle => View::Open,
            Phase::Forming => View::Forming,
            Phase::Invited => View::Invited,
            Phase::Running | Phase::Paused | Phase::Suspended => View::Epoch,
            Phase::Ended => View::Ended,
        },
        // No service to ask while the swarm is off: the machine says so.
        Some(feed) => match feed.service.as_str() {
            "off" | "disabled" => View::Off,
            "halted" | "unavailable" => View::Down,
            _ => View::Connecting,
        },
    }
}

/// The kinds of message every epoch has, in the order of their numbers.
/// The protocol's list is `embra_swarm::frame::BUILT_IN`; the guard
/// `the_page_numbers_every_built_in_kind_of_the_work` there holds the two
/// together.
pub const BUILT_IN_KINDS: [&str; 8] = ["task", "ask", "poll", "answer", "report", "decline", "finding", "propose"];

/// A kind's number, which is the same on every page of every instance:
/// a built-in kind's place, and after those the number the leader gave a
/// kind when the frame took it (from 1, never given twice). A number that
/// has no place after the built-in kinds is none: the kind is drawn as
/// one the frame does not declare.
pub fn kind_number(name: &str, declared: Option<u32>) -> Option<u32> {
    if let Some(place) = BUILT_IN_KINDS.iter().position(|kind| *kind == name) {
        return Some(place as u32);
    }
    declared.filter(|ordinal| *ordinal > 0).and_then(|ordinal| (BUILT_IN_KINDS.len() as u32 - 1).checked_add(ordinal))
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

/// The two classes a kind's chip carries on the page: `k0` to `k4` for
/// its colour (its place among [`KIND_SLOTS`]) and its mark's name; `kx`
/// and `m-hollow` for a kind the frame does not declare. The stylesheet
/// gives each class its token and its shape, and embra-web's
/// `the_kind_classes_are_the_slots_tokens_in_their_order` holds the two
/// together.
pub fn kind_classes(n: Option<u32>) -> (String, &'static str) {
    let look = look(n);
    let colour = match KIND_SLOTS.iter().position(|token| *token == look.token) {
        Some(slot) => format!("k{slot}"),
        None => "kx".to_string(),
    };
    let mark = match look.mark {
        Mark::Dot => "m-dot",
        Mark::Ring => "m-ring",
        Mark::Diamond => "m-diamond",
        Mark::Square => "m-square",
        Mark::Triangle => "m-triangle",
        Mark::Bar => "m-bar",
        Mark::Hollow => "m-hollow",
    };
    (colour, mark)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(of: &str) -> Text {
        Text { text: of.to_string(), bytes: of.len() as u64, cut: false }
    }

    fn snapshot() -> Snapshot {
        let wire = vec![row("0.3", "", "task", "Compare the two archives")];
        Snapshot {
            seq: 41,
            now_ms: 1_784_505_600_000,
            phase: Phase::Running,
            this: This {
                id: "e3".into(),
                name: "Embra".into(),
                address: "192.0.2.110:3347".into(),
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
            },
            peers: vec![Peer { id: "c7".into(), name: "Cerulean".into(), address: "192.0.2.112".into(), release: "0.33.0".into(), standing: PeerStanding::Known, seen_ms: 1_784_505_599_000, build: "0.36.0-phase2 0a1b2c3d4e".into() }],
            epoch: Some(Epoch {
                id: "0303".into(),
                name: "atlas".into(),
                goal: text("Map the three archives and say where they disagree."),
                leader: 0,
                order: vec![0, 1],
                term: 1,
                bound: 12,
                started_ms: 1_784_505_000_000,
                ended_ms: 0,
                end: End::None,
                reason: Text::default(),
                taken_from: None,
                reading_log: false,
                ledger: Some(LedgerLine { stand: LedgerStand::Paused, closing: true, refused: Text::default(), records: 7, settled: 5, digest: String::new() }),
            }),
            members: vec![Member {
                n: 1,
                id: "a1".into(),
                name: "Aspen".into(),
                role: Role::Member,
                link: Link::Up,
                doing: Doing::Tool,
                turns_hour: 3,
                seen_ms: 1_784_505_599_500,
                clock_min: 0,
                paused: false,
                says_gone: false,
                forked: false,
                dates_refused: false,
                verdict: Some(verdict()),
            }],
            invitations: vec![Invitation {
                peer: "a1".into(),
                name: "Aspen".into(),
                address: "192.0.2.111".into(),
                code: "042917".into(),
                asks_code: false,
                standing: InviteStanding::Accepted,
                verdict: Some(verdict()),
                why: String::new(),
            }],
            charter: text("atlas: three members"),
            note: Text::default(),
            tasks: tasks_of(&wire, &Roll { members: vec![1], out: Vec::new() }, &FrameView::default()),
            tasks_dropped: 0,
            frame: FrameView {
                version: 1,
                terms: vec![FrameTerm { name: "K7".into(), meaning: "the cache hypothesis".into(), by: 1 }],
                kinds: vec![FrameKind { n: 8, name: "challenge".into(), meaning: "a finding is disputed".into(), by: 1, leader_only: false, answered: true, max_bytes: 4096 }],
            },
            wire,
            wire_dropped: 0,
            can: vec!["void".into(), "pause".into(), "expel".into()],
        }
    }

    fn verdict() -> VerdictView {
        VerdictView { word: VerdictWord::Allow, reason: text("Within what this soul allows."), lines: vec![text("I keep my operator's data.")], judge: "anthropic claude".into() }
    }

    /// An entry of the leader's (member 0) for member 1: `id` is its
    /// name, `re` the entry it answers.
    fn row(id: &str, re: &str, kind: &str, of: &str) -> WireRow {
        WireRow {
            id: id.into(),
            re: re.into(),
            at_ms: 1_784_505_100_000,
            from: id.split('.').next().unwrap().parse().unwrap(),
            to: vec![1],
            kind: kind.into(),
            n: kind_number(kind, None),
            bytes: of.len() as u64,
            text: of.into(),
            cut: false,
            refused: String::new(),
            work: kind_number(kind, None).is_some(),
        }
    }

    fn offline(service: &str) -> SwarmMsg {
        SwarmMsg::Offline { service: service.into(), reason: String::new() }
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
        assert_eq!(serde_json::to_string(&SwarmMsg::Offline { service: "halted".into(), reason: "it ended three times".into() }).unwrap(), r#"{"t":"offline","service":"halted","reason":"it ended three times"}"#);
        let json = serde_json::to_string(&SwarmMsg::Snapshot(Box::new(snapshot()))).unwrap();
        let verdict = r#"{"word":"allow","reason":{"text":"Within what this soul allows.","bytes":29,"cut":false},"lines":[{"text":"I keep my operator's data.","bytes":26,"cut":false}],"judge":"anthropic claude"}"#;
        let expected = [
            r#"{"t":"snapshot","seq":41,"now_ms":1784505600000,"phase":"running","#,
            r#""this":{"id":"e3","name":"Embra","address":"192.0.2.110:3347","release":"0.33.0","role":"leader","n":0,"open":false,"held":false,"lost":"","judgment":null,"forming_since_ms":0,"#,
            r#""build":"0.36.0-phase2 0a1b2c3d4e","not_taken_up":{"text":"","bytes":0,"cut":false},"store_fault":{"text":"","bytes":0,"cut":false}},"#,
            r#""peers":[{"id":"c7","name":"Cerulean","address":"192.0.2.112","release":"0.33.0","standing":"known","seen_ms":1784505599000,"build":"0.36.0-phase2 0a1b2c3d4e"}],"#,
            r#""epoch":{"id":"0303","name":"atlas","goal":{"text":"Map the three archives and say where they disagree.","bytes":51,"cut":false},"#,
            r#""leader":0,"order":[0,1],"term":1,"bound":12,"started_ms":1784505000000,"ended_ms":0,"end":"none","reason":{"text":"","bytes":0,"cut":false},"taken_from":null,"reading_log":false,"#,
            r#""ledger":{"stand":"paused","closing":true,"refused":{"text":"","bytes":0,"cut":false},"records":7,"settled":5,"digest":""}},"#,
            r#""members":[{"n":1,"id":"a1","name":"Aspen","role":"member","link":"up","doing":"tool","turns_hour":3,"seen_ms":1784505599500,"clock_min":0,"paused":false,"says_gone":false,"forked":false,"dates_refused":false,"verdict":"#,
            verdict,
            r#"}],"#,
            r#""invitations":[{"peer":"a1","name":"Aspen","address":"192.0.2.111","code":"042917","asks_code":false,"standing":"accepted","verdict":"#,
            verdict,
            r#","why":""}],"#,
            r#""charter":{"text":"atlas: three members","bytes":20,"cut":false},"note":{"text":"","bytes":0,"cut":false},"#,
            r#""tasks":[{"id":"0.3","title":"Compare the two archives","to":[1],"state":"open","answers":[],"waiting":[1],"at_ms":1784505100000}],"tasks_dropped":0,"#,
            r#""frame":{"version":1,"terms":[{"name":"K7","meaning":"the cache hypothesis","by":1}],"#,
            r#""kinds":[{"n":8,"name":"challenge","meaning":"a finding is disputed","by":1,"leader_only":false,"answered":true,"max_bytes":4096}]},"#,
            r#""wire":[{"id":"0.3","re":"","at_ms":1784505100000,"from":0,"to":[1],"kind":"task","n":0,"bytes":24,"text":"Compare the two archives","cut":false,"refused":"","work":true}],"wire_dropped":0,"#,
            r#""can":["void","pause","expel"]}"#,
        ]
        .concat();
        assert_eq!(json, expected);
        assert_eq!(serde_json::from_str::<SwarmMsg>(&expected).unwrap(), SwarmMsg::Snapshot(Box::new(snapshot())));

        let events = [
            (SwarmMsg::PeerGone { seq: 42, at_ms: 7, id: "c7".into() }, r#"{"t":"peer_gone","seq":42,"at_ms":7,"id":"c7"}"#.to_string()),
            (SwarmMsg::Can { seq: 44, at_ms: 7, can: vec!["resume".into()] }, r#"{"t":"can","seq":44,"at_ms":7,"can":["resume"]}"#.to_string()),
            (SwarmMsg::Frame { seq: 46, at_ms: 7, frame: FrameView::default() }, r#"{"t":"frame","seq":46,"at_ms":7,"frame":{"version":0,"terms":[],"kinds":[]}}"#.to_string()),
            (
                SwarmMsg::Epoch { seq: 47, at_ms: 7, phase: Phase::Idle, this: Box::default(), epoch: None, charter: Text::default(), note: text("voided") },
                [
                    r#"{"t":"epoch","seq":47,"at_ms":7,"phase":"idle","this":{"id":"","name":"","address":"","release":"","role":"none","n":0,"open":false,"held":false,"lost":"","judgment":null,"forming_since_ms":0,"#,
                    r#""build":"","not_taken_up":{"text":"","bytes":0,"cut":false},"store_fault":{"text":"","bytes":0,"cut":false}},"#,
                    r#""epoch":null,"charter":{"text":"","bytes":0,"cut":false},"note":{"text":"voided","bytes":6,"cut":false}}"#,
                ]
                .concat(),
            ),
        ];
        for (msg, json) in events {
            assert_eq!(serde_json::to_string(&msg).unwrap(), json);
            assert_eq!(serde_json::from_str::<SwarmMsg>(&json).unwrap(), msg);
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
        let phases = [Phase::Off, Phase::Starting, Phase::Idle, Phase::Forming, Phase::Invited, Phase::Running, Phase::Paused, Phase::Suspended, Phase::Ended];
        assert_eq!(
            phases.map(|phase| words(serde_json::to_value(phase).unwrap())),
            ["off", "starting", "idle", "forming", "invited", "running", "paused", "suspended", "ended"]
        );
        assert_eq!([Role::None, Role::Leader, Role::Member].map(|role| words(serde_json::to_value(role).unwrap())), ["none", "leader", "member"]);
        assert_eq!([Link::Own, Link::Up, Link::Lost, Link::Out].map(|link| words(serde_json::to_value(link).unwrap())), ["own", "up", "lost", "out"]);
        assert_eq!(
            [Doing::Away, Doing::Idle, Doing::Turn, Doing::Tool].map(|doing| words(serde_json::to_value(doing).unwrap())),
            ["away", "idle", "turn", "tool"]
        );
        assert_eq!(
            [PeerStanding::Found, PeerStanding::Open, PeerStanding::Known, PeerStanding::Busy].map(|standing| words(serde_json::to_value(standing).unwrap())),
            ["found", "open", "known", "busy"]
        );
        let standings = [
            InviteStanding::Calling,
            InviteStanding::Pairing,
            InviteStanding::Paired,
            InviteStanding::Proposed,
            InviteStanding::Accepted,
            InviteStanding::Declined,
            InviteStanding::Failed,
        ];
        assert_eq!(
            standings.map(|standing| words(serde_json::to_value(standing).unwrap())),
            ["calling", "pairing", "paired", "proposed", "accepted", "declined", "failed"]
        );
        assert_eq!(
            [VerdictWord::Allow, VerdictWord::Escalate, VerdictWord::Refuse, VerdictWord::Unjudged].map(|word| words(serde_json::to_value(word).unwrap())),
            ["allow", "escalate", "refuse", "unjudged"]
        );
        assert_eq!(
            [TaskState::Open, TaskState::Reported, TaskState::Declined, TaskState::Answered].map(|state| words(serde_json::to_value(state).unwrap())),
            ["open", "reported", "declined", "answered"]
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
        assert_eq!(feed.state.can, ["void", "pause", "expel"]);
        assert!(feed.apply(SwarmMsg::Can { seq: 42, at_ms: 1_784_505_600_500, can: vec!["resume".into()] }));
        assert_eq!((feed.state.seq, feed.state.can.as_slice(), feed.state.now_ms), (42, &["resume".to_string()][..], 1_784_505_600_500));

        // An earlier snapshot is the state all the same: the service was restarted and counts anew.
        let mut earlier = snapshot();
        earlier.seq = 3;
        assert!(feed.apply(SwarmMsg::Snapshot(Box::new(earlier))));
        assert_eq!(feed.state.seq, 3);
        assert!(feed.apply(offline("starting")));
        assert!(!feed.live);
        assert!(!feed.apply(offline("starting")), "it was offline already, and the machine says the same of it");
        assert!(feed.apply(offline("halted")), "what the machine says of the service changed");
        assert_eq!(feed.service, "halted");
        assert!(feed.apply(SwarmMsg::Offline { service: "halted".into(), reason: "it ended three times before it answered".into() }));
        assert_eq!(feed.reason, "it ended three times before it answered");
        assert!(!feed.apply(SwarmMsg::Can { seq: 50, at_ms: 1, can: Vec::new() }), "no change is folded while the service is away");
        // It answers again: what was said of its absence is said no longer.
        assert!(feed.apply(SwarmMsg::Snapshot(Box::new(snapshot()))));
        assert_eq!((feed.live, feed.service.as_str(), feed.reason.as_str()), (true, "", ""));
    }

    /// Each change lands in its place: a member by its number, a machine
    /// and an invitation by their id, an entry by its name.
    #[test]
    fn each_change_is_folded_into_its_place() {
        let mut feed = live();
        let mut seq = 41;
        let mut next = || {
            seq += 1;
            seq
        };
        let mut aspen = feed.state.members[0].clone();
        aspen.link = Link::Lost;
        aspen.doing = Doing::Away;
        assert!(feed.apply(SwarmMsg::Member { seq: next(), at_ms: 1, member: aspen }));
        assert_eq!((feed.state.members.len(), feed.state.members[0].link, feed.state.members[0].doing), (1, Link::Lost, Doing::Away));
        assert!(feed.apply(SwarmMsg::Member { seq: next(), at_ms: 1, member: Member { n: 2, id: "c7".into(), name: "Cerulean".into(), ..Member::default() } }));
        assert_eq!(feed.state.members.iter().map(|member| member.n).collect::<Vec<_>>(), [1, 2]);

        // An entry is added at the wire's end; one that is judged again takes its row's place.
        assert!(feed.apply(SwarmMsg::Message { seq: next(), at_ms: 1, row: row("1.2", "", "finding", "The third archive is a copy.") }));
        assert_eq!(feed.state.wire.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["0.3", "1.2"]);
        let refused = WireRow { refused: "its author is no member".into(), ..row("1.2", "", "finding", "The third archive is a copy.") };
        assert!(feed.apply(SwarmMsg::Message { seq: next(), at_ms: 1, row: refused }));
        assert_eq!((feed.state.wire.len(), feed.state.wire[1].refused.as_str()), (2, "its author is no member"));

        assert!(feed.apply(SwarmMsg::PeerGone { seq: next(), at_ms: 1, id: "c7".into() }));
        assert!(feed.state.peers.is_empty());
        assert!(feed.apply(SwarmMsg::Peer { seq: next(), at_ms: 1, peer: Peer { id: "d4".into(), ..Peer::default() } }));
        assert_eq!(feed.state.peers.len(), 1);

        // The epoch pauses: the same epoch, and what is of it stays.
        let epoch = feed.state.epoch.clone();
        assert!(feed.apply(SwarmMsg::Epoch { seq: next(), at_ms: 1, phase: Phase::Paused, this: Box::new(feed.state.this.clone()), epoch, charter: feed.state.charter.clone(), note: Text::default() }));
        assert_eq!((feed.state.phase, feed.state.wire.len(), feed.state.members.len()), (Phase::Paused, 2, 2));
        assert!(feed.state.invitations.is_empty(), "an invitation is of the time an epoch is formed in");
        // It is over and dismissed: nothing of it is left on the page.
        assert!(feed.apply(SwarmMsg::Epoch { seq: next(), at_ms: 1, phase: Phase::Idle, this: Box::default(), epoch: None, charter: Text::default(), note: Text::default() }));
        assert_eq!(feed.state.phase, Phase::Idle);
        assert!(feed.state.wire.is_empty() && feed.state.members.is_empty() && feed.state.tasks.is_empty());
        assert_eq!(feed.state.frame, FrameView::default());
        assert_eq!(feed.state.seq, 49, "eight changes after the snapshot's 41");
    }

    /// While an epoch is formed, each machine that is invited has one
    /// row: a machine by its id, and one that was invited by its address
    /// by that address until it answers and has an id. The rows go when
    /// the forming is over, whichever way.
    #[test]
    fn an_invitation_keeps_its_row_from_the_call_to_the_answer() {
        let mut feed = live();
        let forming = |seq: u64, phase: Phase, id: Option<&str>| SwarmMsg::Epoch {
            seq,
            at_ms: 1,
            phase,
            this: Box::default(),
            epoch: id.map(|id| Epoch { id: id.into(), ..Epoch::default() }),
            charter: Text::default(),
            note: Text::default(),
        };
        // In no epoch: nothing is left of the one before, its invitations least of all.
        assert!(feed.apply(forming(49, Phase::Idle, None)));
        assert!(feed.state.invitations.is_empty());
        assert!(feed.apply(forming(50, Phase::Forming, None)));
        let by_address = Invitation { address: "10.0.2.15:3447".into(), standing: InviteStanding::Calling, ..Invitation::default() };
        let found = Invitation { peer: "a1".into(), name: "Aspen".into(), address: "192.0.2.111".into(), standing: InviteStanding::Calling, ..Invitation::default() };
        assert!(feed.apply(SwarmMsg::Invitation { seq: 51, at_ms: 1, invitation: by_address.clone() }));
        assert!(feed.apply(SwarmMsg::Invitation { seq: 52, at_ms: 1, invitation: found.clone() }));
        assert_eq!(feed.state.invitations.len(), 2);
        // The machine at the address answers: it has an id now, and its row is the one it had.
        let answered = Invitation { peer: "c7".into(), name: "Cerulean".into(), code: "118204".into(), asks_code: true, standing: InviteStanding::Pairing, ..by_address.clone() };
        assert!(feed.apply(SwarmMsg::Invitation { seq: 53, at_ms: 1, invitation: answered.clone() }));
        assert_eq!(feed.state.invitations, [answered.clone(), found.clone()]);
        let accepted = Invitation { standing: InviteStanding::Accepted, code: String::new(), asks_code: false, verdict: Some(verdict()), ..answered };
        assert!(feed.apply(SwarmMsg::Invitation { seq: 54, at_ms: 1, invitation: accepted.clone() }));
        assert_eq!(feed.state.invitations, [accepted, found.clone()]);
        // Another machine at another address is another row, and so is a second machine with an id.
        assert!(feed.apply(SwarmMsg::Invitation { seq: 55, at_ms: 1, invitation: Invitation { address: "10.0.2.16:3447".into(), ..Invitation::default() } }));
        assert!(feed.apply(SwarmMsg::Invitation { seq: 56, at_ms: 1, invitation: Invitation { peer: "d4".into(), address: "192.0.2.111".into(), ..Invitation::default() } }));
        assert_eq!(feed.state.invitations.len(), 4);

        // The charter is made, and the epoch it proposes has an id: the rows stay while it is formed.
        assert!(feed.apply(forming(57, Phase::Forming, Some("0404"))));
        assert_eq!(feed.state.invitations.len(), 4);
        // It starts: the members' rows say the rest.
        assert!(feed.apply(forming(58, Phase::Running, Some("0404"))));
        assert!(feed.state.invitations.is_empty());
        // And one that is voided while it is formed leaves none either.
        for (seq, phase) in [(59, Phase::Idle), (60, Phase::Invited)] {
            assert!(feed.apply(forming(seq, phase, None)));
        }
        assert!(feed.apply(SwarmMsg::Invitation { seq: 61, at_ms: 1, invitation: found }));
        assert!(feed.apply(forming(62, Phase::Idle, None)));
        assert!(feed.state.invitations.is_empty());
    }

    /// The tasks are what the entries tell of: a task that is in effect
    /// is listed, and a report or a decline that answers it is its state,
    /// in whichever order the members' logs arrive. A task that is not in
    /// effect is none, and an answer that is not in effect answers
    /// nothing.
    #[test]
    fn the_tasks_are_what_the_entries_tell_of() {
        let mut feed = live();
        assert_eq!(feed.state.tasks, [Task { id: "0.3".into(), title: "Compare the two archives".into(), to: vec![1], state: TaskState::Open, answers: Vec::new(), waiting: vec![1], at_ms: 1_784_505_100_000 }]);
        let message = |seq: u64, row: WireRow| SwarmMsg::Message { seq, at_ms: 1, row };

        // A report that is refused changes nothing; one in effect is the task's state.
        let refused = WireRow { refused: "the epoch is paused".into(), ..row("1.4", "0.3", "report", "They differ in three places.") };
        assert!(feed.apply(message(50, refused)));
        assert_eq!(feed.state.tasks[0].state, TaskState::Open);
        assert!(feed.apply(message(51, row("1.4", "0.3", "report", "They differ in three places."))));
        assert_eq!(feed.state.tasks[0].state, TaskState::Reported);
        // A member's second answer changes nothing, and a finding answers nothing.
        assert!(feed.apply(message(52, row("1.5", "0.3", "answer", "Yes."))));
        assert!(feed.apply(message(53, row("1.6", "0.3", "finding", "The third archive is a copy."))));
        assert_eq!((feed.state.tasks.len(), feed.state.tasks[0].state), (1, TaskState::Reported));

        // The decline is held before its task: the task is listed as declined.
        assert!(feed.apply(message(54, row("1.7", "0.9", "decline", "My soul keeps that archive closed."))));
        assert_eq!(feed.state.tasks.len(), 1);
        assert!(feed.apply(message(55, row("0.9", "", "task", "Open the sealed archive\nand list what is in it."))));
        assert_eq!(
            feed.state.tasks[1],
            Task {
                id: "0.9".into(),
                title: "Open the sealed archive".into(),
                to: vec![1],
                state: TaskState::Declined,
                answers: vec![TaskAnswer { member: 1, id: "1.7".into(), state: TaskState::Declined }],
                waiting: Vec::new(),
                at_ms: 1_784_505_100_000
            }
        );

        // A task that is judged not in effect is no task; judged in effect again, it is one, with its answer.
        let void = WireRow { refused: "a leader's kind from a member".into(), ..row("0.9", "", "task", "Open the sealed archive") };
        assert!(feed.apply(message(56, void)));
        assert_eq!(feed.state.tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(), ["0.3"]);
        assert!(feed.apply(message(57, row("0.9", "", "task", "Open the sealed archive"))));
        assert_eq!(feed.state.tasks[1].state, TaskState::Declined);
        // An entry of the epoch's own that is called "task" by nobody's frame is none.
        let own = WireRow { work: false, ..row("0.10", "", "task", "") };
        assert!(feed.apply(message(58, own)));
        assert_eq!(feed.state.tasks.len(), 2);

        // A snapshot's tasks are the same reading of its entries.
        assert_eq!(tasks_of(&feed.state.wire, &Roll::of(&feed.state.members), &feed.state.frame), feed.state.tasks);
    }

    /// A task given to every member waits for each one: one report is
    /// not all of them (the page read "reported" after the first), each
    /// member's first answer is kept by member, and the state follows when
    /// every member has answered: reported, declined, or answered when
    /// they differ. A member that comes to be known is waited for too; an
    /// answer judged not in effect is dropped; an answer is kept when its
    /// entry is no longer among the newest the page holds.
    /// A machine that is out of the epoch (it declined its invitation, it
    /// left, the leader removed it) is waited for by no task: one given to
    /// every member is settled by the members that remain, and one that
    /// named the machine waits for nobody. What the machine answered while
    /// it was a member stays, and a snapshot reads the same.
    #[test]
    fn a_task_waits_for_no_machine_that_is_out_of_the_epoch() {
        let mut feed = live();
        let message = |seq: u64, row: WireRow| SwarmMsg::Message { seq, at_ms: 1, row };
        let member = |n: u32, name: &str, link: Link, feed: &Feed| Member { n, name: name.into(), link, ..feed.state.members[0].clone() };
        for (seq, n, name) in [(48, 0, "Embra"), (49, 2, "Cerulean"), (50, 3, "Dogwood")] {
            let joined = member(n, name, Link::Up, &feed);
            assert!(feed.apply(SwarmMsg::Member { seq, at_ms: 1, member: joined }));
        }
        assert!(feed.apply(message(51, WireRow { to: Vec::new(), ..row("0.11", "", "task", "Map every archive") })));
        assert!(feed.apply(message(52, WireRow { to: vec![3], ..row("0.12", "", "task", "Read the fourth archive") })));
        let task = |feed: &Feed, id: &str| feed.state.tasks.iter().find(|task| task.id == id).cloned().unwrap();
        assert_eq!((task(&feed, "0.11").waiting, task(&feed, "0.12").waiting), (vec![1, 2, 3], vec![3]));
        assert!(feed.apply(message(53, row("1.12", "0.11", "report", "Mine is mapped."))));
        assert!(feed.apply(message(54, row("2.2", "0.11", "report", "Mine too."))));
        assert_eq!((task(&feed, "0.11").state, task(&feed, "0.11").waiting), (TaskState::Open, vec![3]), "Dogwood has not answered");

        // Dogwood is out of the epoch: nothing waits for it.
        let gone = member(3, "Dogwood", Link::Out, &feed);
        assert!(feed.apply(SwarmMsg::Member { seq: 55, at_ms: 1, member: gone }));
        assert_eq!((task(&feed, "0.11").state, task(&feed, "0.11").waiting.len()), (TaskState::Reported, 0), "the members that remain reported");
        assert_eq!((task(&feed, "0.12").state, task(&feed, "0.12").waiting.len()), (TaskState::Open, 0), "nobody answered it and nobody is left to: it is open, the leader's to give to another");
        // Cerulean, which had reported, leaves as well: its report stays.
        let left = member(2, "Cerulean", Link::Out, &feed);
        assert!(feed.apply(SwarmMsg::Member { seq: 56, at_ms: 1, member: left }));
        assert_eq!((task(&feed, "0.11").state, task(&feed, "0.11").answers.len()), (TaskState::Reported, 2));
        // A task given out afterwards waits for the one member that remains.
        assert!(feed.apply(message(57, WireRow { to: Vec::new(), ..row("0.13", "", "task", "Check the map") })));
        assert_eq!(task(&feed, "0.13").waiting, vec![1]);
        assert_eq!(tasks_of(&feed.state.wire, &Roll::of(&feed.state.members), &feed.state.frame), feed.state.tasks, "a snapshot reads the same");
    }

    #[test]
    fn a_task_to_every_member_waits_for_each_of_them() {
        let mut feed = live();
        let message = |seq: u64, row: WireRow| SwarmMsg::Message { seq, at_ms: 1, row };
        let cerulean = Member { n: 2, name: "Cerulean".into(), ..feed.state.members[0].clone() };
        assert!(feed.apply(SwarmMsg::Member { seq: 48, at_ms: 1, member: cerulean }));
        let embra = Member { n: 0, name: "Embra".into(), ..feed.state.members[0].clone() };
        assert!(feed.apply(SwarmMsg::Member { seq: 49, at_ms: 1, member: embra }));
        assert!(feed.apply(message(50, WireRow { to: Vec::new(), ..row("0.11", "", "task", "Map every archive") })));
        let task = |feed: &Feed| feed.state.tasks.iter().find(|task| task.id == "0.11").cloned().unwrap();
        assert_eq!((task(&feed).state, task(&feed).waiting), (TaskState::Open, vec![1, 2]), "the leader gave it out, and waits for each other member");
        // The leader's own word on it, a finding and a kind of the frame's that asks for an answer are no answers.
        assert!(feed.apply(message(51, row("0.12", "0.11", "answer", "Take your time."))));
        assert!(feed.apply(message(52, row("2.2", "0.11", "finding", "The third archive is a copy."))));
        assert!(feed.apply(message(53, WireRow { work: true, n: Some(8), ..row("2.3", "0.11", "challenge", "Which map?") })));
        assert_eq!((task(&feed).waiting, task(&feed).answers.len()), (vec![1, 2], 0));

        assert!(feed.apply(message(54, row("1.12", "0.11", "report", "Mine is mapped."))));
        assert_eq!((task(&feed).state, task(&feed).waiting), (TaskState::Open, vec![2]), "one report is not all of them");
        assert_eq!(task(&feed).answers, [TaskAnswer { member: 1, id: "1.12".into(), state: TaskState::Reported }]);
        assert!(feed.apply(message(55, row("2.4", "0.11", "decline", "Not mine to map."))));
        assert_eq!((task(&feed).state, task(&feed).waiting.len()), (TaskState::Answered, 0), "a report and a decline");

        // Judged not in effect, the decline is no answer, and Cerulean is waited for again.
        assert!(feed.apply(message(56, WireRow { refused: "its author was not in the epoch's term".into(), ..row("2.4", "0.11", "decline", "Not mine to map.") })));
        assert_eq!((task(&feed).state, task(&feed).waiting), (TaskState::Open, vec![2]));
        assert!(feed.apply(message(57, row("2.5", "0.11", "report", "Mapped after all."))));
        assert_eq!(task(&feed).state, TaskState::Reported, "every member reported");

        // A member that comes to be known is waited for.
        let dogwood = Member { n: 3, name: "Dogwood".into(), ..feed.state.members[0].clone() };
        assert!(feed.apply(SwarmMsg::Member { seq: 58, at_ms: 1, member: dogwood }));
        assert_eq!((task(&feed).state, task(&feed).waiting), (TaskState::Open, vec![3]));

        // The page holds the newest entries alone: the answers taken stay.
        for seq in 0..WIRE_ROWS_MAX as u64 + 5 {
            assert!(feed.apply(message(59 + seq, row(&format!("2.{}", 100 + seq), "", "finding", "Noise."))));
        }
        assert!(!feed.state.wire.iter().any(|held| held.id == "1.12"), "the first report is no longer held");
        assert!(feed.apply(message(400, row("3.9", "0.11", "report", "Dogwood's is mapped."))));
        assert_eq!((task(&feed).state, task(&feed).answers.len()), (TaskState::Reported, 3));

        // A kind of the frame's that asks for no answer is an answer, and
        // answers that differ make the task answered.
        let mut frame = feed.state.frame.clone();
        frame.kinds.push(FrameKind { n: 9, name: "verdict".into(), meaning: "a member's word on a task".into(), by: 0, leader_only: false, answered: false, max_bytes: 4096 });
        assert!(feed.apply(SwarmMsg::Frame { seq: 401, at_ms: 1, frame }));
        let elm = Member { n: 4, name: "Elm".into(), ..feed.state.members[0].clone() };
        assert!(feed.apply(SwarmMsg::Member { seq: 402, at_ms: 1, member: elm }));
        assert!(feed.apply(message(403, WireRow { work: true, n: Some(9), ..row("4.2", "0.11", "verdict", "Mine has no archive.") })));
        assert_eq!(task(&feed).answers.last(), Some(&TaskAnswer { member: 4, id: "4.2".into(), state: TaskState::Answered }));
        assert_eq!((task(&feed).state, task(&feed).waiting.len()), (TaskState::Answered, 0));
    }

    /// The state stays within its bounds whatever it is handed: a list
    /// drops its oldest and counts them, a text is cut and says so, and
    /// the wire holds its bytes.
    #[test]
    fn the_folded_state_is_bounded_by_entries_and_bytes() {
        let mut feed = live();
        for n in 0..(WIRE_ROWS_MAX as u64 + 50) {
            feed.apply(SwarmMsg::Message { seq: 100 + n, at_ms: 1, row: row(&format!("1.{}", 100 + n), "", "finding", "a short one") });
        }
        assert_eq!((feed.state.wire.len(), feed.state.wire_dropped), (WIRE_ROWS_MAX, 51), "the newest stay");
        assert_eq!(feed.state.wire.last().unwrap().id, format!("1.{}", 100 + WIRE_ROWS_MAX + 49));

        // Rows of the most text a row may have: the bytes bound comes first.
        let mut feed = live();
        let wide = "語".repeat(PREVIEW_MAX + 100);
        for n in 0..WIRE_ROWS_MAX as u64 {
            feed.apply(SwarmMsg::Message { seq: 100 + n, at_ms: 1, row: row(&format!("1.{}", 100 + n), "", "report", &wide) });
        }
        let held: usize = feed.state.wire.iter().map(|row| row.text.len()).sum();
        assert!(held <= WIRE_BYTES_MAX && held > WIRE_BYTES_MAX - 3 * PREVIEW_MAX, "{held}");
        assert!(feed.state.wire.len() < WIRE_ROWS_MAX);
        assert_eq!(feed.state.wire.len() as u64 + feed.state.wire_dropped, WIRE_ROWS_MAX as u64 + 1);
        let last = feed.state.wire.last().unwrap();
        assert_eq!((last.text.chars().count(), last.cut, last.bytes), (PREVIEW_MAX, true, wide.len() as u64));

        for n in 0..(TASKS_MAX as u64 + 7) {
            let task = WireRow { to: (0..100).collect(), ..row(&format!("0.{}", n + 10), "", "task", &"t".repeat(TASK_TITLE_MAX + 9)) };
            feed.apply(SwarmMsg::Message { seq: 1_000 + n, at_ms: 1, row: task });
        }
        assert_eq!((feed.state.tasks.len(), feed.state.tasks_dropped), (TASKS_MAX, 8));
        assert!(feed.state.tasks.iter().skip(1).all(|task| task.title.chars().count() == TASK_TITLE_MAX && task.to.len() == MEMBERS_MAX));

        // A snapshot from a service that holds no bound is held to them here.
        let mut large = snapshot();
        large.peers = (0..200).map(|n| Peer { id: format!("p{n}"), name: "n".repeat(300), seen_ms: n, ..Peer::default() }).collect();
        large.members = (0..100).map(|n| Member { n, id: format!("m{n}"), verdict: Some(VerdictView { judge: "j".repeat(300), ..verdict() }), ..Member::default() }).collect();
        large.members[0].verdict.as_mut().unwrap().reason = Text { text: "r".repeat(VERDICT_REASON_MAX + 5), bytes: VERDICT_REASON_MAX as u64 + 5, cut: false };
        large.members[1].verdict.as_mut().unwrap().reason = Text { text: "r".repeat(1_055), bytes: 1_055, cut: false };
        large.this.judgment = Some(Box::new(VerdictView { reason: Text { text: "r".repeat(VERDICT_REASON_MAX + 3), bytes: VERDICT_REASON_MAX as u64 + 3, cut: false }, ..verdict() }));
        large.charter = Text { text: "c".repeat(CHARTER_MAX + 1), bytes: CHARTER_MAX as u64 + 1, cut: false };
        large.note = Text { text: "n".repeat(REASON_MAX + 1), bytes: REASON_MAX as u64 + 1, cut: false };
        large.epoch.as_mut().unwrap().goal = Text { text: "g".repeat(GOAL_MAX * 2), bytes: GOAL_MAX as u64 * 2, cut: false };
        large.epoch.as_mut().unwrap().order = (0..100).collect();
        large.epoch.as_mut().unwrap().ledger = Some(LedgerLine { refused: Text { text: "r".repeat(REASON_MAX + 9), bytes: REASON_MAX as u64 + 9, cut: false }, digest: "d".repeat(300), ..LedgerLine::default() });
        large.this.lost = "l".repeat(300);
        large.frame.kinds = (0..500).map(|n| FrameKind { n, name: "k".repeat(100), meaning: "m".repeat(1_000), ..FrameKind::default() }).collect();
        large.frame.terms = (0..500).map(|_| FrameTerm { name: "t".repeat(100), ..FrameTerm::default() }).collect();
        large.invitations[0].verdict.as_mut().unwrap().lines = (0..40).map(|_| Text { text: "l".repeat(900), bytes: 900, cut: false }).collect();
        large.invitations[0].why = "w".repeat(REASON_MAX * 2);
        large.invitations[0].address = "a".repeat(300);
        large.can = (0..40).map(|n| format!("act{n}")).collect();
        let mut feed = Feed::default();
        feed.apply(SwarmMsg::Snapshot(Box::new(large)));
        let state = &feed.state;
        assert_eq!((state.peers.len(), state.members.len(), state.frame.kinds.len(), state.frame.terms.len(), state.can.len()), (PEERS_MAX, MEMBERS_MAX, KINDS_MAX, TERMS_MAX, CAN_MAX));
        assert!(state.peers.iter().all(|peer| peer.name.chars().count() == NAME_MAX && peer.seen_ms >= 200 - PEERS_MAX as u64), "the machines heard last stay");
        let ledger = state.epoch.as_ref().unwrap().ledger.as_ref().unwrap();
        assert_eq!((ledger.refused.text.len(), ledger.refused.cut, ledger.digest.len(), state.this.lost.len()), (REASON_MAX, true, NAME_MAX, NAME_MAX));
        assert!(state.members.iter().all(|member| member.verdict.as_ref().unwrap().judge.len() == NAME_MAX));
        // A judge's reason is held to its bound, and one of a judge's usual length is whole.
        let reason = |n: usize| state.members[n].verdict.as_ref().unwrap().reason.clone();
        assert_eq!((reason(0).text.len(), reason(0).cut, reason(0).bytes), (VERDICT_REASON_MAX, true, VERDICT_REASON_MAX as u64 + 5));
        assert_eq!((reason(1).text.len(), reason(1).cut), (1_055, false));
        let own = state.this.judgment.as_ref().unwrap();
        assert_eq!((own.reason.text.len(), own.reason.cut), (VERDICT_REASON_MAX, true), "this instance's own judgment is held too");
        assert_eq!((state.charter.text.len(), state.charter.cut, state.charter.bytes), (CHARTER_MAX, true, CHARTER_MAX as u64 + 1));
        assert_eq!((state.note.text.len(), state.note.cut), (REASON_MAX, true));
        let epoch = state.epoch.as_ref().unwrap();
        assert_eq!((epoch.goal.text.len(), epoch.order.len()), (GOAL_MAX, MEMBERS_MAX));
        assert!(state.frame.kinds.iter().all(|kind| kind.name.len() == TERM_MAX && kind.meaning.len() == MEANING_MAX));
        assert!(state.frame.terms.iter().all(|term| term.name.len() == TERM_MAX));
        let invitation = &state.invitations[0];
        assert_eq!((invitation.why.len(), invitation.address.len()), (REASON_MAX, NAME_MAX));
        let verdict = invitation.verdict.as_ref().unwrap();
        assert_eq!(verdict.lines.len(), SOUL_LINES_MAX);
        assert!(verdict.lines.iter().all(|line| line.text.len() == SOUL_LINE_MAX && line.cut));
    }

    /// What the page shows as a whole: for every phase of a feed that
    /// answers, and for every word the machine has for a service that
    /// does not.
    #[test]
    fn the_pages_view_is_of_the_feeds_phase_and_of_the_machines_word_while_nothing_answers() {
        assert_eq!(view_of(None), View::Connecting, "no word of the feed yet");
        let words = [
            ("", View::Connecting),
            ("starting", View::Connecting),
            ("running", View::Connecting),
            ("off", View::Off),
            ("disabled", View::Off),
            ("halted", View::Down),
            ("unavailable", View::Down),
            ("a word of a later release", View::Connecting),
        ];
        for (service, view) in words {
            let mut feed = Feed::default();
            feed.apply(offline(service));
            assert_eq!(view_of(Some(&feed)), view, "{service:?}");
            // Also after it had answered: what it said then is not believed now.
            let mut feed = live();
            feed.apply(offline(service));
            assert_eq!(view_of(Some(&feed)), view, "{service:?} after it answered");
        }
        let table = [
            (Phase::Off, View::Off),
            (Phase::Starting, View::Connecting),
            (Phase::Idle, View::Open),
            (Phase::Forming, View::Forming),
            (Phase::Invited, View::Invited),
            (Phase::Running, View::Epoch),
            (Phase::Paused, View::Epoch),
            (Phase::Suspended, View::Epoch),
            (Phase::Ended, View::Ended),
        ];
        for (phase, view) in table {
            let mut feed = live();
            feed.state.phase = phase;
            assert_eq!(view_of(Some(&feed)), view, "{phase:?}: a feed that answers is believed");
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
        // A number is a leader's to give, and one that has no place after
        // the built-in kinds is no number: the sum wrapped to a built-in
        // kind's look, and where sums are checked it ended the feed's task
        // (the second look at the swarm, 2026-12-17).
        assert_eq!(kind_number("yield", Some(u32::MAX - 7)), Some(u32::MAX));
        for past in [u32::MAX - 6, u32::MAX - 1, u32::MAX] {
            assert_eq!(kind_number("yield", Some(past)), None, "{past}");
        }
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

        // On the page a look is two classes, and thirty pairs come before one repeats.
        assert_eq!(kind_classes(Some(0)), ("k0".to_string(), "m-dot"));
        assert_eq!(kind_classes(Some(4)), ("k4".to_string(), "m-dot"));
        assert_eq!(kind_classes(Some(8)), ("k3".to_string(), "m-ring"));
        assert_eq!(kind_classes(Some(29)), ("k4".to_string(), "m-bar"));
        assert_eq!(kind_classes(None), ("kx".to_string(), "m-hollow"));
        let classes: std::collections::BTreeSet<_> = (0..30).map(|n| kind_classes(Some(n))).collect();
        assert_eq!(classes.len(), 30);
    }
}
