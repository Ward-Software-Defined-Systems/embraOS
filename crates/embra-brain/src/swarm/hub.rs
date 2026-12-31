//! The hub: the one place in the brain that holds the swarm's state.
//!
//! The loop that talks to the swarm service folds what it is told into the
//! hub; the tools, the runner and `/swarm` read it and ask the service
//! through it. The hub's own state is under one lock that is never held
//! across an await; what waits (a swarm turn for work, `swarm_await` for
//! an answer) waits on the hub's stir and looks again.
//!
//! One hub a brain, installed once ([`install`]); a brain without one (a
//! test, a development run before the loop starts) has no swarm, and every
//! tool says so.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use embra_boot::swarm::Status;
use embra_common::proto::swarm as wire;
use embra_swarm::frame as rules;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use super::budget::HourlyBudget;
use super::charter::sha256_of;
use super::clearance::Checked;
use super::texts::{self, End};
use super::view::{Asked, View};
use super::{MsgId, Off, Pause, Place, Role, Standing, frame, kinds, standing_of};
use embra_tools_core::swarm as page;
use embra_tools_core::swarm_page::store_fault_word;

/// The swarm service, as the brain asks it. The loop's implementation is
/// the gRPC client on loopback; a test has its own.
#[async_trait::async_trait]
pub(crate) trait Link: Send + Sync {
    /// One message of the work.
    async fn send(&self, request: wire::SendRequest) -> Result<wire::SendReply, String>;
    /// An act of the operator's, or of the leader's intelligence.
    async fn control(&self, request: wire::ControlRequest) -> Result<wire::ControlReply, String>;
    /// Entries of the epoch's logs, whole.
    async fn read(&self, request: wire::ReadRequest) -> Result<wire::ReadReply, String>;
    /// The epoch's ledger: a record to write, records to read, where it
    /// stands, a sealed one granted or fetched.
    async fn ledger(&self, ask: wire::LedgerAsk) -> Result<wire::LedgerAnswer, String>;
    /// Says something on the brain's stream to the service: what it is,
    /// what it does, what it took. `false` when the stream is down.
    fn tell(&self, up: wire::BrainUp) -> bool;
}

/// One message of the work that the service handed over for this instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Arrival {
    pub id: MsgId,
    pub kind: String,
    pub from: u32,
    pub from_name: String,
    pub to: Vec<u32>,
    pub re: Option<MsgId>,
    pub body: String,
    /// The frame it was written under.
    pub frame_version: u32,
    /// Its author's clock; 0 for none.
    pub at_ms: u64,
}

impl Arrival {
    pub(crate) fn of(delivery: wire::Delivery) -> Option<Self> {
        let at = delivery.at?;
        let body = delivery.body?;
        Some(Arrival {
            id: MsgId::of(&at),
            kind: body.kind,
            from: body.author,
            from_name: delivery.author,
            to: body.to,
            re: body.re.as_ref().map(MsgId::of),
            body: String::from_utf8_lossy(&body.payload).into_owned(),
            frame_version: body.frame_version,
            at_ms: body.wall_ms,
        })
    }
}

/// Where the brain's consoles are while it works in an epoch: the epoch,
/// and the session its turns are saved in. The brain is seated once its
/// consoles are in that session, and no swarm turn runs before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seat {
    /// The epoch's id as it is shown.
    pub epoch: String,
    pub session: String,
    /// The epoch's sessions before this one, in order, without one its
    /// operator deleted: the turns saved in them are not in the model's
    /// view, and the turns in this one say where they are. Empty in the
    /// epoch's first.
    pub before: Vec<String>,
}

/// An epoch its operator asked to form here. Its frame is drafted first,
/// in a turn of the intelligence's; the machines are called after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kickoff {
    pub name: String,
    pub goal: String,
    pub bound: u32,
}

/// A charter the soul is to be asked about.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToJudge {
    pub before: wire::CharterBefore,
    /// Its operator asked for it (`/swarm accept`); else it is the
    /// service's word alone that brought it here.
    pub on_a_word: bool,
}

/// One message this instance's intelligence sent in the running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sent {
    pub id: MsgId,
    /// The message it answers.
    pub re: Option<MsgId>,
    pub kind: String,
}

/// How many acknowledged arrivals are kept for an answer that is waited
/// for after it came.
const KEPT_MAX: usize = 64;

/// What `swarm_status` shows of one message at most, in characters; the
/// whole text is read by its id.
pub(crate) const LISTED_SHOWN: usize = 2048;
/// How much of a kind: the frame's rules bound the kinds it declares, and an
/// entry that is refused may name any other.
const KIND_SHOWN: usize = 64;
/// One message read whole: what a tool result holds of it at most.
pub(crate) const WHOLE_SHOWN: usize = 256 << 10;

struct Inner {
    /// embrad's record of the service; `None` on a machine without embrad.
    status: Option<Status>,
    /// What the service last said; `None` while the brain's stream is down.
    view: Option<View>,
    link: Option<Arc<dyn Link>>,
    /// This instance's operator paused its swarm turns.
    paused_here: bool,
    /// The epoch this instance was last said to be in, while its work went
    /// on or was paused: what the brain still knows of it while the service
    /// does not answer.
    last_place: Option<Place>,
    /// Where the brain's consoles are, while it works in an epoch.
    seat: Option<Seat>,
    /// A turn runs on this instance, whoever started it: what its peers
    /// are told its intelligence is doing.
    in_turn: bool,
    /// The swarm turns in a row whose model call failed, none completed
    /// since (`Hub::call_ended`).
    failed_calls: u32,
    /// Handed over and not acknowledged, oldest first. The service hands no
    /// more than a bounded lot of it at once (`embra-swarmd`'s `hand_owed`),
    /// and who looks at it is given it without a copy.
    owed: Vec<Arc<Arrival>>,
    /// How many wait at the service behind them, as it said last: messages
    /// no swarm turn is started for, and the others.
    behind: [usize; 2],
    /// Read by the running turn through `swarm_await`: acknowledged when
    /// that turn is saved.
    read: BTreeSet<MsgId>,
    /// The newest arrivals that were acknowledged.
    kept: VecDeque<Arc<Arrival>>,
    /// What was acknowledged in this epoch: one handed over again is
    /// acknowledged again and owed nothing, since the service did not hear
    /// the first.
    acked: BTreeSet<MsgId>,
    /// Acknowledgements the stream was down for, told once it is up.
    unsent: Vec<MsgId>,
    /// What the running turn's block carries: a wait in the turn does not
    /// return it as news.
    carried: BTreeSet<MsgId>,
    /// The epoch whose arrivals are held, by its id; empty while none is
    /// named.
    arrivals_of: Vec<u8>,
    budget: HourlyBudget,
    /// The machines named for the epoch that is formed next.
    invites: Vec<String>,
    /// The frame the intelligence drafted for the epoch that is being
    /// formed here; `Some` only while a draft is taken.
    drafted: Option<Option<wire::Frame>>,
    /// What this instance's intelligence sent in the running turn.
    sent: Vec<Sent>,
    /// The calls the running swarm turn may cite, as the turn loop last
    /// counted them before a `swarm_send` of the turn ran
    /// (`cited::Calls`); none outside a swarm turn.
    cites: Option<Arc<super::cited::Calls>>,
    /// The call ids this instance's intelligence cited in the epoch that a
    /// check found unknown: they stay so whatever repeats them, in the
    /// session a roll opens as well. In memory, for as long as the epoch.
    made_up: BTreeSet<String>,
    /// Its operator asked for the epoch's session to go on in a new one
    /// now (`/swarm roll now`): the runner does it between two turns, once.
    /// It ends with the epoch.
    roll_asked: bool,
    /// The one message the running swarm turn was started for, where it
    /// was started for one (a member's work): an answer the intelligence
    /// sends itself without naming what it answers is taken to answer it
    /// (`tools::swarm::send`). None in any other turn.
    turn_work: Option<MsgId>,
    /// Whom a message waited for was for, read from the service where it
    /// is older than the entries the view keeps.
    asked_to: BTreeMap<MsgId, Vec<u32>>,
    /// The frame the running swarm turn was told: the one its block showed,
    /// or the one a notice told it since (`frame_news`). Set where the
    /// runner writes the block, taken when the turn is over.
    turn_frame: Option<wire::Frame>,
    /// An epoch that is to be formed here, whose frame is not drafted yet.
    kickoff: Option<Kickoff>,
    /// Since when an epoch is formed here (wall clock, ms): from the kickoff
    /// taken until the service is handed it, or nothing was formed. The
    /// service is told, for the page.
    forming: Option<u64>,
    /// A charter that is before this instance's soul, and not judged yet.
    to_judge: Option<ToJudge>,
    /// The machines of which a charter was put to this instance's soul by
    /// itself since its operator's last word on that machine, each with
    /// whether the consoles were told that its next one waits for one.
    asked_by_itself: BTreeMap<Vec<u8>, bool>,
    /// How often the list of paired machines was changed by the operator:
    /// the service is handed the list again when it was.
    known_changed: u64,
    /// The end this instance's intelligence declared was not written: why,
    /// in the service's sentence, until a turn told the intelligence; and
    /// which refusal it is, counted, so that the same sentence a second
    /// time is a second refusal.
    close_refused: Option<(u64, String)>,
    /// What the service's line of the epoch last said of a refused close.
    close_refused_said: String,
    close_refusals: u64,
    /// The soul's judgment of the charter before this instance: the
    /// charter's SHA-256 in hex, and what became of asking.
    clearance: Option<(String, Checked)>,
    /// The epoch the brain's open session goes on in, by its id as shown:
    /// the newest session of an epoch whose end the brain has not seen to.
    /// The service is told it (`BrainHello.epoch_open`).
    open: Option<String>,
    /// An epoch its operator put away here (`/swarm dismiss`), and how: the
    /// runner closes its sessions that are still open.
    put_away: Option<(String, End)>,
    /// What the saved blocks of the swarm turns in an epoch's session show
    /// the model, which reads every turn as it was sent
    /// (`brain::Message::sent`).
    shown: Shown,
}

impl Inner {
    /// What the service says of what this instance is in and what is before
    /// it. `None` while it says nothing: its stream is down, or it is
    /// starting. A service that starts holds what its store does, and says
    /// so once its node is up.
    fn said(&self) -> Option<&View> {
        self.view.as_ref().filter(|view| view.phase != wire::Phase::Starting)
    }
}

/// What the blocks of the swarm turns saved in one session of an epoch in
/// this start of the brain show the model already: the version of the frame
/// the last of them showed, and the messages they listed or carried. A block
/// shows the frame whole where its version is another, lists what no block
/// listed, and names the epoch's sessions before this one where no block
/// was shown (`grpc_service::swarm::told`). By session: the model reads
/// the turns of the session it is in, and an epoch that goes on in a new one
/// (`epoch-<id>-2`) holds nothing there yet. In memory: the first block
/// after a start, or in another session, shows everything; one whose turn is
/// not saved moves nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Shown {
    /// The session, by its name; empty for none.
    pub session: String,
    pub frame: Option<u64>,
    pub listed: BTreeSet<MsgId>,
}

/// What one block showed: the session it was sent in, the frame's version
/// where it showed one, and the messages it listed or carried.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Shows {
    pub session: String,
    pub frame: Option<u64>,
    pub listed: Vec<MsgId>,
}

pub(crate) struct Hub {
    inner: Mutex<Inner>,
    standing: watch::Sender<Standing>,
    /// Stirred when something arrived or the standing moved.
    stir: Notify,
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

/// The brain's hub, once the swarm's loop was started.
pub(crate) fn hub() -> Option<Arc<Hub>> {
    HUB.get().cloned()
}

/// Makes `hub` the brain's. A second call keeps the first.
pub(crate) fn install(hub: Arc<Hub>) {
    let _ = HUB.set(hub);
}

/// What a wait for answers came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waited {
    pub arrived: Vec<Answered>,
    pub waiting_for: Vec<Owing>,
    pub timed_out: bool,
}

/// What `swarm_await` says of an answer the running turn has already.
pub(crate) const SEEN_IN_BLOCK: &str = "in this turn's block";
pub(crate) const SEEN_IN_TURN: &str = "returned by an earlier wait of this turn";
pub(crate) const SEEN_BEFORE: &str = "read by an earlier turn";

/// A message a wait returns, and whether the running turn has it already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answered {
    pub arrival: Arrival,
    /// One of the `SEEN_*` words when the turn has it already.
    pub seen: Option<&'static str>,
}

/// A message a wait is for that not every member it asked has answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owing {
    pub id: MsgId,
    /// The members it asked that have not answered it, by name; one that is
    /// no member any more is said so. `None` for a message that is not
    /// among the entries kept, which one answer answers.
    pub from: Option<Vec<String>>,
    /// The wait goes on for it: a member it asked can still answer, or,
    /// for a message not among the entries kept, nobody has.
    pub waits: bool,
}

impl Hub {
    pub(crate) fn new() -> Arc<Self> {
        let (standing, _) = watch::channel(Standing::Off(Off::Away("the swarm service does not answer".to_string())));
        Arc::new(Hub {
            inner: Mutex::new(Inner {
                status: None,
                view: None,
                link: None,
                paused_here: false,
                last_place: None,
                seat: None,
                in_turn: false,
                failed_calls: 0,
                owed: Vec::new(),
                behind: [0; 2],
                read: BTreeSet::new(),
                kept: VecDeque::new(),
                acked: BTreeSet::new(),
                unsent: Vec::new(),
                asked_to: BTreeMap::new(),
                carried: BTreeSet::new(),
                cites: None,
                made_up: BTreeSet::new(),
                turn_work: None,
                roll_asked: false,
                arrivals_of: Vec::new(),
                budget: HourlyBudget::new(0),
                invites: Vec::new(),
                drafted: None,
                sent: Vec::new(),
                turn_frame: None,
                kickoff: None,
                forming: None,
                to_judge: None,
                asked_by_itself: BTreeMap::new(),
                known_changed: 0,
                close_refused: None,
                close_refused_said: String::new(),
                close_refusals: 0,
                clearance: None,
                open: None,
                put_away: None,
                shown: Shown::default(),
            }),
            standing,
            stir: Notify::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Says the standing again after something it rests on moved, and
    /// stirs whoever waits.
    fn moved(&self, inner: &mut Inner) {
        // The service's word that this instance is in no epoch that goes
        // on ends what the brain kept of one: the epoch, and its operator's
        // pause of it. A service that does not answer, or is starting,
        // says no such thing.
        if inner.view.as_ref().is_some_and(|view| matches!(view.phase, wire::Phase::Idle | wire::Phase::Forming | wire::Phase::Invited | wire::Phase::Ended)) {
            inner.last_place = None;
            inner.paused_here = false;
            // Nor does the count of its swarm turns' failed calls outlive
            // the epoch: left standing, a brain that failed twice at the
            // end of one epoch said itself unable from the first moment of
            // the next, and its lead passed before a turn of its own ran.
            inner.failed_calls = 0;
            // What its operator asked of the epoch's session was asked of
            // that epoch's.
            inner.roll_asked = false;
        }
        // What was handed over is its epoch's work. Once the service says
        // that the epoch is over, what arrived and never ran is nobody's
        // work any more; once it says that this instance is in no epoch,
        // or names another one, nothing of the epoch before is at hand.
        // Left here, a task that waited at the bound of an epoch that was
        // voided was read in the first swarm turn of the next epoch, as
        // that epoch's (found on three machines).
        let named = inner.view.as_ref().and_then(|view| view.epoch.as_ref()).map(|epoch| epoch.id.clone()).filter(|id| !id.is_empty());
        let another = named.as_ref().is_some_and(|id| !inner.arrivals_of.is_empty() && *id != inner.arrivals_of);
        match inner.view.as_ref().map(|view| view.phase) {
            Some(wire::Phase::Idle | wire::Phase::Forming | wire::Phase::Invited) => {
                inner.owed.clear();
                inner.behind = [0; 2];
                inner.read.clear();
                inner.kept.clear();
                inner.acked.clear();
                inner.unsent.clear();
                inner.carried.clear();
                inner.sent.clear();
                inner.arrivals_of.clear();
                inner.asked_to.clear();
                inner.made_up.clear();
            }
            Some(_) if another => {
                inner.owed.clear();
                inner.behind = [0; 2];
                inner.read.clear();
                inner.kept.clear();
                inner.acked.clear();
                inner.unsent.clear();
                inner.carried.clear();
                inner.sent.clear();
                inner.asked_to.clear();
                inner.made_up.clear();
            }
            Some(wire::Phase::Ended) => {
                inner.owed.clear();
                inner.behind = [0; 2];
                inner.read.clear();
            }
            _ => {}
        }
        if let Some(id) = named {
            inner.arrivals_of = id;
        }
        // A judgment is of the charter that is before this instance: once
        // the service says none is, there is nothing to judge or to answer.
        // A stream that is down says nothing of it, and neither does a
        // service that is starting. What came of asking the soul meanwhile
        // is kept then: it can have taken a native model minutes, and the
        // service is told once it is back.
        if inner.said().is_some_and(|view| !matches!(view.phase, wire::Phase::Forming | wire::Phase::Invited)) {
            inner.to_judge = None;
            inner.clearance = None;
        }
        let standing = standing_of(inner.status.as_ref(), inner.view.as_ref().map(View::said), inner.paused_here);
        if let Standing::Running(place) | Standing::Paused(place, _) = &standing {
            inner.last_place = Some(place.clone());
        }
        if let Some(epoch) = inner.view.as_ref().and_then(|view| view.epoch.as_ref()) {
            inner.budget.set_max(epoch.bound);
        }
        self.standing.send_if_modified(|held| {
            let changed = *held != standing;
            if changed {
                *held = standing;
            }
            changed
        });
        self.stir.notify_waiters();
    }

    pub(crate) fn standing(&self) -> Standing {
        self.standing.borrow().clone()
    }

    /// What the saved blocks of the swarm turns in `session` show the model
    /// already; nothing for another session.
    pub(crate) fn shown(&self, session: &str) -> Shown {
        let inner = self.lock();
        if inner.shown.session == session { inner.shown.clone() } else { Shown::default() }
    }

    /// A block's turn is saved: what it showed is in the model's view from
    /// now on. A block in another session starts over; the messages listed
    /// are kept while the view keeps them, which a later block could list.
    pub(crate) fn note_shown(&self, shows: &Shows) {
        let mut inner = self.lock();
        if inner.shown.session != shows.session {
            inner.shown = Shown { session: shows.session.clone(), ..Shown::default() };
        }
        if shows.frame.is_some() {
            inner.shown.frame = shows.frame;
        }
        inner.shown.listed.extend(shows.listed.iter().copied());
        let Inner { view, shown, .. } = &mut *inner;
        if let Some(view) = view.as_ref() {
            shown.listed.retain(|id| view.entry(*id).is_some());
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Standing> {
        self.standing.subscribe()
    }

    /// Waits until the hub is stirred. Whoever waits looks first, then
    /// waits, then looks again: a stir between the look and the wait is
    /// not lost, since the waiter is registered before it looks
    /// ([`Self::stirred`]).
    pub(crate) fn stirred(&self) -> tokio::sync::futures::Notified<'_> {
        self.stir.notified()
    }

    // ----- what embrad and the service say

    /// embrad's record of the service, as the loop last read it.
    pub(crate) fn set_status(&self, status: Option<Status>) {
        let mut inner = self.lock();
        if inner.status != status {
            inner.status = status;
            self.moved(&mut inner);
        }
    }

    /// The operator's own pause of this instance's swarm turns.
    pub(crate) fn set_paused_here(&self, paused: bool) {
        let mut inner = self.lock();
        if inner.paused_here != paused {
            inner.paused_here = paused;
            self.moved(&mut inner);
        }
    }

    pub(crate) fn paused_here(&self) -> bool {
        self.lock().paused_here
    }

    /// The epoch this instance was last said to be in while its work went
    /// on or was paused. It outlasts the service's silence, and ends with
    /// the service's word that the epoch is over or that there is none.
    pub(crate) fn kept(&self) -> Option<Place> {
        self.lock().last_place.clone()
    }

    /// The brain's consoles are in the epoch's session, or are not any
    /// more: swarm turns run only while they are.
    pub(crate) fn set_seat(&self, seat: Option<Seat>) {
        let mut inner = self.lock();
        if inner.seat != seat {
            inner.seat = seat;
            self.stir.notify_waiters();
        }
    }

    pub(crate) fn seat(&self) -> Option<Seat> {
        self.lock().seat.clone()
    }

    /// A turn began or ended on this instance.
    pub(crate) fn set_in_turn(&self, in_turn: bool) {
        let mut inner = self.lock();
        if inner.in_turn != in_turn {
            inner.in_turn = in_turn;
            self.stir.notify_waiters();
        }
    }

    pub(crate) fn in_turn(&self) -> bool {
        self.lock().in_turn
    }

    /// How a swarm turn's model call ended. One that failed counts, one that
    /// completed counts again from nothing: after [`CALLS_FAILED_AWAY`] in a
    /// row this brain says on its stream that it does not answer, though it
    /// is attached, until a call completes. The members then find it
    /// unable, and the lead of a leader so placed passes (the swarm
    /// tracker's #60: a leader whose provider refused every call was able on
    /// every machine).
    pub(crate) fn call_ended(&self, failed: bool) {
        let mut inner = self.lock();
        let before = inner.failed_calls >= CALLS_FAILED_AWAY;
        inner.failed_calls = if failed { inner.failed_calls.saturating_add(1) } else { 0 };
        if (inner.failed_calls >= CALLS_FAILED_AWAY) != before {
            self.stir.notify_waiters();
        }
    }

    /// The swarm turns' model calls failed [`CALLS_FAILED_AWAY`] times in a
    /// row, and none completed since.
    pub(crate) fn not_answering(&self) -> bool {
        self.lock().failed_calls >= CALLS_FAILED_AWAY
    }

    /// The epoch the brain's open session goes on in, or none. The link
    /// says it to the service again when it changes.
    pub(crate) fn set_open(&self, open: Option<String>) {
        let mut inner = self.lock();
        if inner.open != open {
            inner.open = open;
            self.stir.notify_waiters();
        }
    }

    pub(crate) fn open(&self) -> Option<String> {
        self.lock().open.clone()
    }

    /// The epoch the brain's open session goes on in, when the service says
    /// that it holds nothing of it and is in no epoch: its swarm directory
    /// was lost on this machine. A member of the epoch hands it back.
    pub(crate) fn lost(&self) -> Option<String> {
        let inner = self.lock();
        let open = inner.open.as_ref()?;
        let view = inner.view.as_ref()?;
        let named = !view.this.lost_epoch.is_empty() && super::epoch_id(&view.this.lost_epoch) == *open;
        (view.phase == wire::Phase::Idle && named).then(|| open.clone())
    }

    /// Why the epoch the service holds was not taken up at its start (it is
    /// of another build than this machine's, or its CA key is not this
    /// machine's): the service is in no epoch and holds that one apart
    /// until it is put away (`/swarm dismiss`) or another is begun here.
    pub(crate) fn held_apart(&self) -> Option<String> {
        let inner = self.lock();
        let view = inner.view.as_ref()?;
        (view.phase == wire::Phase::Idle && !view.this.not_taken_up.is_empty()).then(|| view.this.not_taken_up.clone())
    }

    /// Why the service cannot store what it is handed now, in its own
    /// words: what this instance writes waits here until it can.
    pub(crate) fn store_fault(&self) -> Option<String> {
        let inner = self.lock();
        inner.view.as_ref().map(|view| view.this.store_fault.clone()).filter(|why| !why.is_empty())
    }

    /// The epoch the service took back after its swarm directory was lost:
    /// the name of the member that handed it, and whether the own log is
    /// read back yet.
    pub(crate) fn taken_back(&self) -> Option<(String, bool)> {
        let inner = self.lock();
        let view = inner.view.as_ref()?;
        let taken = view.epoch.as_ref()?.taken_back?;
        let from = view.members.iter().find(|row| row.member == taken.from).map_or_else(|| format!("member {}", taken.from), |row| row.name.clone());
        Some((from, taken.whole))
    }

    /// The service reads its own log back: it writes nothing, and no swarm
    /// turn runs here.
    pub(crate) fn reading(&self) -> bool {
        self.taken_back().is_some_and(|(_, whole)| !whole)
    }

    /// Its operator put an epoch away here: the runner closes the epoch's
    /// sessions that are still open, as `how` says.
    pub(crate) fn put_away(&self, epoch: String, how: End) {
        self.lock().put_away = Some((epoch, how));
        self.stir.notify_waiters();
    }

    pub(crate) fn take_put_away(&self) -> Option<(String, End)> {
        self.lock().put_away.take()
    }

    /// The brain's stream to the service is up. What was acknowledged
    /// while it was down is told now.
    pub(crate) fn up(&self, link: Arc<dyn Link>) {
        let mut inner = self.lock();
        let unsent = std::mem::take(&mut inner.unsent);
        inner.unsent = unsent.into_iter().filter(|id| !link.tell(ack_of(*id))).collect();
        inner.link = Some(link);
    }

    /// The stream is down: nothing the service said holds any more, and
    /// what it handed over will be handed over again. What the running
    /// turn read stays read: it is acknowledged when the turn is saved.
    pub(crate) fn down(&self) {
        let mut inner = self.lock();
        inner.link = None;
        inner.view = None;
        inner.owed.clear();
        self.moved(&mut inner);
    }

    /// One message of the service's on the brain's stream. What it asks of
    /// the brain beyond the hub's own state is handed back.
    pub(crate) fn told(&self, down: wire::BrainDown) -> Option<Asked> {
        let mut inner = self.lock();
        let asked = match down.down? {
            wire::brain_down::Down::Snapshot(snapshot) => {
                let view = View::of(snapshot);
                // The service announces a charter once, as it comes: one
                // that waits here with nothing said of it is read of in the
                // snapshot alone.
                let asked = view.unjudged().map(Asked::Judge);
                inner.view = Some(view);
                // What waits there is said again after it.
                inner.behind = [0; 2];
                asked
            }
            wire::brain_down::Down::Event(event) => inner.view.as_mut().and_then(|view| view.apply(event)),
            wire::brain_down::Down::Waiting(waiting) => {
                inner.behind = [waiting.others as usize, waiting.work as usize];
                None
            }
            wire::brain_down::Down::Delivery(delivery) => {
                if let Some(arrival) = Arrival::of(delivery) {
                    if inner.acked.contains(&arrival.id) {
                        // Acknowledged here and handed over again: the
                        // service did not hear it. It is told again, and
                        // nothing is owed.
                        Self::tell_ack(&mut inner, arrival.id);
                    } else if !inner.owed.iter().any(|held| held.id == arrival.id) {
                        inner.owed.push(Arc::new(arrival));
                    }
                }
                None
            }
            wire::brain_down::Down::Withdrawn(at) => {
                let id = MsgId::of(&at);
                inner.owed.retain(|held| held.id != id);
                inner.read.remove(&id);
                None
            }
        };
        Self::note_close(&mut inner);
        self.moved(&mut inner);
        asked
    }

    /// The service's line of the epoch says why a close was refused, at
    /// the instance that leads. A sentence that is new is kept for its
    /// intelligence until a turn told it, whether the epoch's work is
    /// paused or goes on: no majority may have held the close's pause,
    /// and an operator's resume before the turn would leave the
    /// intelligence believing the end it declared was written. One the
    /// line says no more (another close began) is told no more, and
    /// neither is one of an epoch that ended. The line keeps the sentence
    /// after a resume, and it is no new refusal then.
    fn note_close(inner: &mut Inner) {
        let Some(view) = &inner.view else { return };
        let said = match view.role() {
            Role::Leader => view.epoch.as_ref().and_then(|epoch| epoch.ledger.as_ref()).map(|ledger| ledger.refused.clone()).unwrap_or_default(),
            Role::Member => String::new(),
        };
        if said != inner.close_refused_said {
            inner.close_refused = match said.is_empty() {
                true => None,
                false => {
                    inner.close_refusals += 1;
                    Some((inner.close_refusals, said.clone()))
                }
            };
            inner.close_refused_said = said;
        }
        if !matches!(view.phase, wire::Phase::Paused | wire::Phase::Running | wire::Phase::Suspended) {
            inner.close_refused = None;
        }
    }

    /// A close this instance's own word asked for that was refused, and
    /// that its intelligence was not told of yet: which one, and why.
    pub(crate) fn close_refused(&self) -> Option<(u64, String)> {
        self.lock().close_refused.clone()
    }

    /// A turn told the intelligence of the refused close `which`. One that
    /// came while the turn ran (the intelligence declared again in it) is
    /// still to be told.
    pub(crate) fn close_refused_told(&self, which: u64) {
        let mut inner = self.lock();
        if inner.close_refused.as_ref().is_some_and(|(kept, _)| *kept == which) {
            inner.close_refused = None;
        }
    }

    /// The service's word, read under the lock.
    pub(crate) fn with_view<R>(&self, read: impl FnOnce(&View) -> R) -> Option<R> {
        self.lock().view.as_ref().map(read)
    }

    /// Whether the service says nothing of what is before this instance
    /// ([`Inner::said`]).
    pub(crate) fn is_silent(&self) -> bool {
        self.lock().said().is_none()
    }

    pub(crate) fn link(&self) -> Option<Arc<dyn Link>> {
        self.lock().link.clone()
    }

    // ----- the bound

    /// The swarm turns counted within the last hour, and the bound.
    pub(crate) fn turns(&self, now: Instant) -> (u32, u32) {
        let mut inner = self.lock();
        (inner.budget.used(now), inner.budget.max())
    }

    /// Counts a swarm turn that starts now, when the hour has room.
    pub(crate) fn take_turn(&self, now: Instant) -> bool {
        let mut inner = self.lock();
        let allowed = inner.budget.take(now);
        if allowed {
            let used = inner.budget.used(now);
            let max = inner.budget.max();
            let ep = inner
                .seat
                .as_ref()
                .map(|s| s.epoch.clone())
                .unwrap_or_default();
            drop(inner);
            crate::qnm::emit_collective_budget(&ep, used, max);
        }
        allowed
    }

    /// When the next swarm turn may start; `None` when one may now.
    pub(crate) fn next_slot(&self, now: Instant) -> Option<Instant> {
        self.lock().budget.next_free(now)
    }

    // ----- what arrived

    /// What was handed over and is not acknowledged, oldest first.
    pub(crate) fn owed(&self) -> Vec<Arc<Arrival>> {
        self.lock().owed.clone()
    }

    /// How many wait at the service behind them: messages no swarm turn is
    /// started for, and the others. It hands them over as what is here is
    /// acknowledged.
    pub(crate) fn behind(&self) -> [usize; 2] {
        self.lock().behind
    }

    /// The brain took these: the service is told, and they are owed no
    /// more. The newest stay at hand for an answer that is asked about
    /// after it came.
    pub(crate) fn ack(&self, ids: &[MsgId]) {
        Self::take(&mut self.lock(), ids, false);
    }

    /// Takes `ids`: what is owed of them is owed no more, and the service
    /// is told of each the brain was handed, once, and again for one it was
    /// handed again. `read`: the running turn read them through
    /// `swarm_await`, so they were handed over here even when the stream
    /// dropped since and the service has not handed them over again yet.
    fn take(inner: &mut Inner, ids: &[MsgId], read: bool) {
        for id in ids {
            let owed = inner.owed.iter().position(|held| held.id == *id);
            if let Some(at) = owed {
                let arrival = inner.owed.remove(at);
                inner.kept.push_back(arrival);
                if inner.kept.len() > KEPT_MAX {
                    inner.kept.pop_front();
                }
            }
            let read = inner.read.remove(id) || read;
            if owed.is_none() && !read {
                continue;
            }
            if inner.acked.insert(*id) || owed.is_some() {
                Self::tell_ack(inner, *id);
            }
        }
    }

    /// Tells the service that the brain took `id`; kept to be told when the
    /// stream is up again if it is down.
    fn tell_ack(inner: &mut Inner, id: MsgId) {
        let told = inner.link.as_ref().is_some_and(|link| link.tell(ack_of(id)));
        if !told && !inner.unsent.contains(&id) {
            inner.unsent.push(id);
        }
    }

    /// The running turn's block carries these arrivals: a wait in the turn
    /// does not return them as news, and says so of an answer among them.
    pub(crate) fn turn_carries(&self, ids: &[MsgId]) {
        self.lock().carried = ids.iter().copied().collect();
    }

    /// A turn is over. What it read through `swarm_await` is acknowledged
    /// when it was saved, and is read again by a later turn when it was
    /// not; what it sent is forgotten either way.
    pub(crate) fn turn_over(&self, saved: bool) {
        let mut inner = self.lock();
        inner.sent.clear();
        inner.carried.clear();
        inner.cites = None;
        inner.turn_work = None;
        let read: Vec<MsgId> = std::mem::take(&mut inner.read).into_iter().collect();
        if saved {
            Self::take(&mut inner, &read, true);
        }
    }

    /// The calls the running swarm turn may cite, before a tool of the
    /// turn sends a message of the intelligence's (`cited::Calls`).
    pub(crate) fn turn_cites(&self, calls: super::cited::Calls) {
        self.lock().cites = Some(Arc::new(calls));
    }

    /// What a message sent in the running swarm turn is held against; none
    /// in another turn.
    pub(crate) fn cites(&self) -> Option<Arc<super::cited::Calls>> {
        self.lock().cites.clone()
    }

    /// `ids` stood in a text of this instance's intelligence, which was the
    /// first to write them, and no call has them.
    pub(crate) fn are_made_up(&self, ids: &[String]) {
        self.lock().made_up.extend(ids.iter().cloned());
    }

    /// The ids the epoch's checks found unknown so far.
    pub(crate) fn made_up(&self) -> Vec<String> {
        self.lock().made_up.iter().cloned().collect()
    }

    /// This instance's operator asks for the epoch's session to go on in
    /// a new one now: the runner is stirred, and does it between two turns.
    pub(crate) fn ask_roll(&self) {
        self.lock().roll_asked = true;
        self.stir.notify_waiters();
    }

    /// Whether that is asked and not done yet.
    pub(crate) fn roll_asked(&self) -> bool {
        self.lock().roll_asked
    }

    /// It is done, or there was nothing to do: asked once, answered once.
    pub(crate) fn roll_answered(&self) {
        self.lock().roll_asked = false;
    }

    /// The message the swarm turn that starts now was started for, where
    /// it was started for one; none once it has ended.
    pub(crate) fn turn_works_on(&self, work: Option<MsgId>) {
        self.lock().turn_work = work;
    }

    /// The message the running swarm turn was started for; none in a turn
    /// that was started for no single message, and in no swarm turn.
    pub(crate) fn turn_work(&self) -> Option<MsgId> {
        self.lock().turn_work
    }

    /// What this instance's intelligence sent in the running turn.
    pub(crate) fn sent_in_turn(&self) -> Vec<Sent> {
        self.lock().sent.clone()
    }

    pub(crate) fn note_sent(&self, id: MsgId, re: Option<MsgId>, kind: &str) {
        self.lock().sent.push(Sent { id, re, kind: kind.to_string() });
    }

    /// A swarm turn begins, told `frame` in its block.
    pub(crate) fn turn_told(&self, frame: wire::Frame) {
        self.lock().turn_frame = Some(frame);
    }

    /// What a member's running swarm turn is told when the epoch's frame
    /// moved on since its block or its last notice: what changed, once a
    /// version. The tool dispatcher adds it to the turn's next tool result,
    /// whatever the tool. `None` on the leader, which writes the frame.
    pub(crate) fn frame_news(&self) -> Option<String> {
        let mut inner = self.lock();
        let inner = &mut *inner;
        let told = inner.turn_frame.as_ref()?;
        let view = inner.view.as_ref()?;
        if view.epoch.as_ref()?.leader == view.me() || view.frame.version <= told.version {
            return None;
        }
        let news = super::texts::frame_moved(told, &view.frame);
        inner.turn_frame = Some(view.frame.clone());
        Some(news)
    }

    /// The swarm turn is over and its frame forgotten: the version it was
    /// told last and the frame's version now, when the frame moved on after
    /// that on a member. Its answer then says so.
    pub(crate) fn turn_untold(&self) -> Option<(u32, u32)> {
        let mut inner = self.lock();
        let told = inner.turn_frame.take()?;
        let view = inner.view.as_ref()?;
        let now = view.frame.version;
        (view.epoch.as_ref()?.leader != view.me() && now > told.version).then_some((told.version, now))
    }

    /// The line the leader's intelligence reads at the head of its
    /// operator's own turn in the epoch's session: where the epoch stands,
    /// and the sessions before this one while no swarm turn's block is
    /// shown there ([`Shown`]). `None` on a member, and where no epoch's
    /// work goes on.
    pub(crate) fn leader_header(&self) -> Option<String> {
        let standing = self.standing();
        let place = standing.running().filter(|place| place.role == Role::Leader)?;
        let inner = self.lock();
        let view = inner.view.as_ref()?;
        let epoch = view.epoch.as_ref()?;
        let open = tasks_of(view).iter().filter(|task| task.kind == rules::TASK && task.state == "waiting").count();
        let before = inner.seat.as_ref().filter(|seat| seat.session != inner.shown.session).map(|seat| super::texts::sessions_before(&seat.before)).unwrap_or_default();
        Some(super::texts::epoch_header(&place.epoch, view.names().len(), view.frame.version, open, inner.owed.len() + inner.behind.iter().sum::<usize>(), &epoch.goal, &before))
    }

    // ----- forming

    /// The machines named for the epoch that is formed next.
    pub(crate) fn invites(&self) -> Vec<String> {
        self.lock().invites.clone()
    }

    pub(crate) fn set_invites(&self, invites: Vec<String>) {
        self.lock().invites = invites;
    }

    /// An epoch is to be formed here: whoever runs the brain's own turns
    /// has its frame drafted, then forms it. `false`: one is being drafted
    /// already, and this one is not taken.
    pub(crate) fn kick_off(&self, kickoff: Kickoff, at_ms: u64) -> bool {
        let mut inner = self.lock();
        if inner.forming.is_some() || inner.kickoff.is_some() || inner.drafted.is_some() {
            return false;
        }
        inner.kickoff = Some(kickoff);
        inner.forming = Some(at_ms);
        self.stir.notify_waiters();
        true
    }

    /// Since when an epoch is formed here and not handed to the service
    /// yet: its frame is drafted, or waits to be.
    pub(crate) fn forming(&self) -> Option<u64> {
        self.lock().forming
    }

    /// The forming here is over: the service was handed the epoch, or
    /// nothing was formed.
    pub(crate) fn formed(&self) {
        self.lock().forming = None;
        self.stir.notify_waiters();
    }

    /// The epoch to form, taken by whoever has its frame drafted.
    pub(crate) fn take_kickoff(&self) -> Option<Kickoff> {
        self.lock().kickoff.take()
    }

    /// A draft of the epoch's first frame is taken from now on: the
    /// kickoff turn of an epoch that is being formed here runs.
    pub(crate) fn begin_draft(&self) {
        self.lock().drafted = Some(None);
    }

    /// The frame that was drafted, and no draft is taken any more.
    pub(crate) fn end_draft(&self) -> Option<wire::Frame> {
        self.lock().drafted.take().flatten()
    }

    /// Takes `frame` as the draft, when one is taken.
    pub(crate) fn draft(&self, frame: wire::Frame) -> bool {
        let mut inner = self.lock();
        match &mut inner.drafted {
            Some(held) => {
                *held = Some(frame);
                true
            }
            None => false,
        }
    }

    pub(crate) fn drafting(&self) -> bool {
        self.lock().drafted.is_some()
    }

    // ----- the charter before this instance

    /// A charter is before this instance's soul, by the service's word: it
    /// is taken up next. What was made of another charter goes.
    pub(crate) fn judge(&self, before: wire::CharterBefore) {
        let sha256 = sha256_of(&before.charter);
        let mut inner = self.lock();
        if inner.clearance.as_ref().is_some_and(|(of, _)| *of != sha256) {
            inner.clearance = None;
        }
        self.queue(&mut inner, before, false);
    }

    /// What came of asking the soul about the charter of that SHA-256. Where
    /// it was not asked, it is on this word of the operator's. One look: a
    /// judgment that comes in between a look and the asking would be asked
    /// for again.
    pub(crate) fn judged_or_ask(&self, sha256: &str, before: wire::CharterBefore) -> Option<Checked> {
        let mut inner = self.lock();
        let held = inner.clearance.as_ref().filter(|(of, _)| of == sha256).map(|(_, checked)| checked.clone());
        if held.is_none() {
            inner.clearance = None;
            self.queue(&mut inner, before, true);
        }
        held
    }

    /// The operator has the soul asked about the charter once more.
    pub(crate) fn ask_again(&self, before: wire::CharterBefore) {
        self.queue(&mut self.lock(), before, true);
    }

    fn queue(&self, inner: &mut Inner, before: wire::CharterBefore, on_a_word: bool) {
        // The operator's word on a charter holds until it is asked about.
        let on_a_word = on_a_word || inner.to_judge.as_ref().is_some_and(|held| held.on_a_word && held.before.charter == before.charter);
        inner.to_judge = Some(ToJudge { before, on_a_word });
        self.stir.notify_waiters();
    }

    /// The charter to judge, taken by whoever judges it. None while the
    /// service says nothing: what is before this instance is its word.
    pub(crate) fn take_to_judge(&self) -> Option<ToJudge> {
        let mut inner = self.lock();
        inner.said()?;
        inner.to_judge.take()
    }

    /// A charter that was taken and not judged, since the service said
    /// nothing any more: it is taken again once that does. The same charter
    /// asked for since takes over the operator's word it was asked on;
    /// another one that came since takes its place.
    pub(crate) fn put_back(&self, asked: ToJudge) {
        let mut inner = self.lock();
        match &mut inner.to_judge {
            Some(since) => since.on_a_word |= asked.on_a_word && since.before.charter == asked.before.charter,
            None => inner.to_judge = Some(asked),
        }
    }

    /// Whether `charter` is before this instance and waits for its answer,
    /// by the service's word: it lists `accept` among what the operator may
    /// do until the charter is answered. `None` while the service says
    /// nothing: its stream is down, or it is starting.
    pub(crate) fn is_before(&self, charter: &[u8]) -> Option<bool> {
        let inner = self.lock();
        inner.said().map(|view| view.charter == charter && matches!(view.phase, wire::Phase::Forming | wire::Phase::Invited) && view.can.iter().any(|can| can == "accept"))
    }

    /// Whether the page shows something of what this instance's soul made
    /// of the charter before it: a judgment, or why there is none.
    /// `leads`: the charter is this instance's own.
    pub(crate) fn shows_a_judgment(&self, leads: bool) -> bool {
        self.with_view(|view| view.shows_a_judgment(leads)).unwrap_or(false)
    }

    /// Resolves once the service says that `charter` waits for no answer
    /// here any more: it left, or was answered. A stream that is down, or a
    /// service that is starting, says nothing of it and does not resolve
    /// this.
    pub(crate) async fn no_longer_before(&self, charter: &[u8]) {
        loop {
            let stirred = self.stirred();
            tokio::pin!(stirred);
            stirred.as_mut().enable();
            if self.is_before(charter) == Some(false) {
                return;
            }
            stirred.await;
        }
    }

    // A judgment is a model call on this instance's own key, and holds its
    // consoles while it runs. A machine that was paired once proposes
    // whenever it likes, so its charter is put to the soul by itself once
    // and then on the operator's word. Kept in memory: a brain that starts
    // again has asked nobody yet.

    /// Whether the next charter of `machine` waits for the operator's word.
    pub(crate) fn waits_for_a_word(&self, machine: &[u8]) -> bool {
        self.lock().asked_by_itself.contains_key(machine)
    }

    /// The soul is asked about a charter of `machine` by itself.
    pub(crate) fn asked_by_itself(&self, machine: &[u8]) {
        self.lock().asked_by_itself.entry(machine.to_vec()).or_insert(false);
    }

    /// Whether the consoles are to be told that a charter of `machine`
    /// waits: once for each word of the operator's.
    pub(crate) fn tell_it_waits(&self, machine: &[u8]) -> bool {
        self.lock().asked_by_itself.get_mut(machine).is_some_and(|told| !std::mem::replace(told, true))
    }

    /// The operator answered `machine`, or asked the soul about its charter.
    pub(crate) fn word_on(&self, machine: &[u8]) {
        self.lock().asked_by_itself.remove(machine);
    }

    /// The operator opened this instance to an invitation: a word on every
    /// machine.
    pub(crate) fn word_on_all(&self) {
        self.lock().asked_by_itself.clear();
    }

    /// The operator changed the list of paired machines: the link hands it
    /// to the service again.
    pub(crate) fn known_moved(&self) {
        self.lock().known_changed += 1;
        self.stir.notify_waiters();
    }

    /// How often that happened.
    pub(crate) fn known_changed(&self) -> u64 {
        self.lock().known_changed
    }

    /// What became of asking the soul about the charter of that SHA-256. It
    /// is the answer to what was asked for about that charter meanwhile, an
    /// accept typed while the soul was asked: the operator reads it on the
    /// consoles, and a stop of theirs is not undone by a word before it.
    pub(crate) fn set_clearance(&self, sha256: String, checked: Checked) {
        let (verdict_word, judge_word) = match &checked {
            Checked::Judged {
                verdict, judge, ..
            } => (
                match verdict {
                    super::clearance::Verdict::Allow => "allow",
                    super::clearance::Verdict::Escalate => "escalate",
                    super::clearance::Verdict::Refuse => "refuse",
                },
                judge.as_str(),
            ),
            Checked::NoVerdict { judge, .. } => ("unjudged", judge.as_str()),
            Checked::Failed(_) => ("failed", "none"),
        };
        crate::qnm::emit_collective_clearance(&sha256, verdict_word, judge_word);
        let mut inner = self.lock();
        if inner.to_judge.as_ref().is_some_and(|held| sha256_of(&held.before.charter) == sha256) {
            inner.to_judge = None;
        }
        inner.clearance = Some((sha256, checked));
    }

    /// The soul's judgment of the charter of that SHA-256, when it was asked.
    pub(crate) fn clearance(&self, sha256: &str) -> Option<Checked> {
        self.lock().clearance.as_ref().filter(|(of, _)| of == sha256).map(|(_, checked)| checked.clone())
    }

    // ----- what the tools read

    /// The epoch as `swarm_status` shows it: all of it, or one section.
    /// The error names the sections.
    pub(crate) fn status(&self, section: Option<&str>, limit: usize, now: Instant) -> Result<Option<Value>, String> {
        const SECTIONS: [&str; 7] = ["epoch", "members", "tasks", "frame", "messages", "findings", "records"];
        if let Some(section) = section
            && !SECTIONS.contains(&section)
        {
            return Err(format!("section is one of {}; \"{}\" is none of them", SECTIONS.join(", "), super::texts::shown(section, 40)));
        }
        let standing = self.standing();
        let mut inner = self.lock();
        let used = inner.budget.used(now);
        let Some(view) = inner.view.as_ref().filter(|view| view.epoch.is_some()) else { return Ok(None) };
        let all = status_of(view, &standing, used, limit);
        Ok(Some(match section {
            Some(section) => {
                let mut one = json!({ section: all[section] });
                for with in comes_with(section) {
                    one[*with] = all[*with].clone();
                }
                one
            }
            None => all,
        }))
    }

    /// Answers to `ids`, from each member a message asked (its `to`, or
    /// every member but its author): the oldest of each member's messages
    /// that answers it (`answers_it`), an arrival with its whole text or an
    /// entry of the log with the start of it, said `seen` when the turn has
    /// it already. A message is owed by each member it asked that has not
    /// answered; one that is no member any more is not waited for. Whom a
    /// message older than the entries kept asked is what the service said
    /// of it (`asked_to`, read by the wait); one the service does not hold
    /// either is answered by one answer.
    fn answers(inner: &mut Inner, ids: &[MsgId]) -> (Vec<Answered>, Vec<Owing>) {
        let (mut found, mut owing) = (Vec::new(), Vec::new());
        for id in ids {
            let view = inner.view.as_ref();
            let answers = |kind: &str, re: Option<MsgId>, author: u32| re == Some(*id) && author != id.author && answers_it(view, kind);
            // Each member's oldest answer: what arrived first (its whole
            // text), then the log.
            let mut by_member: BTreeMap<u32, Answered> = BTreeMap::new();
            let mut take = |arrival: Arrival, seen: Option<&'static str>| {
                if by_member.get(&arrival.from).is_none_or(|held| arrival.id.seq < held.arrival.id.seq) {
                    by_member.insert(arrival.from, Answered { arrival, seen });
                }
            };
            for arrival in inner.owed.iter().filter(|arrival| answers(&arrival.kind, arrival.re, arrival.from)) {
                let seen = if inner.carried.contains(&arrival.id) {
                    Some(SEEN_IN_BLOCK)
                } else if inner.read.contains(&arrival.id) {
                    Some(SEEN_IN_TURN)
                } else {
                    None
                };
                take(Arrival::clone(arrival), seen);
            }
            for arrival in inner.kept.iter().filter(|arrival| answers(&arrival.kind, arrival.re, arrival.from)) {
                take(Arrival::clone(arrival), Some(SEEN_BEFORE));
            }
            if let Some(view) = view {
                for entry in view.work().filter(|entry| entry.at.as_ref().is_some_and(|at| answers(&entry.kind, entry.re.as_ref().map(MsgId::of), at.author))) {
                    if let Some(arrival) = listed_as_arrival(view, entry) {
                        let seen = inner.acked.contains(&arrival.id).then_some(SEEN_BEFORE);
                        take(arrival, seen);
                    }
                }
            }
            let asked_to = view.and_then(|view| view.entry(*id)).map(|asked| asked.to.clone()).or_else(|| inner.asked_to.get(id).cloned());
            match view.zip(asked_to) {
                Some((view, to)) => {
                    let missing: Vec<u32> = asked_of(view, *id, &to).into_iter().filter(|member| !by_member.contains_key(member)).collect();
                    if !missing.is_empty() {
                        let out = |member: u32| view.members.iter().any(|row| row.member == member && row.link() == wire::MemberLink::Out);
                        let from = missing.iter().map(|member| if out(*member) { format!("{} (no member any more)", view.name_of(*member)) } else { view.name_of(*member) }).collect();
                        owing.push(Owing { id: *id, from: Some(from), waits: missing.iter().any(|member| !out(*member)) });
                    }
                }
                None if by_member.is_empty() => owing.push(Owing { id: *id, from: None, waits: true }),
                None => {}
            }
            for answered in by_member.into_values() {
                if answered.seen.is_none() && inner.owed.iter().any(|held| held.id == answered.arrival.id) {
                    inner.read.insert(answered.arrival.id);
                }
                found.push(answered);
            }
        }
        (found, owing)
    }

    /// The oldest arrival nobody read that answers a message of this
    /// instance's or is a finding.
    fn next_unread(inner: &mut Inner) -> Option<Arrival> {
        let me = inner.view.as_ref()?.me();
        let view = inner.view.as_ref();
        let next = inner
            .owed
            .iter()
            .find(|arrival| !inner.read.contains(&arrival.id) && !inner.carried.contains(&arrival.id) && !expects_answer(view, &arrival.kind) && (arrival.re.is_some_and(|re| re.author == me) || arrival.kind == rules::FINDING))
            .cloned()?;
        inner.read.insert(next.id);
        Some(Arrival::clone(&next))
    }

    /// Whom each of `ids` asked, read from the service for a message older
    /// than the entries the view keeps (the newest `WIRE_KEPT`): without
    /// it the first answer to such a message ended a wait for a poll that
    /// others still owed (the swarm tracker's #31 and #48). Read once a
    /// message; nothing is held while the service is asked.
    async fn read_whom_old_ones_asked(&self, ids: &[MsgId]) {
        let (link, unknown): (Option<Arc<dyn Link>>, Vec<MsgId>) = {
            let inner = self.lock();
            let unknown = ids.iter().copied().filter(|id| !inner.asked_to.contains_key(id) && inner.view.as_ref().is_some_and(|view| view.entry(*id).is_none())).collect();
            (inner.link.clone(), unknown)
        };
        let Some(link) = link else { return };
        for id in unknown {
            let Ok(read) = link.read(wire::ReadRequest { author: id.author, from_seq: id.seq, to_seq: id.seq, max_bytes: 1 }).await else { continue };
            if let Some(body) = read.entries.into_iter().find_map(|entry| entry.body).filter(|body| body.author == id.author && body.seq == id.seq) {
                self.lock().asked_to.insert(id, body.to);
            }
        }
    }

    /// Waits for answers to `ids`, or without ids for the next message
    /// that answers one of this instance's or is a finding, until
    /// `deadline`. Work that starts a turn of its own is never returned.
    /// `None`: this instance is in no epoch that runs.
    pub(crate) async fn wait(&self, ids: &[MsgId], deadline: tokio::time::Instant) -> Option<Waited> {
        // Whom an old message asked is read inside the wait's own deadline:
        // a service that is slow to say it shortens the wait and never
        // lengthens it (the swarm tracker's #63), and a read cut off there
        // is one that failed.
        let _ = tokio::time::timeout_at(deadline, self.read_whom_old_ones_asked(ids)).await;
        loop {
            // Registered before the look, so that a stir between the look
            // and the wait wakes this.
            let stirred = self.stirred();
            tokio::pin!(stirred);
            stirred.as_mut().enable();
            {
                self.standing().running()?;
                let mut inner = self.lock();
                if ids.is_empty() {
                    if let Some(next) = Self::next_unread(&mut inner) {
                        return Some(Waited { arrived: vec![Answered { arrival: next, seen: None }], waiting_for: Vec::new(), timed_out: false });
                    }
                } else {
                    let (arrived, waiting_for) = Self::answers(&mut inner, ids);
                    if !waiting_for.iter().any(|owing| owing.waits) {
                        return Some(Waited { arrived, waiting_for, timed_out: false });
                    }
                }
            }
            if tokio::time::timeout_at(deadline, stirred).await.is_err() {
                let mut inner = self.lock();
                let (arrived, waiting_for) = if ids.is_empty() { (Vec::new(), Vec::new()) } else { Self::answers(&mut inner, ids) };
                return Some(Waited { arrived, waiting_for, timed_out: true });
            }
        }
    }
}

/// How long `swarm_await` waits when the call names no time, and at most:
/// the dispatcher's limit for one tool call, less the time to say what ran
/// out.
pub(crate) const AWAIT_DEFAULT: Duration = Duration::from_secs(300);

/// How many swarm turns in a row whose model call failed make the brain say
/// it does not answer: two, as many as the runner runs one piece of work
/// before it declines it.
pub(crate) const CALLS_FAILED_AWAY: u32 = 2;
pub(crate) const AWAIT_LIMIT: Duration = crate::tools::registry::MAX_TOOL_DURATION.saturating_sub(Duration::from_secs(30));

fn expects_answer(view: Option<&View>, kind: &str) -> bool {
    let empty = wire::Frame::default();
    rules::rule(view.map_or(&empty, |view| &view.frame), kind).is_some_and(|rule| rule.expects_answer)
}

/// A message of `kind` in reply to another is an answer to it: one that
/// asks for no answer itself and is no finding, which is for every member.
fn answers_it(view: Option<&View>, kind: &str) -> bool {
    kind != rules::FINDING && !expects_answer(view, kind)
}

/// The members message `id` asked: its `to`, or every member but its
/// author.
fn asked_of(view: &View, id: MsgId, to: &[u32]) -> Vec<u32> {
    if to.is_empty() { view.members.iter().map(|row| row.member).filter(|member| *member != id.author).collect() } else { to.iter().copied().filter(|member| *member != id.author).collect() }
}

/// The service is told that the brain took `id`.
fn ack_of(id: MsgId) -> wire::BrainUp {
    wire::BrainUp { up: Some(wire::brain_up::Up::Ack(id.to_ref())) }
}

/// An entry of the log as an arrival: the start of its text.
fn listed_as_arrival(view: &View, entry: &wire::WireEntry) -> Option<Arrival> {
    let at = entry.at.as_ref()?;
    let mut body = String::from_utf8_lossy(&entry.preview).into_owned();
    if entry.bytes as usize > entry.preview.len() {
        body.push_str(&format!("\n[cut here: the message is {} bytes; swarm_status with id \"{}\" shows it whole]", entry.bytes, MsgId::of(at)));
    }
    Some(Arrival { id: MsgId::of(at), kind: entry.kind.clone(), from: at.author, from_name: view.name_of(at.author), to: entry.to.clone(), re: entry.re.as_ref().map(MsgId::of), body, frame_version: view.frame.version, at_ms: entry.at_ms })
}

/// An author's clock, as a row says it: UTC, to the second. None for no time.
pub(crate) fn said_at(wall_ms: u64) -> Option<String> {
    let at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(i64::try_from(wall_ms).ok().filter(|ms| *ms > 0)?)?;
    Some(at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// One entry of the log as `swarm_status` lists it: a message of the work
/// with the start of its body, or a record of the epoch's own with what it
/// records; when its author wrote it, by its author's clock; and why it is
/// not in effect, when it is not.
fn listed(view: &View, entry: &wire::WireEntry) -> Value {
    let at = entry.at.as_ref().map(MsgId::of);
    let text = texts::readable(&String::from_utf8_lossy(&entry.preview), LISTED_SHOWN, true);
    let mut row = json!({
        "id": at.map(|id| id.to_string()),
        "kind": texts::shown(&entry.kind, KIND_SHOWN),
        "from": at.map(|id| view.name_of(id.author)),
        "to": view.to_of(&entry.to),
        "body": text.text,
    });
    if let Some(when) = said_at(entry.at_ms) {
        row["at"] = json!(when);
    }
    if let Some(re) = entry.re.as_ref().map(MsgId::of) {
        row["in_reply_to"] = json!(re.to_string());
    }
    if text.cut || entry.bytes > entry.preview.len() as u64 {
        row["cut"] = json!(if entry.work {
            format!("the message is {} bytes: swarm_status with this id shows it whole", entry.bytes)
        } else {
            format!("the record is said in {} bytes: swarm_status with this id shows it whole", entry.bytes)
        });
    }
    if !entry.refused.is_empty() {
        row["not_in_effect"] = json!(texts::shown(&entry.refused, page::REASON_MAX));
    }
    if let Some(id) = at {
        row["held_by"] = json!(view.held_by(id));
    }
    row
}

/// A message that asks for an answer (a task, an ask, a poll, a kind of
/// the frame's that is answered), and what became of it with each member
/// it asked.
pub(crate) struct TaskRow {
    pub id: MsgId,
    pub kind: String,
    pub to: Vec<u32>,
    /// `waiting` while a member it asked has not answered, or nobody has;
    /// then `reported` or `declined` when every answer is one, and
    /// `answered` otherwise.
    pub state: &'static str,
    /// Each member's first answer, by member.
    pub answers: Vec<MsgId>,
    /// The members it asked that have not answered.
    pub owed_by: Vec<u32>,
    /// The machines it asked that are out of the epoch and never answered:
    /// nothing waits for them.
    pub gone: Vec<u32>,
}

/// The messages that ask for an answer among the entries kept, oldest
/// first.
pub(crate) fn tasks_of(view: &View) -> Vec<TaskRow> {
    view.work()
        .filter(|entry| expects_answer(Some(view), &entry.kind))
        .filter_map(|asked| {
            let id = MsgId::of(asked.at.as_ref()?);
            let mut first: BTreeMap<u32, &wire::WireEntry> = BTreeMap::new();
            for entry in view.work().filter(|entry| entry.re.as_ref().map(MsgId::of) == Some(id) && answers_it(Some(view), &entry.kind)) {
                if let Some(at) = entry.at.as_ref().filter(|at| at.author != id.author) {
                    first.entry(at.author).or_insert(entry);
                }
            }
            // A machine that is out of the epoch answers nothing more: no
            // message waits for it, as no wait does (`Hub::wait`), and what
            // it answered while it was a member stays. The page reads a
            // task the same way (`embra_tools_core::swarm::settle_task`).
            let out = |member: u32| view.members.iter().any(|row| row.member == member && row.link() == wire::MemberLink::Out);
            let (gone, owed_by): (Vec<u32>, Vec<u32>) = asked_of(view, id, &asked.to).into_iter().filter(|member| !first.contains_key(member)).partition(|member| out(*member));
            let every = |kind: &str| first.values().all(|entry| entry.kind == kind);
            let state = if !owed_by.is_empty() || first.is_empty() {
                "waiting"
            } else if every(rules::REPORT) {
                "reported"
            } else if every(rules::DECLINE) {
                "declined"
            } else {
                "answered"
            };
            let answers = first.values().filter_map(|entry| entry.at.as_ref()).map(MsgId::of).collect();
            Some(TaskRow { id, kind: asked.kind.clone(), to: asked.to.clone(), state, answers, owed_by, gone })
        })
        .collect()
}

/// The epoch's state in a few words.
fn state_words(view: &View, standing: &Standing) -> String {
    let epoch = view.epoch.as_ref();
    match standing {
        Standing::Running(_) => "running".to_string(),
        Standing::Paused(_, Pause::Epoch) => "paused by the leader".to_string(),
        Standing::Paused(_, Pause::Here) => "running; this instance's swarm turns are paused by its operator".to_string(),
        Standing::Ended(_) => match epoch {
            Some(epoch) if epoch.left && epoch.end() == wire::Outcome::Unspecified => "this instance is no member of it any more".to_string(),
            Some(epoch) => {
                let how = match epoch.end() {
                    wire::Outcome::Satisfied => "ended: satisfied",
                    wire::Outcome::Broken => "ended: broken",
                    wire::Outcome::Voided => "ended: voided by an operator",
                    wire::Outcome::Unspecified => "ended",
                };
                if epoch.reason.is_empty() { how.to_string() } else { format!("{how} ({})", texts::shown(&epoch.reason, 400)) }
            }
            None => "ended".to_string(),
        },
        Standing::Off(_) | Standing::Idle | Standing::Forming | Standing::Invited => "none".to_string(),
    }
}

fn status_of(view: &View, standing: &Standing, used: u32, limit: usize) -> Value {
    let Some(epoch) = view.epoch.as_ref() else { return Value::Null };
    let role = |leads: bool| if leads { Role::Leader } else { Role::Member };
    let members: Vec<Value> = view
        .members
        .iter()
        .map(|row| {
            let state = match row.link() {
                wire::MemberLink::Own => "this instance",
                wire::MemberLink::Up => "up",
                wire::MemberLink::Lost => "not heard",
                wire::MemberLink::Out => "out",
            };
            let brain = match row.brain() {
                wire::BrainState::Away => "away",
                wire::BrainState::Idle => "idle",
                wire::BrainState::Turn | wire::BrainState::Tool => "in a turn",
            };
            let mut member = json!({ "name": row.name, "role": role(row.leads), "state": state });
            if row.link() != wire::MemberLink::Out {
                member["intelligence"] = json!(if row.paused { "paused by its operator" } else { brain });
            }
            // A member that is not heard says since when: a lost link is no
            // act of the member's and leaves no record (the swarm tracker's #38).
            if row.link() == wire::MemberLink::Lost
                && let Some(at) = said_at(row.seen_ms)
            {
                member["last_heard"] = json!(at);
            }
            member
        })
        .collect();
    let tasks: Vec<Value> = tasks_of(view)
        .into_iter()
        .map(|task| {
            let mut row = json!({ "id": task.id.to_string(), "kind": task.kind, "to": view.to_of(&task.to), "state": task.state });
            if !task.answers.is_empty() {
                row["answers"] = json!(task.answers.iter().map(MsgId::to_string).collect::<Vec<_>>());
            }
            if !task.owed_by.is_empty() {
                row["waiting_for"] = json!(task.owed_by.iter().map(|member| view.name_of(*member)).collect::<Vec<_>>());
            }
            row
        })
        .collect();
    // The newest messages of the work, those not in effect among them, said
    // as that; and the newest records of the epoch's own.
    let newest = |of: &dyn Fn(&wire::WireEntry) -> bool| -> Vec<Value> {
        let mut rows: Vec<Value> = view.wire.iter().rev().filter(|entry| of(entry)).take(limit).map(|entry| listed(view, entry)).collect();
        rows.reverse();
        rows
    };
    let mut said = json!({
        "id": super::epoch_id(&epoch.id),
        "name": epoch.name,
        "goal": epoch.goal,
        "state": state_words(view, standing),
        "role": view.role(),
        "leader": view.name_of(epoch.leader),
        "bound": epoch.bound,
        "turns_this_hour": used,
    });
    if !view.this.store_fault.is_empty() {
        said["store_fault"] = json!(store_fault_word(&view.this.store_fault));
    }
    json!({
        "epoch": said,
        "members": members,
        "tasks": tasks,
        "frame": frame::as_json(&view.frame, |member| view.name_of(member)),
        "frame_held_by": frame_held_by(view),
        "built_in_kinds": built_in_kinds(),
        "record_kinds": record_kinds(),
        "messages": newest(&|entry| entry.work && entry.kind != rules::FINDING),
        "findings": newest(&|entry| entry.work && entry.kind == rules::FINDING),
        "records": newest(&|entry| !entry.work),
    })
}

/// What a section of `swarm_status` comes with: the parts a model reads as
/// belonging to it (three members asked the epoch for its members).
fn comes_with(section: &str) -> &'static [&'static str] {
    match section {
        "epoch" => &["members"],
        "frame" => &["frame_held_by", "built_in_kinds", "record_kinds"],
        _ => &[],
    }
}

/// The kinds of the epoch's own records, which no member sends as a
/// message and the swarm services write: what each records and who writes
/// it. A record is listed in `records` (`key` and `gone` never: they move
/// the services, not the epoch's state as a member reads it).
fn record_kinds() -> Vec<Value> {
    let said = |name: &str| -> (&'static str, &'static str) {
        match name {
            rules::RATIFY => ("the frame's next version, which the leader sends as kind frame", "the leader"),
            rules::DECLARE => ("the end of the epoch, satisfied or broken, which the leader sends as kind declare", "the leader"),
            rules::VOID => ("the end of the epoch, or of what is formed, on an operator's word", "any member's operator"),
            rules::CLAIM => ("a member takes the lead of a term: the leader before was unable, or its operator said so", "the swarm service of the member that takes it"),
            rules::GONE => ("a member's service finds the leader unable (not listed in records)", "a member's swarm service"),
            rules::KEY => ("a start's key for the bus (not listed in records)", "each member's swarm service"),
            rules::REKEY => ("the bus takes a new key, after a member is out", "the leader's swarm service"),
            rules::REMOVE => ("a member is out of the epoch: it left, or the leader removed it", "the leader, or the member that leaves"),
            rules::PAUSE => ("the epoch's work pauses", "the leader, on its operator's word"),
            rules::RESUME => ("the epoch's work resumes", "the leader, on its operator's word"),
            _ => ("", ""),
        }
    };
    rules::BUILT_IN
        .iter()
        .filter(|(_, rule)| rule.class == rules::Class::State)
        .map(|(name, _)| {
            let (records, written_by) = said(name);
            json!({ "name": name, "records": records, "written_by": written_by })
        })
        .collect()
}

/// The kinds of message every epoch has that the intelligence sends, with
/// who may send each, whether it is answered and its size: the service
/// holds them to these as it holds the frame's own kinds to theirs. Beside
/// the frame and not in it, so that a frame copied from `swarm_status`
/// reads as one.
fn built_in_kinds() -> Vec<Value> {
    let mut kinds: Vec<Value> = rules::BUILT_IN
        .iter()
        .filter(|(_, rule)| rule.class == rules::Class::Work)
        .map(|(name, rule)| {
            json!({
                "name": name,
                "from": if rule.may_send == rules::Who::Leader { "leader" } else { "any" },
                "expects_answer": rule.expects_answer,
                "max_bytes": rule.max_bytes,
            })
        })
        .collect();
    // The leader's two acts it sends with swarm_send, which the service
    // writes as records of the epoch's own: listed here as well, where the
    // leader looks for what it may send (the swarm tracker's #5).
    kinds.push(json!({ "name": kinds::FRAME, "from": "leader", "expects_answer": false, "max_bytes": rules::FRAME_MAX_BYTES, "written_as": rules::RATIFY }));
    kinds.push(json!({ "name": kinds::DECLARE, "from": "leader", "expects_answer": false, "max_bytes": embra_swarm::node::END_WORDS_MAX, "written_as": rules::DECLARE }));
    kinds
}

/// The members whose services hold the frame's version: the entry that
/// ratified it, read as any entry is (`View::held_by`), and for version 0,
/// the charter's frame, every member, since each signed it. `None` when
/// that entry is older than the entries kept. A version takes effect once a
/// majority holds it, so this is where the majority shows (the swarm
/// tracker's #55); a version written and not yet held by a majority is a
/// record in `records` and not yet the frame.
fn frame_held_by(view: &View) -> Option<Vec<String>> {
    let version = view.frame.version;
    if version == 0 {
        return Some(view.names());
    }
    let ratified = view.wire.iter().rev().find(|entry| entry.kind == rules::RATIFY && entry.refused.is_empty() && version_of(entry) == Some(version))?;
    Some(view.held_by(ratified.at.as_ref().map(MsgId::of)?))
}

/// The version a ratify's row names: its line begins `frame version N`
/// (`rules::record_said`).
fn version_of(entry: &wire::WireEntry) -> Option<u32> {
    let line = std::str::from_utf8(&entry.preview).ok()?;
    let digits: String = line.strip_prefix("frame version ")?.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// One message read whole from the service, as `swarm_status` shows it.
pub(crate) fn whole(view: &View, read: &wire::ReadEntry) -> Option<Value> {
    let body = read.body.as_ref()?;
    let id = MsgId { author: body.author, seq: body.seq };
    // A record of the epoch's own is no text: what it records is said.
    let record = rules::rule(&view.frame, &body.kind).is_some_and(|rule| rule.class == rules::Class::State);
    // A version of the frame is said as the service said it on its row,
    // which says what the version changed, while that row is kept.
    let said = || view.entry(id).filter(|_| body.kind == rules::RATIFY).map(|entry| String::from_utf8_lossy(&entry.preview).into_owned());
    let payload = if record { said().unwrap_or_else(|| rules::record_said(&body.kind, &body.payload, None, |member| view.name_of(member))) } else { String::from_utf8_lossy(&body.payload).into_owned() };
    let text = texts::readable(&payload, WHOLE_SHOWN, true);
    let mut row = json!({
        "id": id.to_string(),
        "kind": texts::shown(&body.kind, KIND_SHOWN),
        "from": view.name_of(body.author),
        "to": view.to_of(&body.to),
        "body": text.text,
    });
    if let Some(when) = said_at(body.wall_ms) {
        row["at"] = json!(when);
    }
    if let Some(re) = body.re.as_ref().map(MsgId::of) {
        row["in_reply_to"] = json!(re.to_string());
    }
    if text.cut {
        row["cut"] = json!(format!("the message is {} bytes; its first {WHOLE_SHOWN} characters are shown", text.bytes));
    }
    if !read.refused.is_empty() {
        row["not_in_effect"] = json!(read.refused);
    } else if !read.judged {
        row["not_in_effect"] = json!("it is not judged yet");
    }
    // A version of the frame read whole is that frame, terms with their
    // meanings: a version's changes are read from the versions themselves.
    if body.kind == rules::RATIFY
        && let Ok(ratify) = <wire::Ratify as prost::Message>::decode(body.payload.as_slice())
    {
        row["frame"] = frame::as_json(&ratify.frame.unwrap_or_default(), |member| view.name_of(member));
    }
    row["held_by"] = json!(view.held_by(id));
    Some(row)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A stand-in for the service: it records what it is asked and
    /// answers what the test says.
    #[derive(Default)]
    pub(crate) struct FakeLink {
        pub sent: Mutex<Vec<wire::SendRequest>>,
        pub controls: Mutex<Vec<wire::ControlRequest>>,
        pub told: Mutex<Vec<wire::BrainUp>>,
        /// What the next `send` is refused with, when it is.
        pub refuse: Mutex<Option<String>>,
        /// Why what is written waits for the disk, when it does.
        pub waits: Mutex<String>,
        /// The entries `read` answers with.
        pub entries: Mutex<Vec<wire::ReadEntry>>,
        /// What the ledger was asked, and what it answers, in order: with
        /// nothing left to answer it says that it keeps no ledger.
        pub ledger_asked: Mutex<Vec<wire::LedgerAsk>>,
        pub ledger_answers: Mutex<std::collections::VecDeque<wire::LedgerAnswer>>,
        /// The service does not answer.
        pub away: Mutex<bool>,
        /// How long `read` takes to answer, when the test says.
        pub read_after: Mutex<Option<Duration>>,
        /// The stream is down: `tell` carries nothing.
        pub deaf: Mutex<bool>,
        pub next_seq: Mutex<u64>,
        pub me: u32,
    }

    impl FakeLink {
        pub(crate) fn new(me: u32) -> Arc<Self> {
            Arc::new(FakeLink { me, next_seq: Mutex::new(100), ..Default::default() })
        }
    }

    #[async_trait::async_trait]
    impl Link for FakeLink {
        async fn send(&self, request: wire::SendRequest) -> Result<wire::SendReply, String> {
            if *self.away.lock().unwrap() {
                return Err("the swarm service does not answer".to_string());
            }
            if let Some(refused) = self.refuse.lock().unwrap().take() {
                return Ok(wire::SendReply { at: None, refused, waits: String::new() });
            }
            self.sent.lock().unwrap().push(request);
            let mut seq = self.next_seq.lock().unwrap();
            *seq += 1;
            Ok(wire::SendReply { at: Some(wire::EntryRef { author: self.me, seq: *seq }), refused: String::new(), waits: self.waits.lock().unwrap().clone() })
        }

        async fn control(&self, request: wire::ControlRequest) -> Result<wire::ControlReply, String> {
            if *self.away.lock().unwrap() {
                return Err("the swarm service does not answer".to_string());
            }
            if let Some(refused) = self.refuse.lock().unwrap().take() {
                return Ok(wire::ControlReply { ok: false, message: refused, at: None, waits: String::new() });
            }
            self.controls.lock().unwrap().push(request);
            let mut seq = self.next_seq.lock().unwrap();
            *seq += 1;
            Ok(wire::ControlReply { ok: true, message: "done".to_string(), at: Some(wire::EntryRef { author: self.me, seq: *seq }), waits: self.waits.lock().unwrap().clone() })
        }

        async fn read(&self, request: wire::ReadRequest) -> Result<wire::ReadReply, String> {
            let after = *self.read_after.lock().unwrap();
            if let Some(after) = after {
                tokio::time::sleep(after).await;
            }
            let entries = self.entries.lock().unwrap().iter().filter(|entry| entry.body.as_ref().is_some_and(|body| body.author == request.author && body.seq >= request.from_seq && body.seq <= request.to_seq)).cloned().collect();
            Ok(wire::ReadReply { entries, head: 0 })
        }

        async fn ledger(&self, ask: wire::LedgerAsk) -> Result<wire::LedgerAnswer, String> {
            if *self.away.lock().unwrap() {
                return Err("the swarm service does not answer".to_string());
            }
            self.ledger_asked.lock().unwrap().push(ask);
            Ok(self.ledger_answers.lock().unwrap().pop_front().unwrap_or_else(|| wire::LedgerAnswer { ok: false, said: "this instance's swarm service keeps no ledger".to_string(), ..Default::default() }))
        }

        fn tell(&self, up: wire::BrainUp) -> bool {
            if *self.deaf.lock().unwrap() {
                return false;
            }
            self.told.lock().unwrap().push(up);
            true
        }
    }

    /// A hub in the epoch of `view::test_support::running`, as member `me`.
    pub(crate) fn hub_in_epoch(me: u32) -> (Arc<Hub>, Arc<FakeLink>) {
        let hub = Hub::new();
        let link = FakeLink::new(me);
        hub.up(link.clone());
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(crate::swarm::view::test_support::running(me))) });
        (hub, link)
    }

    pub(crate) fn delivery(author: u32, seq: u64, name: &str, kind: &str, to: &[u32], re: Option<(u32, u64)>, text: &str) -> wire::BrainDown {
        wire::BrainDown {
            down: Some(wire::brain_down::Down::Delivery(wire::Delivery {
                at: Some(wire::EntryRef { author, seq }),
                body: Some(wire::EnvelopeBody { author, seq, kind: kind.into(), to: to.to_vec(), re: re.map(|(author, seq)| wire::EntryRef { author, seq }), payload: text.as_bytes().to_vec(), ..Default::default() }),
                author: name.into(),
            })),
        }
    }

    pub(crate) fn event(seq: u64, change: wire::watch_event::Change) -> wire::BrainDown {
        wire::BrainDown { down: Some(wire::brain_down::Down::Event(crate::swarm::view::test_support::event(seq, change))) }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    /// The brain holds a bounded lot of what waits for it, and says how many
    /// messages wait in all: the service tells how many it keeps behind what
    /// it handed over. Of the next epoch none waits yet.
    #[test]
    fn what_waits_at_the_service_is_counted_with_what_is_here() {
        let (hub, _link) = hub_in_epoch(0);
        let left = |others: u32, work: u32| wire::BrainDown { down: Some(wire::brain_down::Down::Waiting(wire::Waiting { work, others })) };
        for seq in [7, 8] {
            hub.told(delivery(1, seq, "boreas", "finding", &[0], None, "what was found"));
        }
        hub.told(left(0, 40));
        assert_eq!((hub.owed().len(), hub.behind()), (2, [0, 40]));
        assert!(hub.leader_header().unwrap().contains("42 messages waiting for your next swarm turn"), "{:?}", hub.leader_header());
        let epoch = crate::swarm::view::test_support::running(0).epoch;
        hub.told(event(1_000, wire::watch_event::Change::Epoch(wire::EpochChange { phase: wire::Phase::Ended as i32, epoch, ..Default::default() })));
        assert_eq!((hub.owed().len(), hub.behind()), (0, [0, 0]));
        // A stream begins with a snapshot, and the service says it anew.
        hub.told(left(3, 0));
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(crate::swarm::view::test_support::running(0))) });
        assert_eq!(hub.behind(), [0, 0]);
    }

    /// What the saved blocks of the turns in an epoch's session show the
    /// model is kept for that session: the frame's version where a block
    /// showed one, and the messages listed while the view keeps them, for a
    /// later block could list one it holds no more. A block in another
    /// session (the epoch's next one, another epoch's) starts over, and a
    /// block that shows no frame keeps the version it found.
    #[test]
    fn what_saved_blocks_show_is_kept_for_their_session_while_the_view_keeps_their_messages() {
        use crate::swarm::view::test_support::entry;
        let (hub, _link) = hub_in_epoch(1);
        hub.told(event(20, wire::watch_event::Change::Entry(entry(2, 10, "finding", &[0], None, "A note."))));
        let (kept, gone) = (MsgId { author: 2, seq: 10 }, MsgId { author: 2, seq: 99 });
        let (session, next) = ("epoch-3f9a1c2e77b0", "epoch-3f9a1c2e77b0-2");
        assert_eq!(hub.shown(session), Shown::default(), "nothing before a block is saved");
        hub.note_shown(&Shows { session: session.into(), frame: Some(2), listed: vec![kept, gone] });
        assert_eq!(hub.shown(session), Shown { session: session.into(), frame: Some(2), listed: [kept].into_iter().collect() });
        hub.note_shown(&Shows { session: session.into(), frame: None, listed: Vec::new() });
        assert_eq!(hub.shown(session).frame, Some(2), "a block without a frame keeps the version");
        assert_eq!(hub.shown(next), Shown::default(), "nothing of another session: the epoch's next one holds none of it");
        hub.note_shown(&Shows { session: next.into(), frame: Some(0), listed: Vec::new() });
        assert_eq!(hub.shown(session), Shown::default(), "a block in another session starts over");
        assert_eq!(hub.shown(next).frame, Some(0));
    }
    use crate::swarm::view::test_support::{entry, member, running};
    use crate::swarm::Place;
    use embra_boot::swarm::ServiceState;
    use wire::watch_event::Change;

    fn place(role: Role) -> Place {
        Place { epoch: "3f9a1c2e77b0".to_string(), role }
    }

    /// A close that was refused is kept for the leader's intelligence
    /// from the moment the service's line of the epoch says why, until a
    /// turn told it, whether the epoch's work is paused or goes on. The
    /// line's same word again is the same refusal; the word gone and said
    /// again is another; a word the line says no more is told no more, and
    /// neither is one of an epoch that ended. A member keeps none.
    #[test]
    fn a_refused_close_is_kept_for_the_leaders_intelligence_until_it_is_told() {
        let said = |me: u32, seq: u64, why: &str| {
            let mut snapshot = running(me);
            snapshot.seq = seq;
            snapshot.phase = wire::Phase::Paused as i32;
            snapshot.epoch.as_mut().unwrap().ledger = Some(wire::LedgerInfo { stand: wire::LedgerStand::Paused as i32, refused: why.to_string(), ..Default::default() });
            wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(snapshot)) }
        };
        let (hub, _link) = hub_in_epoch(0);
        assert_eq!(hub.close_refused(), None);
        hub.told(said(0, 11, "The end was not written: a."));
        assert_eq!(hub.close_refused(), Some((1, "The end was not written: a.".to_string())));
        hub.told(said(0, 12, "The end was not written: a."));
        assert_eq!(hub.close_refused().map(|(which, _)| which), Some(1), "the same word is the same refusal");
        hub.close_refused_told(1);
        assert_eq!(hub.close_refused(), None);
        hub.told(said(0, 13, "The end was not written: a."));
        assert_eq!(hub.close_refused(), None, "told, and still the line's word: nothing new");
        // Another word; then the same word after the line said none.
        hub.told(said(0, 14, "The end was not written: b."));
        assert_eq!(hub.close_refused(), Some((2, "The end was not written: b.".to_string())));
        hub.told(said(0, 15, ""));
        assert_eq!(hub.close_refused(), None, "a refusal the line says no more is told no more");
        hub.told(said(0, 16, "The end was not written: b."));
        assert_eq!(hub.close_refused(), Some((3, "The end was not written: b.".to_string())));
        // The operator resumes the epoch before a turn told the refusal:
        // it is told all the same, in the epoch whose work goes on (its
        // intelligence would believe the end it declared was written).
        // Told, the line still says the sentence, and a pause of the
        // operator's later is no new refusal.
        let resumed = |seq: u64| {
            let mut snapshot = running(0);
            snapshot.seq = seq;
            snapshot.epoch.as_mut().unwrap().ledger = Some(wire::LedgerInfo { refused: "The end was not written: b.".to_string(), ..Default::default() });
            wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(snapshot)) }
        };
        hub.told(resumed(17));
        assert_eq!(hub.close_refused(), Some((3, "The end was not written: b.".to_string())), "the work goes on: told all the same");
        hub.close_refused_told(3);
        assert_eq!(hub.close_refused(), None);
        hub.told(said(0, 18, "The end was not written: b."));
        assert_eq!(hub.close_refused(), None, "paused again by the operator: the same sentence is no new refusal");
        // A change of the epoch's line carries it as a snapshot does.
        let mut epoch = running(0).epoch.unwrap();
        epoch.ledger = Some(wire::LedgerInfo { refused: "The end was not written: c.".into(), ..Default::default() });
        hub.told(event(40, Change::Epoch(wire::EpochChange { phase: wire::Phase::Paused as i32, this: running(0).this, epoch: Some(epoch), charter: Vec::new(), note: String::new() })));
        assert_eq!(hub.close_refused(), Some((4, "The end was not written: c.".to_string())));
        // A turn that told an earlier refusal leaves a later one, which
        // came while it ran, to be told.
        hub.close_refused_told(3);
        assert_eq!(hub.close_refused(), Some((4, "The end was not written: c.".to_string())), "told the third, the fourth is still to tell");
        // An epoch that ended has no refusal to tell.
        let mut ended = running(0);
        ended.seq = 41;
        ended.phase = wire::Phase::Ended as i32;
        ended.epoch.as_mut().unwrap().ledger = Some(wire::LedgerInfo { refused: "The end was not written: c.".to_string(), ..Default::default() });
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(ended)) });
        assert_eq!(hub.close_refused(), None, "the epoch ended: nothing to tell");

        let (member, _link) = hub_in_epoch(1);
        member.told(said(1, 11, "The end was not written: a."));
        assert_eq!(member.close_refused(), None, "the close is the leader's");
    }

    /// What the brain keeps of its epoch while the service says nothing:
    /// the epoch itself, and its operator's pause of it. Both outlast a
    /// stream that went down and a service that is starting, so that the
    /// pause holds when the service says again that the work goes on. Both
    /// end with the service's word that the epoch is over, or that this
    /// instance is in none: a pause is of one epoch, and the next one does
    /// not begin paused. The seat is where the brain's consoles are while
    /// it works in an epoch, and whoever waits on the hub is stirred when
    /// it is taken or left.
    #[tokio::test]
    async fn an_epoch_and_its_pause_are_kept_through_the_services_silence_and_end_with_its_word() {
        let (hub, link) = hub_in_epoch(1);
        assert_eq!(hub.kept(), Some(place(Role::Member)));
        hub.set_paused_here(true);
        assert_eq!(hub.standing(), Standing::Paused(place(Role::Member), Pause::Here));

        hub.down();
        assert!(matches!(hub.standing(), Standing::Off(Off::Away(_))));
        assert_eq!((hub.kept(), hub.paused_here()), (Some(place(Role::Member)), true));
        hub.up(link.clone());
        let mut starting = running(1);
        starting.phase = wire::Phase::Starting as i32;
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(starting)) });
        assert_eq!((hub.kept(), hub.paused_here()), (Some(place(Role::Member)), true), "a service that is starting says nothing of the epoch");
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(running(1))) });
        assert_eq!(hub.standing(), Standing::Paused(place(Role::Member), Pause::Here), "the pause holds when the work is said to go on");

        for phase in [wire::Phase::Ended, wire::Phase::Idle, wire::Phase::Forming, wire::Phase::Invited] {
            let (hub, _link) = hub_in_epoch(1);
            hub.set_paused_here(true);
            let mut said = running(1);
            said.seq = 40;
            said.phase = phase as i32;
            hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(said)) });
            assert_eq!((hub.kept(), hub.paused_here()), (None, false), "{phase:?}");
        }

        let seat = Seat { epoch: "3f9a1c2e77b0".to_string(), session: "epoch-3f9a1c2e77b0".to_string(), before: Vec::new() };
        assert_eq!(hub.seat(), None);
        let stirred = hub.stirred();
        tokio::pin!(stirred);
        stirred.as_mut().enable();
        hub.set_seat(Some(seat.clone()));
        tokio::time::timeout(Duration::from_secs(120), stirred).await.expect("taking the seat stirs whoever waits");
        assert_eq!(hub.seat(), Some(seat));
        hub.set_seat(None);
        assert_eq!(hub.seat(), None);
    }

    /// What was handed over is its epoch's work, and ends with the epoch.
    /// A task that waited at an epoch's bound when the epoch was voided is
    /// not read in the next epoch's first swarm turn as that epoch's
    /// (found on three machines). While the epoch is over and still
    /// there, what was read stays at hand for its closing turn; put away,
    /// nothing of it does. A stream that names another epoch at once,
    /// with no word between, ends the one before the same.
    #[test]
    fn work_that_never_ran_ends_with_its_epoch() {
        let said = |phase: wire::Phase, id: u8, seq: u64| {
            let mut snapshot = running(1);
            snapshot.seq = seq;
            snapshot.phase = phase as i32;
            if let Some(epoch) = &mut snapshot.epoch {
                epoch.id[15] = id;
            }
            wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(snapshot)) }
        };
        let held = |hub: &Hub| (hub.owed().iter().map(|arrival| arrival.id.to_string()).collect::<Vec<_>>(), hub.lock().kept.iter().map(|arrival| arrival.id.to_string()).collect::<Vec<_>>());
        let (hub, _link) = hub_in_epoch(1);
        hub.told(delivery(0, 5, "atlas", "finding", &[], None, "Read and kept."));
        hub.told(delivery(0, 6, "atlas", "task", &[1], None, "A third task, past the bound."));
        hub.ack(&[MsgId { author: 0, seq: 5 }]);
        assert_eq!(held(&hub), (vec!["0.6".to_string()], vec!["0.5".to_string()]));
        // While the work goes on, or is paused, both stay.
        hub.told(said(wire::Phase::Paused, 10, 20));
        assert_eq!(held(&hub), (vec!["0.6".to_string()], vec!["0.5".to_string()]));

        // Over: the task will not run. What was read is there for the closing turn.
        hub.told(said(wire::Phase::Ended, 10, 30));
        assert_eq!(held(&hub), (vec![], vec!["0.5".to_string()]));
        // Put away: nothing of it is at hand.
        hub.told(said(wire::Phase::Idle, 10, 40));
        assert_eq!(held(&hub), (vec![], vec![]));

        // The next epoch begins with what arrives in it, and with nothing else.
        hub.told(said(wire::Phase::Running, 11, 50));
        hub.told(delivery(0, 3, "atlas", "poll", &[], None, "What part do you take?"));
        assert_eq!(held(&hub), (vec!["0.3".to_string()], vec![]));

        // Said to be in no epoch with no word of an end between (a forming
        // here, an invitation): what was owed is owed no more.
        for phase in [wire::Phase::Idle, wire::Phase::Forming, wire::Phase::Invited] {
            let (hub, _link) = hub_in_epoch(1);
            hub.told(delivery(0, 6, "atlas", "task", &[1], None, "Never ran."));
            hub.told(said(phase, 10, 45));
            assert_eq!(held(&hub), (vec![], vec![]), "{phase:?}");
        }

        // Another epoch named with no word between: the one before ends the same.
        let (hub, _link) = hub_in_epoch(1);
        hub.told(delivery(0, 5, "atlas", "finding", &[], None, "Read and kept."));
        hub.told(delivery(0, 6, "atlas", "task", &[1], None, "Never ran."));
        hub.ack(&[MsgId { author: 0, seq: 5 }]);
        hub.told(said(wire::Phase::Running, 11, 60));
        assert_eq!(held(&hub), (vec![], vec![]));
        // The same epoch said again moves nothing.
        hub.told(delivery(0, 3, "atlas", "task", &[1], None, "Of the epoch that runs."));
        hub.told(said(wire::Phase::Running, 11, 70));
        assert_eq!(held(&hub).0, ["0.3"]);
    }

    /// A judgment is of one charter, and stands while that charter is
    /// before this instance. The charter to judge is taken once, by
    /// whoever judges it; another charter's judgment goes when a new one
    /// arrives; and once the service says that no charter is before the
    /// instance (the epoch began, the invitation was declined or fell
    /// away), neither the question nor the answer is kept.
    #[test]
    fn the_hub_drops_a_judgment_with_the_charter_it_was_of() {
        let hub = Hub::new();
        hub.up(FakeLink::new(1));
        let invited = |seq: u64, phase: wire::Phase| wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(wire::Snapshot { seq, phase: phase as i32, ..Default::default() })) };
        hub.told(invited(1, wire::Phase::Invited));
        let before = |charter: &[u8]| wire::CharterBefore { charter: charter.to_vec(), member: 1, leads: false };
        let sha = sha256_of;
        let none = || Checked::NoVerdict { judge: "Native · m".into(), why: "x".into() };

        let by_the_service = |charter: &[u8]| Some(ToJudge { before: before(charter), on_a_word: false });
        hub.judge(before(b"one"));
        assert_eq!(hub.take_to_judge(), by_the_service(b"one"));
        assert_eq!(hub.take_to_judge(), None, "taken once");
        hub.set_clearance(sha(b"one"), none());
        assert_eq!((hub.clearance(&sha(b"one")), hub.clearance(&sha(b"two"))), (Some(none()), None));
        // The same charter asked about again keeps its judgment until the new one is in.
        hub.judge(before(b"one"));
        assert_eq!(hub.clearance(&sha(b"one")), Some(none()));
        // Another charter: the judgment of the first is none of it.
        hub.judge(before(b"two"));
        assert_eq!(hub.clearance(&sha(b"one")), None);

        // What was asked for while the soul was asked is answered with what came of it.
        hub.set_clearance(sha(b"two"), Checked::Failed("x".into()));
        assert_eq!(hub.take_to_judge(), None);
        hub.judge(before(b"two"));
        hub.told(invited(2, wire::Phase::Invited));
        assert!(hub.clearance(&sha(b"two")).is_some(), "kept while a charter is before the instance");
        // A stream that is down says nothing of the charter: both stay, and nothing is judged until it is back.
        hub.down();
        assert_eq!((hub.take_to_judge(), hub.clearance(&sha(b"two"))), (None, Some(Checked::Failed("x".into()))));
        hub.up(FakeLink::new(1));
        hub.told(invited(1, wire::Phase::Invited));
        assert_eq!((hub.take_to_judge(), hub.clearance(&sha(b"two"))), (by_the_service(b"two"), Some(Checked::Failed("x".into()))));
        // Nor does a service that is starting: it holds the charter still, and says so once its node is up.
        hub.judge(before(b"two"));
        hub.told(invited(2, wire::Phase::Starting));
        assert_eq!((hub.take_to_judge(), hub.clearance(&sha(b"two"))), (None, Some(Checked::Failed("x".into()))));
        assert_eq!(hub.is_before(b"two"), None, "it says nothing of what is before this instance");
        hub.told(invited(3, wire::Phase::Invited));
        assert_eq!((hub.take_to_judge(), hub.clearance(&sha(b"two"))), (by_the_service(b"two"), Some(Checked::Failed("x".into()))));
        // The operator's word on a charter holds until it is asked about, whatever the service says of it meanwhile.
        let on_a_word = |charter: &[u8]| Some(ToJudge { before: before(charter), on_a_word: true });
        hub.ask_again(before(b"two"));
        hub.judge(before(b"two"));
        assert_eq!(hub.take_to_judge(), on_a_word(b"two"));
        // One that was taken and is put back takes its word with it, though the service asked for the charter since.
        hub.judge(before(b"two"));
        hub.put_back(on_a_word(b"two").unwrap());
        assert_eq!(hub.take_to_judge(), on_a_word(b"two"));
        // Where another charter came since, the one put back is gone, and its word with it.
        hub.judge(before(b"three"));
        hub.put_back(on_a_word(b"two").unwrap());
        assert_eq!(hub.take_to_judge(), by_the_service(b"three"));
        for (seq, phase) in [(4, wire::Phase::Idle), (5, wire::Phase::Running), (6, wire::Phase::Ended)] {
            hub.set_clearance(sha(b"two"), none());
            hub.judge(before(b"two"));
            hub.told(invited(seq, phase));
            assert_eq!((hub.take_to_judge(), hub.clearance(&sha(b"two"))), (None, None), "{phase:?}");
        }
    }

    /// The hub's standing is off until the service's stream is up, follows
    /// what the service then says, the operator's own pause and embrad's
    /// record, and is off again when the stream goes down: with it goes
    /// everything the service said, and what it had handed over, which it
    /// hands over again.
    #[tokio::test]
    async fn the_hubs_standing_follows_the_stream_and_what_it_carries() {
        let hub = Hub::new();
        let mut seen = hub.subscribe();
        assert_eq!(hub.standing(), Standing::Off(Off::Away("the swarm service does not answer".to_string())));
        assert!(hub.status(None, 20, Instant::now()).unwrap().is_none() && hub.link().is_none());

        hub.set_status(Some(Status::of(ServiceState::Running)));
        assert_eq!(hub.standing(), Standing::Off(Off::Away("the swarm service is starting".to_string())));
        let link = FakeLink::new(1);
        hub.up(link.clone());
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(running(1))) });
        assert_eq!(hub.standing(), Standing::Running(place(Role::Member)));
        assert!(seen.has_changed().unwrap());
        seen.mark_unchanged();
        assert_eq!(hub.turns(Instant::now()), (0, 20), "the bound is the epoch's");

        hub.set_paused_here(true);
        assert_eq!(hub.standing(), Standing::Paused(place(Role::Member), Pause::Here));
        hub.set_paused_here(true);
        assert!(hub.paused_here());
        hub.set_paused_here(false);
        assert!(!hub.paused_here());
        hub.told(delivery(0, 7, "atlas", "task", &[1], None, "Read K7."));
        assert_eq!(hub.owed().len(), 1);
        hub.told(delivery(0, 7, "atlas", "task", &[1], None, "Read K7."));
        assert_eq!(hub.owed().len(), 1, "handed over twice, owed once");

        hub.set_status(Some(Status::of(ServiceState::Off)));
        assert_eq!(hub.standing(), Standing::Off(Off::Switched), "embrad's word comes first");
        hub.set_status(Some(Status::of(ServiceState::Running)));
        hub.down();
        assert_eq!(hub.standing(), Standing::Off(Off::Away("the swarm service is starting".to_string())));
        assert!(hub.owed().is_empty() && hub.link().is_none() && hub.with_view(|_| ()).is_none());
    }

    /// What the service hands over is owed until the brain says it took
    /// it; the service is told then, once for each, and what was withdrawn
    /// is owed no more without a word.
    #[tokio::test]
    async fn an_arrival_is_owed_until_it_is_acknowledged_and_the_service_is_told() {
        let (hub, link) = hub_in_epoch(1);
        hub.told(delivery(0, 7, "atlas", "task", &[1], None, "Read K7."));
        hub.told(delivery(2, 3, "cirrus", "finding", &[], None, "The cold shelf has no index."));
        hub.told(delivery(0, 8, "atlas", "task", &[1], None, "Then K8."));
        let owed = hub.owed();
        assert_eq!(owed.iter().map(|a| a.id.to_string()).collect::<Vec<_>>(), ["0.7", "2.3", "0.8"]);
        assert_eq!((owed[0].from_name.as_str(), owed[0].kind.as_str(), owed[0].body.as_str(), owed[0].to.as_slice(), owed[0].re), ("atlas", "task", "Read K7.", &[1u32][..], None));

        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Withdrawn(wire::EntryRef { author: 0, seq: 8 })) });
        assert_eq!(hub.owed().len(), 2, "an entry that is not in effect after all");
        hub.ack(&[MsgId { author: 0, seq: 7 }, MsgId { author: 9, seq: 9 }]);
        assert_eq!(hub.owed().iter().map(|a| a.id.to_string()).collect::<Vec<_>>(), ["2.3"]);
        let told = link.told.lock().unwrap().clone();
        assert_eq!(told, [wire::BrainUp { up: Some(wire::brain_up::Up::Ack(wire::EntryRef { author: 0, seq: 7 })) }], "the one that was owed, and no other");
    }

    /// `swarm_status`'s picture of the epoch: the epoch with its state and
    /// the bound's use, the members, the tasks with what became of each,
    /// the frame, and the newest messages and findings apart. A section is
    /// one of the six.
    #[tokio::test]
    async fn the_status_shows_the_epoch_its_members_its_tasks_and_the_newest_messages() {
        let (hub, _link) = hub_in_epoch(0);
        for (seq, change) in [
            (11, entry(0, 3, "task", &[1], None, "Read K7 and list its gaps.")),
            (12, entry(0, 4, "task", &[2], None, "Read K8.")),
            (13, entry(1, 2, "report", &[0], Some((0, 3)), "K7 has two gaps.")),
            (14, entry(2, 1, "finding", &[], None, "The cold shelf has no index.")),
            (15, entry(0, 5, "task", &[1], None, "Read K9.")),
            (16, entry(1, 3, "decline", &[0], Some((0, 5)), "My soul keeps K9 closed.")),
        ] {
            hub.told(event(seq, Change::Entry(change)));
        }
        let now = Instant::now();
        assert!(hub.take_turn(now));
        assert_eq!(hub.next_slot(now), None, "one of twenty turns is used: the next may start now");
        let all = hub.status(None, 20, now).unwrap().unwrap();
        assert_eq!(
            all["epoch"],
            json!({"id": "3f9a1c2e77b0", "name": "survey", "goal": "Map the three archives and say where they disagree.", "state": "running", "role": "leader", "leader": "atlas", "bound": 20, "turns_this_hour": 1})
        );
        assert_eq!(all["members"][0], json!({"name": "atlas", "role": "leader", "state": "this instance", "intelligence": "idle"}));
        assert_eq!(all["members"][2], json!({"name": "cirrus", "role": "member", "state": "up", "intelligence": "idle"}));
        assert_eq!(
            all["tasks"],
            json!([
                {"id": "0.3", "kind": "task", "to": "boreas", "state": "reported", "answers": ["1.2"]},
                {"id": "0.4", "kind": "task", "to": "cirrus", "state": "waiting", "waiting_for": ["cirrus"]},
                {"id": "0.5", "kind": "task", "to": "boreas", "state": "declined", "answers": ["1.3"]}
            ])
        );
        assert_eq!(all["frame"], json!({"version": 0, "terms": [], "kinds": []}));
        assert_eq!(all["findings"], json!([{"id": "2.1", "kind": "finding", "from": "cirrus", "to": "all", "at": "2027-01-15T08:00:00Z", "body": "The cold shelf has no index.", "held_by": []}]));
        let messages = all["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5, "everything of the work but the finding");
        assert_eq!(messages[2], json!({"id": "1.2", "kind": "report", "from": "boreas", "to": "atlas", "at": "2027-01-15T08:00:00Z", "body": "K7 has two gaps.", "in_reply_to": "0.3", "held_by": []}));

        // The newest two, oldest first; and one section alone.
        let two = hub.status(Some("messages"), 2, now).unwrap().unwrap();
        assert_eq!(two.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()), Some(vec!["messages".to_string()]));
        assert_eq!(two["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>(), ["0.5", "1.3"]);
        assert_eq!(hub.status(Some("gossip"), 20, now).unwrap_err(), "section is one of epoch, members, tasks, frame, messages, findings, records; \"gossip\" is none of them");

        // A message longer than what an entry shows says so.
        let mut long = entry(1, 4, "report", &[0], Some((0, 4)), "start of it");
        long.bytes = 90_000;
        hub.told(event(17, Change::Entry(long)));
        let last = hub.status(Some("messages"), 1, now).unwrap().unwrap();
        assert_eq!(last["messages"][0]["cut"], "the message is 90000 bytes: swarm_status with this id shows it whole");
    }

    /// The epoch's state in words, as the standing has it.
    #[tokio::test]
    async fn the_epochs_state_is_said_in_words() {
        let (hub, _link) = hub_in_epoch(1);
        let state = |hub: &Hub| hub.status(Some("epoch"), 1, Instant::now()).unwrap().unwrap()["epoch"]["state"].as_str().unwrap().to_string();
        assert_eq!(state(&hub), "running");
        hub.set_paused_here(true);
        assert_eq!(state(&hub), "running; this instance's swarm turns are paused by its operator");
        hub.set_paused_here(false);
        let change = |phase: wire::Phase, end: wire::Outcome, reason: &str, left: bool| {
            let mut snapshot = running(1);
            let epoch = snapshot.epoch.as_mut().unwrap();
            epoch.end = end as i32;
            epoch.reason = reason.into();
            epoch.left = left;
            Change::Epoch(wire::EpochChange { phase: phase as i32, this: snapshot.this, epoch: snapshot.epoch, charter: Vec::new(), note: String::new() })
        };
        hub.told(event(11, change(wire::Phase::Paused, wire::Outcome::Unspecified, "", false)));
        assert_eq!(state(&hub), "paused by the leader");
        hub.told(event(12, change(wire::Phase::Ended, wire::Outcome::Satisfied, "The map is whole.", false)));
        assert_eq!(state(&hub), "ended: satisfied (The map is whole.)");
        hub.told(event(13, change(wire::Phase::Ended, wire::Outcome::Voided, "", false)));
        assert_eq!(state(&hub), "ended: voided by an operator");
        hub.told(event(14, change(wire::Phase::Ended, wire::Outcome::Unspecified, "", true)));
        assert_eq!(state(&hub), "this instance is no member of it any more");
    }

    /// `swarm_await` with ids waits until each has its answer: a message
    /// of another member's that names it. An answer that came before the
    /// wait began is found at once, one that comes during it ends it, and
    /// a wait that runs out says which ids are still unanswered. Time is
    /// the test's own: only the deadline ends a wait nothing answers.
    #[tokio::test(start_paused = true)]
    async fn a_wait_for_answers_ends_when_each_id_has_one_or_at_its_deadline() {
        let (hub, _link) = hub_in_epoch(0);
        let (a, b) = (MsgId { author: 0, seq: 3 }, MsgId { author: 0, seq: 4 });
        let in_secs = |secs: u64| tokio::time::Instant::now() + Duration::from_secs(secs);

        // The answer to the first is here already.
        hub.told(delivery(1, 2, "boreas", "report", &[0], Some((0, 3)), "K7 has two gaps."));
        let waited = hub.wait(&[a], in_secs(300)).await.unwrap();
        assert_eq!((waited.arrived.len(), waited.arrived[0].arrival.body.as_str(), waited.waiting_for.len(), waited.timed_out), (1, "K7 has two gaps.", 0, false));

        // The answer to the second comes while the wait runs.
        let waiting = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.wait(&[a, b], tokio::time::Instant::now() + Duration::from_secs(300)).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "one id has no answer yet");
        hub.told(delivery(2, 5, "cirrus", "finding", &[], None, "Unrelated."));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "a message that answers neither ends nothing");
        hub.told(delivery(2, 6, "cirrus", "decline", &[0], Some((0, 4)), "Not mine to read."));
        let waited = waiting.await.unwrap().unwrap();
        assert_eq!(waited.arrived.iter().map(|a| a.arrival.id.to_string()).collect::<Vec<_>>(), ["1.2", "2.6"]);
        assert!(waited.waiting_for.is_empty() && !waited.timed_out);

        // Nothing answers: the deadline ends it, and it says what is missing.
        let c = MsgId { author: 0, seq: 9 };
        let started = tokio::time::Instant::now();
        let waited = hub.wait(&[a, c], in_secs(120)).await.unwrap();
        assert_eq!(tokio::time::Instant::now() - started, Duration::from_secs(120));
        assert_eq!((waited.arrived.len(), waited.waiting_for.iter().map(|owing| owing.id).collect::<Vec<_>>(), waited.timed_out), (1, vec![c], true));

        // What a turn read this way is acknowledged when the turn is saved, and read again when it was not.
        assert_eq!(hub.owed().len(), 3);
        hub.turn_over(false);
        assert_eq!(hub.owed().len(), 3, "a turn that was not saved took nothing");
        let _ = hub.wait(&[a, b], in_secs(1)).await.unwrap();
        hub.turn_over(true);
        assert_eq!(hub.owed().iter().map(|a| a.id.to_string()).collect::<Vec<_>>(), ["2.5"], "the two answers were taken; the finding nobody read is still owed");
        // And an answer that was taken is still found by a later wait.
        let waited = hub.wait(&[a], in_secs(1)).await.unwrap();
        assert_eq!((waited.arrived.len(), waited.timed_out), (1, false));
    }

    /// A poll asks every other member, and a wait for it ends when each has
    /// answered: one answer is not all of them, a finding in reply answers
    /// nothing, and a wait that runs out names who has not answered. A
    /// member that is no member any more is not waited for, and is said so.
    /// Time is the test's own.
    #[tokio::test(start_paused = true)]
    async fn a_poll_waits_for_every_member_it_asked() {
        let (hub, _link) = hub_in_epoch(1);
        let in_secs = |secs: u64| tokio::time::Instant::now() + Duration::from_secs(secs);
        let poll = MsgId { author: 1, seq: 3 };
        hub.told(event(11, Change::Entry(entry(1, 3, "poll", &[], None, "Which archive is the oldest?"))));
        hub.told(delivery(0, 4, "atlas", "answer", &[1], Some((1, 3)), "K7."));
        hub.told(delivery(2, 5, "cirrus", "finding", &[], Some((1, 3)), "A note on the poll, for every member."));
        let waited = hub.wait(&[poll], in_secs(60)).await.unwrap();
        assert_eq!(waited.arrived.iter().map(|a| a.arrival.id.to_string()).collect::<Vec<_>>(), ["0.4"], "a finding answers nothing");
        assert_eq!((waited.waiting_for, waited.timed_out), (vec![Owing { id: poll, from: Some(vec!["cirrus".to_string()]), waits: true }], true));

        // The second answer ends the wait; the first is said to be one this turn has.
        let waiting = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.wait(&[poll], tokio::time::Instant::now() + Duration::from_secs(60)).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "cirrus has not answered");
        hub.told(delivery(2, 6, "cirrus", "answer", &[1], Some((1, 3)), "K9."));
        let waited = waiting.await.unwrap().unwrap();
        assert_eq!(waited.arrived.iter().map(|a| (a.arrival.id.to_string(), a.seen)).collect::<Vec<_>>(), [("0.4".to_string(), Some(SEEN_IN_TURN)), ("2.6".to_string(), None)]);
        assert!(waited.waiting_for.is_empty() && !waited.timed_out);

        // A member that left can answer nothing: the wait does not go on for it.
        let ask = MsgId { author: 1, seq: 7 };
        hub.told(event(12, Change::Entry(entry(1, 7, "ask", &[2], None, "Where is K9?"))));
        hub.told(event(13, Change::Member(member(2, "cirrus", false, wire::MemberLink::Out))));
        let started = tokio::time::Instant::now();
        let waited = hub.wait(&[ask], in_secs(60)).await.unwrap();
        assert_eq!(tokio::time::Instant::now() - started, Duration::ZERO, "nothing can answer it");
        assert_eq!((waited.waiting_for, waited.timed_out), (vec![Owing { id: ask, from: Some(vec!["cirrus (no member any more)".to_string()]), waits: false }], false));
    }

    /// A message older than the entries the view keeps is read from the
    /// service for whom it asked, and the wait counts each of them as it
    /// does for a newer one: one answer ended it (the swarm tracker's #31
    /// and #48). Time is the test's own.
    #[tokio::test(start_paused = true)]
    async fn a_wait_on_a_message_older_than_the_kept_entries_counts_each_member_it_asked() {
        let (hub, link) = hub_in_epoch(1);
        let in_secs = |secs: u64| tokio::time::Instant::now() + Duration::from_secs(secs);
        let poll = MsgId { author: 1, seq: 3 };
        assert!(hub.with_view(|view| view.entry(poll).is_none()).unwrap(), "not among the entries kept");
        let body = wire::EnvelopeBody { author: 1, seq: 3, kind: "poll".into(), to: Vec::new(), payload: b"Which archive is the oldest?".to_vec(), ..Default::default() };
        link.entries.lock().unwrap().push(wire::ReadEntry { body: Some(body), judged: true, refused: String::new() });
        hub.told(delivery(0, 4, "atlas", "answer", &[1], Some((1, 3)), "K7."));
        let waited = hub.wait(&[poll], in_secs(60)).await.unwrap();
        assert_eq!(waited.arrived.iter().map(|a| a.arrival.id.to_string()).collect::<Vec<_>>(), ["0.4"]);
        assert_eq!((waited.waiting_for, waited.timed_out), (vec![Owing { id: poll, from: Some(vec!["cirrus".to_string()]), waits: true }], true), "cirrus owes it still");
        hub.told(delivery(2, 6, "cirrus", "answer", &[1], Some((1, 3)), "K9."));
        let waited = hub.wait(&[poll], in_secs(60)).await.unwrap();
        assert!(waited.waiting_for.is_empty() && !waited.timed_out && waited.arrived.len() == 2);
    }

    /// Two swarm turns in a row whose model call failed make the brain say
    /// it does not answer, until a call completes.
    #[test]
    fn two_failed_calls_in_a_row_make_the_brain_say_it_does_not_answer_until_one_completes() {
        let hub = Hub::new();
        hub.call_ended(true);
        assert!(!hub.not_answering(), "one failed call is not two");
        hub.call_ended(false);
        hub.call_ended(true);
        assert!(!hub.not_answering(), "a call completed between the two");
        hub.call_ended(true);
        assert!(hub.not_answering(), "two in a row");
        hub.call_ended(true);
        assert!(hub.not_answering());
        hub.call_ended(false);
        assert!(!hub.not_answering(), "a call that completes answers again");
    }

    /// The count is an epoch's: the calls that failed in one that is over
    /// say nothing of the next, whose leader was otherwise unable from its
    /// first moment and lost the lead before a swarm turn of its own ran.
    #[test]
    fn the_calls_that_failed_in_one_epoch_say_nothing_of_the_next() {
        for phase in [wire::Phase::Ended, wire::Phase::Idle, wire::Phase::Forming, wire::Phase::Invited] {
            let (hub, _link) = hub_in_epoch(1);
            hub.call_ended(true);
            hub.call_ended(true);
            assert!(hub.not_answering(), "two in a row, in the epoch");
            let mut said = running(1);
            said.seq = 40;
            said.phase = phase as i32;
            hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(said)) });
            assert!(!hub.not_answering(), "{phase:?}: the epoch is over, and its count with it");
        }
        // While the epoch goes on the count stands, whatever the service says again.
        let (hub, _link) = hub_in_epoch(1);
        hub.call_ended(true);
        hub.call_ended(true);
        let mut said = running(1);
        said.seq = 41;
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(said)) });
        assert!(hub.not_answering(), "a snapshot of the running epoch clears nothing");
    }

    /// What an operator asked of an epoch's session (`/swarm roll now`) is
    /// asked of that epoch's: it ends with the epoch, and stands while the
    /// epoch goes on, until the runner answers it.
    #[test]
    fn a_move_of_the_session_that_was_asked_for_ends_with_its_epoch() {
        for phase in [wire::Phase::Ended, wire::Phase::Idle, wire::Phase::Forming, wire::Phase::Invited] {
            let (hub, _link) = hub_in_epoch(1);
            hub.ask_roll();
            assert!(hub.roll_asked());
            let mut said = running(1);
            said.seq = 40;
            said.phase = phase as i32;
            hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(said)) });
            assert!(!hub.roll_asked(), "{phase:?}: the epoch is over, and what was asked of its session with it");
        }
        let (hub, _link) = hub_in_epoch(1);
        hub.ask_roll();
        let mut said = running(1);
        said.seq = 41;
        said.phase = wire::Phase::Paused as i32;
        hub.told(wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(said)) });
        assert!(hub.roll_asked(), "a pause of the epoch's work ends nothing: the move is made when the work goes on");
        hub.roll_answered();
        assert!(!hub.roll_asked());
    }

    /// Whom an old message asked is read inside the wait's own deadline: a
    /// service that is slow to say it ends the wait at its deadline, never
    /// after the read (the swarm tracker's #63: the reads ran before the
    /// deadline was waited for, and a call could pass its bound by their
    /// time). Time is the test's own.
    #[tokio::test(start_paused = true)]
    async fn a_wait_ends_at_its_deadline_though_the_service_is_slow_to_say_whom_an_old_message_asked() {
        let (hub, link) = hub_in_epoch(1);
        let poll = MsgId { author: 1, seq: 3 };
        assert!(hub.with_view(|view| view.entry(poll).is_none()).unwrap(), "not among the entries kept");
        *link.read_after.lock().unwrap() = Some(Duration::from_secs(20));
        let start = tokio::time::Instant::now();
        let waited = hub.wait(&[poll], start + Duration::from_secs(5)).await.unwrap();
        assert!(waited.timed_out, "the wait ran out");
        assert!(start.elapsed() <= Duration::from_secs(5), "the wait ends at its deadline, not after the read: {:?}", start.elapsed());
    }

    /// A machine that is out of the epoch is waited for by no message: a
    /// task to every member is reported by the members that remain, as the
    /// page shows it, and the leader's header counts it as open no more.
    /// A task to all stayed waiting for good once one invited machine had
    /// declined, left or been removed. One that named the machine, and has
    /// no answer, still waits: for nobody, which is the leader's sign to
    /// give it to another.
    #[test]
    fn a_task_waits_for_no_machine_that_is_out_of_the_epoch() {
        let (hub, _link) = hub_in_epoch(0);
        let tasks = || hub.status(Some("tasks"), 20, Instant::now()).unwrap().unwrap()["tasks"].clone();
        hub.told(event(11, Change::Entry(entry(0, 3, "task", &[], None, "Map your archive."))));
        hub.told(event(12, Change::Entry(entry(1, 2, "report", &[0], Some((0, 3)), "K7 is mapped."))));
        hub.told(event(13, Change::Entry(entry(0, 4, "task", &[2], None, "Read the cold shelf."))));
        assert_eq!(tasks()[0], json!({"id": "0.3", "kind": "task", "to": "all", "state": "waiting", "answers": ["1.2"], "waiting_for": ["cirrus"]}));
        assert!(hub.leader_header().unwrap().contains(" 2 open tasks, "), "{:?}", hub.leader_header());

        hub.told(event(14, Change::Member(member(2, "cirrus", false, wire::MemberLink::Out))));
        assert_eq!(
            tasks(),
            json!([
                {"id": "0.3", "kind": "task", "to": "all", "state": "reported", "answers": ["1.2"]},
                {"id": "0.4", "kind": "task", "to": "cirrus", "state": "waiting"}
            ])
        );
        assert!(hub.leader_header().unwrap().contains(" 1 open task, "), "{:?}", hub.leader_header());
    }

    /// A task to every member is reported once each has reported; until
    /// then it waits, naming who has not answered. An ask and a poll are
    /// listed the same way, a finding in reply answers nothing, and a task
    /// one member declined is answered, not reported. The leader's header
    /// counts the tasks that wait.
    #[test]
    fn a_task_to_every_member_is_reported_when_each_has_answered() {
        let (hub, _link) = hub_in_epoch(0);
        let tasks = || hub.status(Some("tasks"), 20, Instant::now()).unwrap().unwrap()["tasks"].clone();
        hub.told(event(11, Change::Entry(entry(0, 3, "task", &[], None, "Map your archive."))));
        hub.told(event(12, Change::Entry(entry(1, 2, "report", &[0], Some((0, 3)), "K7 is mapped."))));
        hub.told(event(13, Change::Entry(entry(2, 1, "finding", &[], Some((0, 3)), "The cold shelf has no index."))));
        hub.told(event(14, Change::Entry(entry(1, 3, "ask", &[2], None, "Where is K9?"))));
        assert_eq!(
            tasks(),
            json!([
                {"id": "0.3", "kind": "task", "to": "all", "state": "waiting", "answers": ["1.2"], "waiting_for": ["cirrus"]},
                {"id": "1.3", "kind": "ask", "to": "cirrus", "state": "waiting", "waiting_for": ["cirrus"]}
            ])
        );
        assert!(hub.leader_header().unwrap().contains(" 1 open task, "), "{:?}", hub.leader_header());
        hub.told(event(15, Change::Entry(entry(2, 2, "report", &[0], Some((0, 3)), "K9 is mapped."))));
        hub.told(event(16, Change::Entry(entry(2, 3, "answer", &[1], Some((1, 3)), "On the cold shelf."))));
        assert_eq!(
            tasks(),
            json!([
                {"id": "0.3", "kind": "task", "to": "all", "state": "reported", "answers": ["1.2", "2.2"]},
                {"id": "1.3", "kind": "ask", "to": "cirrus", "state": "answered", "answers": ["2.3"]}
            ])
        );
        assert!(hub.leader_header().unwrap().contains(" 0 open tasks, "), "{:?}", hub.leader_header());
        hub.told(event(17, Change::Entry(entry(0, 4, "task", &[1, 2], None, "Compare the two maps."))));
        hub.told(event(18, Change::Entry(entry(1, 4, "report", &[0], Some((0, 4)), "They agree."))));
        hub.told(event(19, Change::Entry(entry(2, 4, "decline", &[0], Some((0, 4)), "Not mine to read."))));
        assert_eq!(tasks()[2], json!({"id": "0.4", "kind": "task", "to": "boreas, cirrus", "state": "answered", "answers": ["1.4", "2.4"]}));
    }

    /// An answer the running turn or an earlier one already has is
    /// returned to a wait for it with words that say so: returned by an
    /// earlier wait of this turn, read by an earlier turn. One this turn
    /// has not seen says nothing.
    #[tokio::test(start_paused = true)]
    async fn an_answer_from_an_earlier_turn_is_marked_as_one() {
        let (hub, _link) = hub_in_epoch(0);
        let in_secs = |secs: u64| tokio::time::Instant::now() + Duration::from_secs(secs);
        let task = MsgId { author: 0, seq: 3 };
        hub.told(event(11, Change::Entry(entry(0, 3, "task", &[1], None, "Read K7."))));
        hub.told(event(12, Change::Entry(entry(1, 2, "report", &[0], Some((0, 3)), "K7 has two gaps."))));
        hub.told(delivery(1, 2, "boreas", "report", &[0], Some((0, 3)), "K7 has two gaps."));
        let seen = |waited: Waited| waited.arrived.iter().map(|a| a.seen).collect::<Vec<_>>();
        assert_eq!(seen(hub.wait(&[task], in_secs(5)).await.unwrap()), [None]);
        assert_eq!(seen(hub.wait(&[task], in_secs(5)).await.unwrap()), [Some(SEEN_IN_TURN)]);
        hub.turn_over(true);
        let later = hub.wait(&[task], in_secs(5)).await.unwrap();
        assert_eq!((later.arrived[0].arrival.body.as_str(), later.arrived[0].seen), ("K7 has two gaps.", Some(SEEN_BEFORE)), "the arrival kept, whole");
    }

    /// The reports a leader's turn carries in its block are not returned as
    /// news by a wait in that turn, and a wait for the task they answer says
    /// that the turn has them in its block. A turn that carries nothing is
    /// told of them.
    #[tokio::test(start_paused = true)]
    async fn a_wait_in_a_reports_turn_does_not_return_its_own_batch() {
        let (hub, _link) = hub_in_epoch(0);
        let in_secs = |secs: u64| tokio::time::Instant::now() + Duration::from_secs(secs);
        hub.told(event(11, Change::Entry(entry(0, 3, "task", &[1], None, "Read K7."))));
        hub.told(delivery(1, 2, "boreas", "report", &[0], Some((0, 3)), "K7 has two gaps."));
        hub.told(delivery(2, 1, "cirrus", "finding", &[], None, "The cold shelf has no index."));
        hub.turn_carries(&[MsgId { author: 1, seq: 2 }]);
        let next = hub.wait(&[], in_secs(5)).await.unwrap();
        assert_eq!(next.arrived.iter().map(|a| a.arrival.id.to_string()).collect::<Vec<_>>(), ["2.1"], "the finding is news; the report is in the block");
        assert!(hub.wait(&[], in_secs(5)).await.unwrap().timed_out, "nothing else is news");
        let asked = hub.wait(&[MsgId { author: 0, seq: 3 }], in_secs(5)).await.unwrap();
        assert_eq!((asked.arrived[0].arrival.id.to_string(), asked.arrived[0].seen, asked.timed_out), ("1.2".to_string(), Some(SEEN_IN_BLOCK), false));
        hub.turn_over(false);
        let next = hub.wait(&[], in_secs(5)).await.unwrap();
        assert_eq!(next.arrived[0].arrival.id.to_string(), "1.2", "a turn that carries nothing is told of it");
    }

    /// An acknowledgement the stream did not carry is told once the stream
    /// is up again; an arrival the service hands over again after it was
    /// taken here is acknowledged again and owed nothing; and what a turn
    /// read before the stream dropped is acknowledged when the turn is
    /// saved.
    #[tokio::test(start_paused = true)]
    async fn an_ack_lost_with_the_stream_is_sent_again() {
        let (hub, link) = hub_in_epoch(0);
        let acks = |link: &FakeLink| link.told.lock().unwrap().iter().filter_map(|up| if let Some(wire::brain_up::Up::Ack(at)) = &up.up { Some(MsgId::of(at).to_string()) } else { None }).collect::<Vec<_>>();
        let snapshot = || wire::BrainDown { down: Some(wire::brain_down::Down::Snapshot(running(0))) };
        let report = || delivery(1, 2, "boreas", "report", &[0], Some((0, 3)), "K7 has two gaps.");
        hub.told(report());
        *link.deaf.lock().unwrap() = true;
        hub.ack(&[MsgId { author: 1, seq: 2 }]);
        assert!(acks(&link).is_empty() && hub.owed().is_empty(), "taken here, and not heard by the service");
        hub.down();
        let again = FakeLink::new(0);
        hub.up(again.clone());
        assert_eq!(acks(&again), ["1.2"], "told once the stream is up");
        hub.told(snapshot());
        hub.told(report());
        assert!(hub.owed().is_empty(), "handed over again, and owed nothing");
        assert_eq!(acks(&again), ["1.2", "1.2"], "and acknowledged again");
        hub.ack(&[MsgId { author: 1, seq: 2 }]);
        assert_eq!(acks(&again).len(), 2, "told once each time it is handed over");

        // A turn reads an answer and the stream drops: the saved turn
        // acknowledges it before the service has handed it over again, and
        // what it hands over then is owed nothing.
        let answer = || delivery(2, 3, "cirrus", "answer", &[0], Some((0, 5)), "On the cold shelf.");
        hub.told(answer());
        assert_eq!(hub.wait(&[MsgId { author: 0, seq: 5 }], tokio::time::Instant::now() + Duration::from_secs(5)).await.unwrap().arrived.len(), 1);
        hub.down();
        let third = FakeLink::new(0);
        hub.up(third.clone());
        hub.turn_over(true);
        assert_eq!(acks(&third), ["2.3"], "what the turn read is taken");
        hub.told(snapshot());
        hub.told(answer());
        assert_eq!((acks(&third), hub.owed().len()), (vec!["2.3".to_string(), "2.3".to_string()], 0));
    }

    /// Without ids `swarm_await` returns the next message that answers one
    /// of this instance's or is a finding, each once. Work that expects an
    /// answer is never returned: it starts a turn of its own. An answer
    /// that reached this instance only as an entry of the log, the start of
    /// its text, is found too.
    #[tokio::test(start_paused = true)]
    async fn a_wait_without_ids_returns_the_next_answer_or_finding_and_never_new_work() {
        let (hub, _link) = hub_in_epoch(1);
        let in_secs = |secs: u64| tokio::time::Instant::now() + Duration::from_secs(secs);
        hub.told(delivery(0, 7, "atlas", "task", &[1], None, "Read K7."));
        hub.told(delivery(2, 2, "cirrus", "ask", &[1], Some((1, 4)), "Which K7?"));
        hub.told(delivery(2, 3, "cirrus", "answer", &[0], Some((0, 6)), "An answer to atlas, sent to all."));
        let waited = hub.wait(&[], in_secs(60)).await.unwrap();
        assert_eq!((waited.arrived.len(), waited.timed_out), (0, true), "a task, a question and another member's answer are none of them");

        hub.told(delivery(2, 4, "cirrus", "finding", &[], None, "The cold shelf has no index."));
        hub.told(delivery(0, 8, "atlas", "answer", &[1], Some((1, 4)), "The one on the cold shelf."));
        let first = hub.wait(&[], in_secs(60)).await.unwrap();
        let second = hub.wait(&[], in_secs(60)).await.unwrap();
        assert_eq!((first.arrived[0].arrival.id.to_string(), second.arrived[0].arrival.id.to_string()), ("2.4".to_string(), "0.8".to_string()), "oldest first, each once");
        assert!(hub.wait(&[], in_secs(5)).await.unwrap().timed_out);

        // An answer known only from the log's entries.
        let mine = MsgId { author: 1, seq: 9 };
        hub.told(event(11, Change::Entry(entry(0, 12, "answer", &[1], Some((1, 9)), "From the log."))));
        let waited = hub.wait(&[mine], in_secs(5)).await.unwrap();
        assert_eq!((waited.arrived[0].arrival.body.as_str(), waited.arrived[0].arrival.from_name.as_str(), waited.timed_out), ("From the log.", "atlas", false));

        // An epoch that no longer runs here ends the wait with nothing to say.
        hub.set_paused_here(true);
        assert!(hub.wait(&[mine], in_secs(5)).await.is_none());
    }

    /// The machines named for the next epoch and the frame drafted for it
    /// are the hub's to keep between the operator's command and the call
    /// to the service; a frame is a draft only while one is taken.
    #[tokio::test]
    async fn a_frame_is_a_draft_only_while_an_epoch_is_being_formed_here() {
        let hub = Hub::new();
        hub.set_invites(vec!["boreas".into(), "10.33.46.12:3347".into()]);
        assert_eq!(hub.invites(), ["boreas", "10.33.46.12:3347"]);
        let frame = wire::Frame { version: 0, terms: vec![wire::FrameTerm { term: "K7".into(), meaning: "The seventh archive.".into(), by: 0 }], kinds: Vec::new() };
        assert!(!hub.drafting() && !hub.draft(frame.clone()), "no epoch is being formed");
        hub.begin_draft();
        assert!(hub.drafting() && hub.draft(frame.clone()));
        assert_eq!(hub.end_draft(), Some(frame.clone()));
        assert!(!hub.drafting() && hub.end_draft().is_none() && !hub.draft(frame));
        hub.begin_draft();
        assert_eq!(hub.end_draft(), None, "a kickoff turn that drafted nothing");
    }

    fn ratified(seq: u64, version: u32) -> wire::BrainDown {
        let terms = vec![wire::FrameTerm { term: "K7".into(), meaning: "The seventh archive.".into(), by: 0 }];
        event(seq, Change::Frame(wire::Frame { version, terms, kinds: Vec::new() }))
    }

    /// A member's swarm turn hears of a frame that moved on since its block
    /// once a version, and then knows it; the leader, which writes the
    /// frame, hears nothing; outside a swarm turn nothing is said. (Embra's
    /// review of an epoch, 2026-12-12: a member worked a round against a
    /// frame that was no longer the epoch's, and nothing told it.)
    #[test]
    fn a_members_turn_hears_once_of_a_frame_that_moved_on_and_the_leader_never() {
        let (hub, _link) = hub_in_epoch(1);
        assert_eq!(hub.frame_news(), None, "no swarm turn runs");
        hub.turn_told(hub.with_view(|view| view.frame.clone()).unwrap());
        assert_eq!(hub.frame_news(), None, "the frame is the one the turn was told");
        hub.told(ratified(11, 1));
        let news = hub.frame_news().expect("the turn hears of it");
        assert!(news.starts_with("[The epoch's frame changed while this turn ran: it is version 1 now, and this turn knew version 0. Terms added: K7."), "{news}");
        assert_eq!(hub.frame_news(), None, "once a version");
        assert_eq!(hub.turn_untold(), None, "the turn knew the frame its answer goes under");
        assert_eq!(hub.frame_news(), None, "the turn's frame went with it");

        let (leader, _link) = hub_in_epoch(0);
        leader.turn_told(wire::Frame::default());
        leader.told(ratified(11, 1));
        assert_eq!((leader.frame_news(), leader.turn_untold()), (None, None));
    }

    /// A member's turn that never heard of the frame the epoch had by its
    /// end gives the versions for its answer: the one it knew and the one
    /// now.
    #[test]
    fn a_turn_that_never_heard_of_the_frame_the_epoch_had_at_its_end_gives_both_versions() {
        let (hub, _link) = hub_in_epoch(2);
        hub.turn_told(wire::Frame::default());
        hub.told(ratified(11, 1));
        hub.told(ratified(12, 2));
        assert_eq!(hub.turn_untold(), Some((0, 2)));
        assert_eq!(hub.turn_untold(), None, "taken once");
    }

    /// The epoch's own records are listed apart from the messages, each
    /// said in a line; a record read by its id is what it records and not
    /// its bytes; a record whose line was longer than its row says so.
    #[test]
    fn the_epochs_records_are_listed_and_each_is_read_as_what_it_records() {
        use prost::Message as _;
        let (hub, _link) = hub_in_epoch(0);
        let mut ratify = entry(0, 6, "ratify", &[], None, "frame version 1: terms K7; kinds none");
        ratify.work = false;
        let mut long = entry(0, 7, "ratify", &[], None, "frame version 2: terms K7, K8");
        (long.work, long.bytes) = (false, 4_000);
        for (seq, change) in [(11, entry(0, 3, "task", &[1], None, "Read K7.")), (12, ratify), (13, long)] {
            hub.told(event(seq, Change::Entry(change)));
        }
        let all = hub.status(None, 20, Instant::now()).unwrap().unwrap();
        assert_eq!(
            all["records"],
            json!([
                {"id": "0.6", "kind": "ratify", "from": "atlas", "to": "all", "at": "2027-01-15T08:00:00Z", "body": "frame version 1: terms K7; kinds none", "held_by": []},
                {"id": "0.7", "kind": "ratify", "from": "atlas", "to": "all", "at": "2027-01-15T08:00:00Z", "body": "frame version 2: terms K7, K8", "cut": "the record is said in 4000 bytes: swarm_status with this id shows it whole", "held_by": []}
            ])
        );
        assert_eq!(all["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(), ["0.3"], "a record is no message");

        let frame = wire::Frame { version: 1, terms: vec![wire::FrameTerm { term: "K7".into(), meaning: "m".into(), by: 0 }], kinds: Vec::new() };
        let body = wire::EnvelopeBody { author: 0, seq: 6, kind: "ratify".into(), wall_ms: 1_800_000_000_006, payload: wire::Ratify { proposal: None, frame: Some(frame) }.encode_to_vec(), ..Default::default() };
        let read = wire::ReadEntry { body: Some(body), ..Default::default() };
        let shown = hub.with_view(|view| whole(view, &read)).flatten().unwrap();
        assert_eq!(shown["body"].as_str(), Some("frame version 1: terms K7; kinds none"), "the frame it set, not its bytes");
        // An entry that is refused may name any word as its kind.
        let mut odd = entry(1, 9, &"k".repeat(5_000), &[], None, "x");
        odd.refused = "the frame declares no such kind".into();
        hub.told(event(14, Change::Entry(odd)));
        let listed = hub.status(Some("messages"), 20, Instant::now()).unwrap().unwrap();
        let kinds: Vec<usize> = listed["messages"].as_array().unwrap().iter().map(|row| row["kind"].as_str().unwrap().chars().count()).collect();
        assert_eq!(kinds, [4, 65], "a kind is a word, cut like one");
        // Read whole, a version of the frame is that frame, meanings and all.
        assert_eq!(shown["frame"], json!({"version": 1, "terms": [{"term": "K7", "meaning": "m", "by": "atlas"}], "kinds": []}));
    }

    /// The kinds of the epoch's own records stand in the status beside the
    /// built-in kinds: every one, with what it records and who writes it.
    #[test]
    fn the_record_kinds_stand_beside_the_built_in_kinds() {
        let (hub, _link) = hub_in_epoch(0);
        let frame = hub.status(Some("frame"), 20, Instant::now()).unwrap().unwrap();
        let kinds = frame["record_kinds"].as_array().unwrap();
        assert_eq!(
            kinds.iter().map(|kind| kind["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["key", "gone", "claim", "ratify", "remove", "rekey", "pause", "resume", "declare", "void"]
        );
        assert!(kinds.iter().all(|kind| !kind["records"].as_str().unwrap_or_default().is_empty() && !kind["written_by"].as_str().unwrap_or_default().is_empty()), "{kinds:?}");
        assert_eq!(kinds[3], json!({"name": "ratify", "records": "the frame's next version, which the leader sends as kind frame", "written_by": "the leader"}));
    }

    /// A message that is not in effect is listed, with why.
    #[test]
    fn a_refused_entry_is_listed_with_why() {
        let (hub, _link) = hub_in_epoch(0);
        let mut refused = entry(1, 4, "report", &[0], Some((0, 3)), "K7 has two gaps.");
        refused.refused = "its author was not in the epoch's term".into();
        let mut finding = entry(2, 1, "finding", &[], None, "The cold shelf has no index.");
        finding.refused = "the frame it was written under is not in effect".into();
        for (seq, change) in [(11, entry(0, 3, "task", &[1], None, "Read K7.")), (12, refused), (13, finding)] {
            hub.told(event(seq, Change::Entry(change)));
        }
        let all = hub.status(None, 20, Instant::now()).unwrap().unwrap();
        let messages = all["messages"].as_array().unwrap();
        assert_eq!(messages.iter().map(|m| m["id"].as_str().unwrap()).collect::<Vec<_>>(), ["0.3", "1.4"]);
        assert_eq!((messages[0].get("not_in_effect"), messages[1]["not_in_effect"].as_str()), (None, Some("its author was not in the epoch's term")));
        assert_eq!(all["findings"][0]["not_in_effect"].as_str(), Some("the frame it was written under is not in effect"));
        assert_eq!(all["tasks"], json!([{"id": "0.3", "kind": "task", "to": "boreas", "state": "waiting", "waiting_for": ["boreas"]}]), "a report not in effect answers nothing");
    }

    /// Every row says when its author wrote it, by its author's clock, and
    /// so does an entry read whole; an entry with no time says none.
    #[test]
    fn a_row_carries_its_authors_time() {
        let (hub, _link) = hub_in_epoch(0);
        let mut timeless = entry(1, 2, "finding", &[], None, "No clock here.");
        timeless.at_ms = 0;
        for (seq, change) in [(11, entry(0, 3, "task", &[1], None, "Read K7.")), (12, timeless)] {
            hub.told(event(seq, Change::Entry(change)));
        }
        let all = hub.status(None, 20, Instant::now()).unwrap().unwrap();
        assert_eq!(all["messages"][0]["at"].as_str(), Some("2027-01-15T08:00:00Z"));
        assert_eq!(all["findings"][0].get("at"), None, "no time is said as none");
        let body = wire::EnvelopeBody { author: 0, seq: 3, kind: "task".into(), wall_ms: 1_800_000_061_000, payload: b"Read K7.".to_vec(), ..Default::default() };
        let read = wire::ReadEntry { body: Some(body), ..Default::default() };
        assert_eq!(hub.with_view(|view| whole(view, &read)).flatten().unwrap()["at"].as_str(), Some("2027-01-15T08:01:01Z"));
    }

    /// A section of `swarm_status` comes with the part a model reads as
    /// belonging to it: the epoch with its members (three members asked the
    /// epoch for them, Embra's review of 2026-12-12), and the frame with the
    /// kinds every epoch has, each with its size, and the kinds of the
    /// epoch's own records, beside the frame so that a frame copied from it
    /// reads as one. The other sections come alone.
    #[test]
    fn a_section_comes_with_the_part_a_model_reads_as_belonging_to_it() {
        let (hub, _link) = hub_in_epoch(1);
        let now = std::time::Instant::now();
        let epoch = hub.status(Some("epoch"), 20, now).unwrap().unwrap();
        let keys = |value: &Value| value.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&epoch), ["epoch", "members"]);
        assert_eq!(epoch["members"].as_array().unwrap().iter().map(|member| member["name"].as_str().unwrap()).collect::<Vec<_>>(), ["atlas", "boreas", "cirrus"]);
        let frame = hub.status(Some("frame"), 20, now).unwrap().unwrap();
        assert_eq!(keys(&frame), ["built_in_kinds", "frame", "frame_held_by", "record_kinds"]);
        assert_eq!(frame["frame"], json!({"version": 0, "terms": [], "kinds": []}));
        assert_eq!(frame["frame_held_by"], json!(["atlas", "boreas", "cirrus"]), "version 0 is the charter's, which every member signed");
        let kind = |name: &str, from: &str, expects_answer: bool, max_bytes: usize| json!({"name": name, "from": from, "expects_answer": expects_answer, "max_bytes": max_bytes});
        assert_eq!(
            frame["built_in_kinds"],
            json!([
                kind("task", "leader", true, 64 << 10),
                kind("ask", "any", true, 64 << 10),
                kind("poll", "any", true, 64 << 10),
                kind("answer", "any", false, 256 << 10),
                kind("report", "any", false, 256 << 10),
                kind("decline", "any", false, 16 << 10),
                kind("finding", "any", false, 64 << 10),
                kind("propose", "any", false, 8 << 10),
                // The leader's two acts, written as records of the epoch's own (the swarm tracker's #5).
                json!({"name": "frame", "from": "leader", "expects_answer": false, "max_bytes": 8 << 10, "written_as": "ratify"}),
                json!({"name": "declare", "from": "leader", "expects_answer": false, "max_bytes": 8 << 10, "written_as": "declare"}),
            ])
        );
        for alone in ["members", "tasks", "messages", "findings", "records"] {
            assert_eq!(keys(&hub.status(Some(alone), 20, now).unwrap().unwrap()), [alone]);
        }
        let all = hub.status(None, 20, now).unwrap().unwrap();
        assert_eq!(keys(&all), ["built_in_kinds", "epoch", "findings", "frame", "frame_held_by", "members", "messages", "record_kinds", "records", "tasks"]);
    }

    /// Whom a message was delivered to, and who holds the frame's version,
    /// are read from how far each member said it holds each member's log:
    /// a message written is not one delivered (the swarm tracker's #47),
    /// and a version takes effect once a majority holds it (#55), so a
    /// version written and held by fewer is a record and not yet the
    /// frame. A member that is not heard says since when (#38), and the
    /// frame says whom each term was recorded for (#9).
    #[test]
    fn delivery_and_the_frames_holders_are_read_from_how_far_each_member_holds_the_logs() {
        let (hub, _link) = hub_in_epoch(0);
        let row = |n: u32, name: &str, link: wire::MemberLink, heads: &[u64], seen_ms: u64| wire::MemberRow { heads: heads.to_vec(), seen_ms, ..member(n, name, n == 0, link) };
        hub.told(event(11, Change::Member(row(0, "atlas", wire::MemberLink::Own, &[7, 3, 1], 1_800_000_000_100))));
        hub.told(event(12, Change::Member(row(1, "boreas", wire::MemberLink::Up, &[5, 3, 0], 1_800_000_000_100))));
        hub.told(event(13, Change::Member(row(2, "cirrus", wire::MemberLink::Lost, &[6, 2, 1], 1_800_000_000_000))));
        let mut ratified = entry(0, 6, "ratify", &[], None, "frame version 1 (terms added: K7): terms K7; kinds none");
        ratified.work = false;
        let mut written = entry(0, 7, "ratify", &[], None, "frame version 2 (terms added: shelf): terms K7, shelf; kinds none");
        written.work = false;
        for (seq, change) in [(14, entry(1, 3, "finding", &[], None, "The cold shelf has no index.")), (15, ratified), (16, written)] {
            hub.told(event(seq, Change::Entry(change)));
        }
        hub.told(event(17, Change::Frame(wire::Frame { version: 1, terms: vec![wire::FrameTerm { term: "K7".into(), meaning: "The seventh archive.".into(), by: 1 }], kinds: Vec::new() })));

        let all = hub.status(None, 20, Instant::now()).unwrap().unwrap();
        assert_eq!(all["findings"][0]["held_by"], json!(["atlas", "boreas"]), "cirrus holds boreas's log to 1.2");
        let held: Vec<(&str, &Value)> = all["records"].as_array().unwrap().iter().map(|row| (row["id"].as_str().unwrap(), &row["held_by"])).collect();
        assert_eq!(held, [("0.6", &json!(["atlas", "cirrus"])), ("0.7", &json!(["atlas"]))], "version 2 is written and held by the leader alone");
        assert_eq!((all["frame"]["version"].as_u64(), &all["frame_held_by"]), (Some(1), &json!(["atlas", "cirrus"])), "the frame is version 1, and who holds it");
        assert_eq!(all["frame"]["terms"][0]["by"], "boreas", "whom the term was recorded for");
        assert_eq!(all["members"][2], json!({"name": "cirrus", "role": "member", "state": "not heard", "intelligence": "idle", "last_heard": "2027-01-15T08:00:00Z"}));
        assert!(all["members"][1].get("last_heard").is_none(), "only a member that is not heard says since when");
        // The version's ratify, once it is older than the entries kept, is not guessed at.
        hub.told(event(18, Change::Frame(wire::Frame { version: 9, ..Default::default() })));
        assert_eq!(hub.status(Some("frame"), 20, Instant::now()).unwrap().unwrap()["frame_held_by"], Value::Null);
    }
}
