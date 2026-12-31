//! A turn, shown on the consoles that did not start it.
//!
//! A turn's frames go to the stream that started it (`handle_request`'s
//! sink) and to no other: a second console of the same session saw nothing
//! of the turn until it attached again and was replayed the history. The
//! mirror carries a turn's frames, as they are sent, to every stream that
//! asked for them at its attach (`SessionAttach.mirror`). While such a
//! stream is attached a turn's sink is a tee ([`Outlet::open`]): each frame
//! goes onto the bus and into the turn's own console, in the order the turn
//! sent them. A stream that asked forwards what the bus carries of other
//! streams' turns to its client ([`show`]), between a `MIRROR_BEGIN` frame
//! that carries the row the turn is saved under and a `MIRROR_END` frame.
//!
//! A turn that nobody is to be shown goes straight to its sink
//! ([`Tee::Direct`]): an instance on which no console asks runs as it did.
//!
//! The bus also carries what the brain does to every console at once, with
//! no console asking: a move to another session ([`BusEvent::Session`]: an
//! epoch began, was paused or was taken up again here; a console's
//! `/switch`, `/new` or `/close`, or a call of the API, changed the one
//! session the brain has), and a line of the brain's own
//! ([`BusEvent::Notice`]), a reminder's and a job's among them (`notices`).
//! Every stream is sent those, whatever it asked at its attach, but the
//! console whose command made the move, which was answered on its own stream
//! ([`Moved::told`]).

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use embra_common::proto::brain::{ConversationResponse, ModeTransition, OperatingMode, SystemMessage, SystemMessageType, conversation_response};
use tokio::sync::{Mutex, MutexGuard, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tonic::Status;

/// Where a turn's frames go: a stream's response channel.
pub(super) type Sink = mpsc::Sender<Result<ConversationResponse, Status>>;

/// The frames the bus keeps for a stream that is slow to take them. One
/// that falls further behind is told (`show`), never waited for.
const BUS_FRAMES: usize = 1024;

/// A tee's queue: a stream's own response channel holds as many.
const TEE_FRAMES: usize = 100;

/// One Converse stream, for the question whether it started a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamId(u64);

/// Who started a turn that is on the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// A console's stream: an operator's message, the turn a command
    /// starts, a briefing, a reminder's or a job's turn on the stream that
    /// runs it (`notices`).
    Console(StreamId),
    /// Nobody's: a swarm turn, which the brain started itself (`swarm.rs`).
    Swarm,
}

/// What the bus carries. Of one turn, in this order: its start, each of
/// its frames, its end. And what the brain does to every console at once.
#[derive(Debug, Clone)]
pub(super) enum BusEvent {
    /// A turn starts with `row`, the text it is saved under.
    Begin { origin: Origin, row: String },
    Frame { origin: Origin, frame: ConversationResponse },
    End { origin: Origin },
    /// The brain moved its consoles to another session, or to none, and the
    /// number of that move.
    Session(Arc<Moved>, u64),
    /// One line of the brain's own for every console.
    Notice { kind: SystemMessageType, text: String },
}

/// A move of every console to another session: the brain has one active
/// session, and every console shows it.
#[derive(Debug)]
pub(super) struct Moved {
    /// The session the consoles are in now; `None` when they are in none.
    pub session: Option<String>,
    /// That session's history, which each console is replayed.
    pub history: Vec<crate::brain::Message>,
    /// The status line with the session's name, as an attach sends it.
    pub status: String,
    /// Why, in one line: said after the replay, where it stays on screen.
    /// Empty when the consoles were shown why already (a deletion's turn
    /// says it): the status line alone.
    pub why: String,
    /// The console whose command made the move, answered on its own
    /// stream: it is sent nothing of the move again. `None` for a move of
    /// the brain's own (an epoch's, an API call's).
    pub told: Option<StreamId>,
}

impl BusEvent {
    /// The turn's origin, for an event of a turn.
    fn origin(&self) -> Option<Origin> {
        match self {
            BusEvent::Begin { origin, .. } | BusEvent::Frame { origin, .. } | BusEvent::End { origin } => Some(*origin),
            BusEvent::Session(..) | BusEvent::Notice { .. } => None,
        }
    }
}

/// The bus every stream of one brain shares.
pub(super) struct MirrorBus {
    events: broadcast::Sender<BusEvent>,
    /// The streams that asked to be shown every turn.
    asking: AtomicUsize,
    /// How many consoles are attached ([`Outlet::set_attached`]).
    attached: watch::Sender<usize>,
    /// The turn that is on the bus now, while one is. The gate lets one
    /// turn run at a time, so there is at most one.
    live: StdMutex<Option<Origin>>,
    next_stream: AtomicU64,
    /// The moves the brain has made so far.
    moves: AtomicU64,
}

impl MirrorBus {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            events: broadcast::channel(BUS_FRAMES).0,
            asking: AtomicUsize::new(0),
            attached: watch::channel(0).0,
            live: StdMutex::new(None),
            next_stream: AtomicU64::new(1),
            moves: AtomicU64::new(0),
        })
    }

    /// A new stream's side of the bus.
    pub(super) fn outlet(self: &Arc<Self>) -> Outlet {
        Outlet {
            bus: self.clone(),
            stream: StreamId(self.next_stream.fetch_add(1, Ordering::SeqCst)),
            asked: AtomicBool::new(false),
            attached: AtomicU8::new(NOT_YET),
            forwarding: StdMutex::new(None),
            replay: Mutex::new(0),
        }
    }

    /// The bus from here on: what a stream's [`show`] reads. Taken before
    /// the stream answers its first request, so that it misses nothing of a
    /// turn that starts after its attach.
    pub(super) fn subscribe(&self) -> broadcast::Receiver<BusEvent> {
        self.events.subscribe()
    }

    /// How many consoles are attached, as it changes.
    pub(super) fn attached(&self) -> watch::Receiver<usize> {
        self.attached.subscribe()
    }

    /// Nobody listening is no failure: the event is for whoever does.
    fn publish(&self, event: BusEvent) {
        let _ = self.events.send(event);
    }

    /// Every console is replayed the session the brain moved them to.
    pub(super) fn moved(&self, moved: Moved) {
        let number = self.moves.fetch_add(1, Ordering::SeqCst) + 1;
        self.publish(BusEvent::Session(Arc::new(moved), number));
    }

    /// Every console is told one line.
    pub(super) fn notice(&self, kind: SystemMessageType, text: String) {
        self.publish(BusEvent::Notice { kind, text });
    }

    fn set_live(&self, origin: Option<Origin>) {
        *self.live.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = origin;
    }

    fn live(&self) -> Option<Origin> {
        *self.live.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Where a stream's console stands ([`Outlet::set_attached`]).
const NOT_YET: u8 = 0;
const ATTACHED: u8 = 1;
const GONE: u8 = 2;

/// One stream's side of the mirror: what it puts on the bus (the turns it
/// starts, through the tee) and whether it asked to be shown the others'.
pub(super) struct Outlet {
    bus: Arc<MirrorBus>,
    stream: StreamId,
    /// Whether this stream asked, at its attach, to be shown every turn.
    asked: AtomicBool,
    /// Whether this stream's console is attached: not yet, now, or no more.
    attached: AtomicU8,
    /// The task that empties this stream's tee, for [`Outlet::drain`].
    forwarding: StdMutex<Option<JoinHandle<()>>>,
    /// Held while this stream's console is sent a session. In it, the last
    /// move that was made before its own stream last sent it one.
    replay: Mutex<u64>,
}

/// The sink of one turn.
pub(super) enum Tee {
    /// The stream's own sink: nobody else is shown the turn.
    Direct(Sink),
    /// A queue whose frames go onto the bus and into the stream's own sink.
    /// Dropping it ends the turn on the bus, once the queue is empty.
    Mirrored(Sink),
}

impl Tee {
    pub(super) fn sender(&self) -> &Sink {
        match self {
            Tee::Direct(sink) | Tee::Mirrored(sink) => sink,
        }
    }
}

impl Outlet {
    /// The bus this stream is on: what it says goes to every console.
    pub(super) fn bus(&self) -> &MirrorBus {
        &self.bus
    }

    /// What an attach says: this stream is shown every turn of the brain's
    /// from now on, or its own alone.
    pub(super) fn set_all(&self, all: bool) {
        match (self.asked.swap(all, Ordering::SeqCst), all) {
            (false, true) => {
                self.bus.asking.fetch_add(1, Ordering::SeqCst);
            }
            (true, false) => {
                self.bus.asking.fetch_sub(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }

    /// This stream's console is attached: its first request was answered,
    /// an attach with the session it is in. What it is shown from here on
    /// stays on its screen; before, the replay would clear it.
    pub(super) fn set_attached(&self) {
        if self.attached.compare_exchange(NOT_YET, ATTACHED, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.bus.attached.send_modify(|consoles| *consoles += 1);
        }
    }

    /// This stream's console is gone, for good. Its stream can go on for
    /// long: a turn runs on without its console.
    fn set_gone(&self) {
        if self.attached.swap(GONE, Ordering::SeqCst) == ATTACHED {
            self.bus.attached.send_modify(|consoles| *consoles -= 1);
        }
    }

    pub(super) fn is_attached(&self) -> bool {
        self.attached.load(Ordering::SeqCst) == ATTACHED
    }

    pub(super) fn wants_all(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    /// Whether the turn that runs now is one this stream is being shown:
    /// it asked, and the turn is on the bus and another stream's. Such a
    /// stream gets the turn's end as the turn sends it, and needs no word
    /// of it afterwards.
    pub(super) fn is_shown_the_running_turn(&self) -> bool {
        self.bus.live().is_some_and(|origin| forwards(origin, self.stream, self.wants_all()))
    }

    /// The sink of a turn this stream starts in `session`'s place of `row`,
    /// the text the turn is saved under: the stream's own `sink`, or a tee
    /// while another stream asked to be shown every turn.
    pub(super) fn open(&self, sink: &Sink, row: &str) -> Tee {
        // This stream's own asking shows it nothing of its own turn.
        let others_ask = self.bus.asking.load(Ordering::SeqCst) > usize::from(self.wants_all());
        if !others_ask {
            return Tee::Direct(sink.clone());
        }
        self.tee(Origin::Console(self.stream), sink, row)
    }

    /// The row of a turn that this stream runs and its console did not type,
    /// on that console: the others are sent it with the turn. Sent before
    /// the turn's first frame.
    pub(super) async fn own_row(&self, sink: &Sink, row: &str) {
        let _ = sink.send(Ok(system(SystemMessageType::MirrorBegin, format!("[user] {row}")))).await;
    }

    /// The sink of a swarm turn, which no console started: every console is
    /// shown it, whatever it asked at its attach, so it is always a tee.
    /// `sink` is the runner's own, which reads what it needs of the turn.
    pub(super) fn open_for_all(&self, sink: &Sink, row: &str) -> Tee {
        self.tee(Origin::Swarm, sink, row)
    }

    fn tee(&self, origin: Origin, sink: &Sink, row: &str) -> Tee {
        let (tee, mut frames) = mpsc::channel::<Result<ConversationResponse, Status>>(TEE_FRAMES);
        let bus = self.bus.clone();
        let sink = sink.clone();
        bus.set_live(Some(origin));
        bus.publish(BusEvent::Begin { origin, row: row.to_string() });
        let forwarding = tokio::spawn(async move {
            // A console that left does not end its turn (a turn runs on),
            // and does not end what the other consoles are shown of it.
            let mut console_left = false;
            while let Some(frame) = frames.recv().await {
                if let Ok(shown) = &frame {
                    bus.publish(BusEvent::Frame { origin, frame: shown.clone() });
                }
                if !console_left && sink.send(frame).await.is_err() {
                    console_left = true;
                }
            }
            bus.set_live(None);
            bus.publish(BusEvent::End { origin });
        });
        *self.forwarding.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(forwarding);
        Tee::Mirrored(tee)
    }

    /// Held by a command or an attach of this stream's while it sends its
    /// console a session. That and a move another console made ([`show`])
    /// are each whole on the screen, down to the status line that names the
    /// session, before the next begins; and a move made before this one,
    /// which the console has yet to be sent, is passed over.
    pub(super) async fn replaying(&self) -> MutexGuard<'_, u64> {
        let (mut passed, made) = self.screen().await;
        *passed = made;
        passed
    }

    /// The same for an attach, which may still be refused: the moves made so
    /// far are counted, and passed over once it writes the count into what
    /// it holds.
    pub(super) async fn screen(&self) -> (MutexGuard<'_, u64>, u64) {
        let passed = self.replay.lock().await;
        (passed, self.bus.moves.load(Ordering::SeqCst))
    }

    /// The consoles but this one follow a move this stream's command made
    /// and answered itself (a `/switch`, a `/new`, a `/close`, an attach
    /// that changed the session, a deletion of the session in use).
    pub(super) fn moved_the_others(&self, mut moved: Moved) {
        moved.told = Some(self.stream);
        self.bus.moved(moved);
    }

    /// Every console, this stream's too, follows a move this stream's turn
    /// made and said (the deletion of the session in use: the turn's note
    /// says why, and every console that asked was shown the turn). Each
    /// gets the status line through the bus.
    pub(super) fn moved_every_console(&self, moved: Moved) {
        self.bus.moved(moved);
    }

    /// One line on this stream's console, behind a replay that runs there:
    /// among its rows the line would read as one of them, and what a console
    /// showed before a replay is cleared. `false`: the console is gone.
    async fn line(&self, sink: &Sink, kind: SystemMessageType, text: String) -> bool {
        let _whole = self.replay.lock().await;
        sink.send(Ok(system(kind, text))).await.is_ok()
    }

    /// What lies under the row of the turn this stream runs, for the
    /// consoles shown the turn: the cards of the operator's attachments,
    /// which a replay sends under the row too. The turn's own console
    /// showed them when they were sent; it is sent nothing. Nothing is
    /// published while the turn is on nobody's screen but its own.
    ///
    /// Called before the turn sends its first frame, so that the cards come
    /// right after the row on every console.
    pub(super) fn show_beside_the_row(&self, frames: Vec<ConversationResponse>) {
        let origin = Origin::Console(self.stream);
        if self.bus.live() != Some(origin) {
            return;
        }
        for frame in frames {
            self.bus.publish(BusEvent::Frame { origin, frame });
        }
    }

    /// Returns once the last frame of this stream's tee is in its sink. The
    /// turn has dropped its tee by then (`handle_turn` calls this when the
    /// turn's arm has ended), so the queue ends; what the stream sends next
    /// comes after the turn's last frame.
    pub(super) async fn drain(&self) {
        let forwarding = self.forwarding.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(forwarding) = forwarding {
            let _ = forwarding.await;
        }
    }

    /// A stream of a test's own, on a bus of its own.
    #[cfg(test)]
    pub(super) fn for_a_test() -> Arc<Self> {
        Arc::new(MirrorBus::new().outlet())
    }

    /// One more stream on this one's bus, with the bus as that stream
    /// would read it from its start.
    #[cfg(test)]
    pub(super) fn another_stream(&self) -> (Arc<Self>, broadcast::Receiver<BusEvent>) {
        (Arc::new(self.bus.outlet()), self.bus.subscribe())
    }
}

impl Drop for Outlet {
    fn drop(&mut self) {
        // A stream that ends no longer asks, and is no console that is
        // attached.
        self.set_all(false);
        self.set_gone();
    }
}

/// Whether the stream `to` is sent an event of `origin`'s turn: another
/// console's when it asked to be shown every turn, never its own (its own
/// turn reaches it through its own sink), and a swarm turn always: no
/// console started it, and it is how the operator sees what the swarm has
/// the intelligence do.
pub(super) fn forwards(origin: Origin, to: StreamId, wants_all: bool) -> bool {
    match origin {
        Origin::Console(from) => wants_all && from != to,
        Origin::Swarm => true,
    }
}

fn system(kind: SystemMessageType, content: String) -> ConversationResponse {
    ConversationResponse {
        response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: kind as i32 })),
    }
}

/// What a console that fell behind the bus is told: the frames it missed
/// are gone, and what it shows of the turn is not whole.
fn fell_behind(missed: u64) -> String {
    format!(
        "This console fell {missed} frames behind a turn another console runs: what it shows of that turn is incomplete. The session's history holds the turn once it is saved."
    )
}

/// What a console is sent of a move: the session's replay as an attach
/// sends it (the reset, then each row), the status line with the session's
/// name, and why. A move to no session replays nothing: what the console
/// shows stays, under the line that says so.
async fn tell_moved(sink: &Sink, moved: &Moved) {
    if let Some(session) = &moved.session {
        super::replay_history(sink, session, &moved.history).await;
    }
    let status = ModeTransition { from_mode: OperatingMode::Operational as i32, to_mode: OperatingMode::Operational as i32, message: moved.status.clone() };
    let _ = sink.send(Ok(ConversationResponse { response_type: Some(conversation_response::ResponseType::ModeChange(status)) })).await;
    if !moved.why.is_empty() {
        let _ = sink.send(Ok(system(SystemMessageType::Info, moved.why.clone()))).await;
    }
}

/// One stream's reading of the bus, for the life of its operational loop:
/// what `forwards` gives it of a turn goes to its client, and so does what
/// the brain does to every console. Ends when the client or the bus is
/// gone, and the console is not attached then, whatever its stream still
/// does.
pub(super) async fn show(outlet: Arc<Outlet>, events: broadcast::Receiver<BusEvent>, sink: Sink) {
    tokio::select! {
        () = forward(&outlet, events, &sink) => {}
        () = sink.closed() => {}
    }
    outlet.set_gone();
}

async fn forward(outlet: &Outlet, mut events: broadcast::Receiver<BusEvent>, sink: &Sink) {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                if outlet.wants_all() && sink.send(Ok(system(SystemMessageType::Warning, fell_behind(missed)))).await.is_err() {
                    return;
                }
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let frame = match event {
            // The console whose command made the move was answered on its
            // own stream, in the order of its other frames.
            BusEvent::Session(moved, _) if moved.told == Some(outlet.stream) => continue,
            BusEvent::Session(moved, number) => {
                let passed = outlet.replay.lock().await;
                if number > *passed {
                    tell_moved(sink, &moved).await;
                }
                drop(passed);
                if sink.is_closed() {
                    return;
                }
                continue;
            }
            BusEvent::Notice { kind, text } => {
                if !outlet.line(sink, kind, text).await {
                    return;
                }
                continue;
            }
            turn => {
                if !turn.origin().is_some_and(|origin| forwards(origin, outlet.stream, outlet.wants_all())) {
                    continue;
                }
                match turn {
                    BusEvent::Begin { row, .. } => system(SystemMessageType::MirrorBegin, format!("[user] {row}")),
                    BusEvent::Frame { frame, .. } => frame,
                    BusEvent::End { .. } => system(SystemMessageType::MirrorEnd, String::new()),
                    BusEvent::Session(..) | BusEvent::Notice { .. } => continue,
                }
            }
        };
        if sink.send(Ok(frame)).await.is_err() {
            return;
        }
    }
}

/// Ends a stream's [`show`] with the stream: the task holds the stream's
/// sink, and a stream that is gone has no client to show anything.
pub(super) struct Shown(JoinHandle<()>);

impl Shown {
    pub(super) fn start(outlet: Arc<Outlet>, events: broadcast::Receiver<BusEvent>, sink: Sink) -> Self {
        Self(tokio::spawn(show(outlet, events, sink)))
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_common::proto::brain::StreamToken;

    fn token(text: &str) -> ConversationResponse {
        ConversationResponse {
            response_type: Some(conversation_response::ResponseType::Token(StreamToken { text: text.to_string() })),
        }
    }

    /// What a frame is, in a word, for an order to be read off a list.
    fn word(frame: &ConversationResponse) -> String {
        match frame.response_type.as_ref().expect("a typed frame") {
            conversation_response::ResponseType::Token(t) => format!("token:{}", t.text),
            conversation_response::ResponseType::System(m) if m.msg_type == SystemMessageType::MirrorBegin as i32 => {
                format!("begin:{}", m.content)
            }
            conversation_response::ResponseType::System(m) if m.msg_type == SystemMessageType::MirrorEnd as i32 => {
                format!("end:{}", m.content)
            }
            conversation_response::ResponseType::System(m) => format!("system:{}", m.content),
            conversation_response::ResponseType::ModeChange(m) => format!("status:{}", m.message),
            other => format!("{other:?}"),
        }
    }

    fn taken(frames: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> Vec<String> {
        let mut words = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            words.push(word(&frame.expect("a frame")));
        }
        words
    }

    fn on_the_bus(events: &mut broadcast::Receiver<BusEvent>) -> Vec<String> {
        let mut words = Vec::new();
        while let Ok(event) = events.try_recv() {
            words.push(match event {
                BusEvent::Begin { row, .. } => format!("begin:{row}"),
                BusEvent::Frame { frame, .. } => word(&frame),
                BusEvent::End { .. } => "end".to_string(),
                BusEvent::Session(moved, _) => format!("session:{}", moved.session.as_deref().unwrap_or("-")),
                BusEvent::Notice { text, .. } => format!("notice:{text}"),
            });
        }
        words
    }

    /// With no console that asks, a turn's sink is the stream's own and the
    /// bus carries nothing: the path every turn took before the mirror. A
    /// stream's own asking changes nothing for its own turns.
    #[tokio::test]
    async fn a_turn_nobody_is_shown_goes_straight_to_its_sink() {
        let bus = MirrorBus::new();
        let mut events = bus.subscribe();
        let first = bus.outlet();
        let (sink, mut frames) = mpsc::channel(8);

        let tee = first.open(&sink, "hello");
        assert!(matches!(tee, Tee::Direct(_)), "nobody asked");
        tee.sender().send(Ok(token("a"))).await.unwrap();
        drop(tee);
        first.drain().await;
        assert_eq!(taken(&mut frames), ["token:a"]);

        first.set_all(true);
        assert!(matches!(first.open(&sink, "hello"), Tee::Direct(_)), "it alone asks, and the turn is its own");
        assert_eq!(on_the_bus(&mut events), [] as [&str; 0]);
        assert_eq!(bus.live(), None);
    }

    /// A line for every console waits until a console has its replay, and
    /// stands behind it.
    #[tokio::test]
    async fn a_line_for_every_console_stands_behind_a_replay_and_not_among_its_rows() {
        let bus = MirrorBus::new();
        let outlet = Arc::new(bus.outlet());
        let (sink, mut frames) = mpsc::channel(8);
        let _shown = Shown::start(outlet.clone(), bus.subscribe(), sink.clone());

        let whole = outlet.replaying().await;
        sink.send(Ok(token("row one"))).await.unwrap();
        bus.notice(SystemMessageType::Notification, "the oven".into());
        // The stream's reader runs whenever this task lets it.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        sink.send(Ok(token("row two"))).await.unwrap();
        drop(whole);
        let mut words = Vec::new();
        for _ in 0..3 {
            words.push(word(&frames.recv().await.unwrap().unwrap()));
        }
        assert_eq!(words, ["token:row one", "token:row two", "system:the oven"]);
    }

    /// While another stream asks, a turn's frames go onto the bus and into
    /// its own console in the order the turn sent them, between the turn's
    /// start and its end; `drain` returns once the last one is in the
    /// stream's sink.
    #[tokio::test]
    async fn the_tee_puts_each_frame_on_the_bus_and_in_its_own_sink_in_order() {
        let bus = MirrorBus::new();
        let first = bus.outlet();
        let second = bus.outlet();
        second.set_all(true);
        let mut events = bus.subscribe();
        let (sink, mut frames) = mpsc::channel(8);

        let tee = first.open(&sink, "two plus two?");
        assert!(matches!(tee, Tee::Mirrored(_)));
        assert_eq!(bus.live(), Some(Origin::Console(first.stream)));
        assert!(second.is_shown_the_running_turn());
        assert!(!first.is_shown_the_running_turn(), "it is the first stream's own");
        for text in ["Fo", "ur", "."] {
            tee.sender().send(Ok(token(text))).await.unwrap();
        }
        drop(tee);
        first.drain().await;

        assert_eq!(taken(&mut frames), ["token:Fo", "token:ur", "token:."]);
        assert_eq!(on_the_bus(&mut events), ["begin:two plus two?", "token:Fo", "token:ur", "token:.", "end"]);
        assert_eq!(bus.live(), None, "the turn is off the bus when its tee is");
        assert!(!second.is_shown_the_running_turn());
    }

    /// A console that left while its turn runs does not end the turn, and
    /// does not end what the other consoles are shown of it.
    #[tokio::test]
    async fn a_console_that_left_holds_up_neither_its_turn_nor_the_bus() {
        let bus = MirrorBus::new();
        let first = bus.outlet();
        let second = bus.outlet();
        second.set_all(true);
        let mut events = bus.subscribe();
        let (sink, frames) = mpsc::channel(1);
        drop(frames);

        let tee = first.open(&sink, "a long one");
        for text in ["a", "b", "c"] {
            tee.sender().send(Ok(token(text))).await.expect("the turn's sends go on");
        }
        drop(tee);
        first.drain().await;
        assert_eq!(on_the_bus(&mut events), ["begin:a long one", "token:a", "token:b", "token:c", "end"]);
    }

    /// A stream is sent another console's turn when it asked, and never its
    /// own: that one reaches it through its own sink.
    #[test]
    fn a_stream_is_shown_another_consoles_turn_when_it_asked_and_never_its_own() {
        let (one, other) = (StreamId(1), StreamId(2));
        assert!(forwards(Origin::Console(one), other, true));
        assert!(!forwards(Origin::Console(one), other, false), "it did not ask");
        assert!(!forwards(Origin::Console(one), one, true), "its own turn");
    }

    /// The words a stream's sink holds up to a turn's end, read as they
    /// come. The deadline is one no loaded machine reaches.
    async fn to_the_end(frames: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> Vec<String> {
        let mut words = Vec::new();
        while words.last().map(String::as_str) != Some("end:") {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(60), frames.recv())
                .await
                .expect("the stream is sent the turn")
                .expect("its sink is open");
            words.push(word(&frame.expect("a frame")));
        }
        words
    }

    /// A stream that asked reads another stream's turn between its two
    /// brackets. One that did not ask reads nothing of it, and neither does
    /// the stream that runs it: each read the turn off the bus and passed
    /// it by, which shows in what they are sent of the next turn, once they
    /// ask and another stream runs it.
    #[tokio::test]
    async fn show_sends_a_stream_what_it_asked_for_between_the_turns_two_brackets() {
        let bus = MirrorBus::new();
        let runs = Arc::new(bus.outlet());
        let asked = Arc::new(bus.outlet());
        let did_not = Arc::new(bus.outlet());
        asked.set_all(true);
        let mut sinks = Vec::new();
        let mut tasks = Vec::new();
        for outlet in [&runs, &asked, &did_not] {
            let (sink, frames) = mpsc::channel(16);
            tasks.push(Shown::start(outlet.clone(), bus.subscribe(), sink));
            sinks.push(frames);
        }
        let (own, mut own_frames) = mpsc::channel(16);

        let tee = runs.open(&own, "two plus two?");
        tee.sender().send(Ok(token("Four."))).await.unwrap();
        drop(tee);
        runs.drain().await;
        assert_eq!(to_the_end(&mut sinks[1]).await, ["begin:[user] two plus two?", "token:Four.", "end:"]);
        assert_eq!(taken(&mut own_frames), ["token:Four."], "the turn's own console: once, through its own sink");

        // The next turn is the second stream's, and now all three ask.
        runs.set_all(true);
        did_not.set_all(true);
        let tee = asked.open(&own, "and three?");
        tee.sender().send(Ok(token("Five."))).await.unwrap();
        drop(tee);
        asked.drain().await;
        let next = ["begin:[user] and three?", "token:Five.", "end:"];
        assert_eq!(to_the_end(&mut sinks[0]).await, next, "nothing of its own turn before it");
        assert_eq!(to_the_end(&mut sinks[2]).await, next, "nothing of the turn it did not ask for");
        drop(tasks);
        assert_eq!(taken(&mut sinks[1]), [] as [&str; 0], "and the second stream is sent nothing of its own");
    }

    /// A stream that ends no longer asks: the next turn goes straight to its
    /// sink again.
    #[tokio::test]
    async fn a_stream_that_ends_no_longer_asks() {
        let bus = MirrorBus::new();
        let first = bus.outlet();
        let (sink, _frames) = mpsc::channel(8);
        {
            let second = bus.outlet();
            second.set_all(true);
            second.set_all(true);
            assert_eq!(bus.asking.load(Ordering::SeqCst), 1, "asking twice counts once");
        }
        assert_eq!(bus.asking.load(Ordering::SeqCst), 0);
        assert!(matches!(first.open(&sink, "hello"), Tee::Direct(_)));
    }

    /// The words a stream's sink holds up to a line every stream is sent,
    /// the line left out.
    async fn until_mark(frames: &mut mpsc::Receiver<Result<ConversationResponse, Status>>) -> Vec<String> {
        let mut words = Vec::new();
        loop {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(60), frames.recv())
                .await
                .expect("the stream is sent the mark")
                .expect("its sink is open");
            let word = word(&frame.expect("a frame"));
            if word == "system:mark" {
                return words;
            }
            words.push(word);
        }
    }

    /// A move a stream's command made reaches every other stream and not
    /// that one, which answered the command on its own stream; a move a
    /// stream's turn made and said (a deletion of the session in use)
    /// reaches every stream, that one too, and so does one of the brain's
    /// own. A move whose why is empty is the status line alone.
    #[tokio::test]
    async fn a_move_reaches_every_console_but_the_one_whose_command_made_it() {
        let bus = MirrorBus::new();
        let typed_at = Arc::new(bus.outlet());
        let other = Arc::new(bus.outlet());
        let (own_sink, mut own) = mpsc::channel(16);
        let (other_sink, mut others) = mpsc::channel(16);
        let _own = Shown::start(typed_at.clone(), bus.subscribe(), own_sink);
        let _other = Shown::start(other.clone(), bus.subscribe(), other_sink);
        let moved = |why: &str| Moved { session: None, history: Vec::new(), status: "no session".into(), why: why.into(), told: None };

        typed_at.moved_the_others(moved("closed at another console"));
        typed_at.moved_every_console(moved(""));
        bus.moved(moved("an epoch began"));
        bus.notice(SystemMessageType::Info, "mark".into());

        assert_eq!(until_mark(&mut others).await, ["status:no session", "system:closed at another console", "status:no session", "status:no session", "system:an epoch began"]);
        assert_eq!(
            until_mark(&mut own).await,
            ["status:no session", "status:no session", "system:an epoch began"],
            "its own command's move is not sent to it; its turn's is, the empty why unsaid, and the brain's"
        );
    }

    /// What lies under a mirrored turn's row (the cards of the operator's
    /// attachments) goes to the consoles shown the turn, right after the
    /// row, and not into the turn's own console; a turn nobody else is
    /// shown publishes nothing.
    #[tokio::test]
    async fn the_cards_under_a_mirrored_row_reach_the_other_consoles_alone() {
        let bus = MirrorBus::new();
        let runs = bus.outlet();
        let mut events = bus.subscribe();
        let (sink, mut frames) = mpsc::channel(8);

        let tee = runs.open(&sink, "look at this");
        runs.show_beside_the_row(vec![token("card")]);
        drop(tee);
        runs.drain().await;
        assert_eq!(on_the_bus(&mut events), [] as [&str; 0], "nobody else is shown the turn");

        let other = bus.outlet();
        other.set_all(true);
        let tee = runs.open(&sink, "look at this");
        runs.show_beside_the_row(vec![token("card")]);
        tee.sender().send(Ok(token("A poster."))).await.unwrap();
        drop(tee);
        runs.drain().await;
        assert_eq!(on_the_bus(&mut events), ["begin:look at this", "token:card", "token:A poster.", "end"]);
        assert_eq!(taken(&mut frames), ["token:A poster."], "the turn's own console showed the cards as they were sent");
        drop(other);
    }

    /// A stream that is slower than the bus is told what it missed, when it
    /// asked; the frames after the gap go on.
    #[tokio::test]
    async fn a_stream_that_fell_behind_is_told_and_goes_on() {
        let bus = MirrorBus::new();
        let asked = Arc::new(bus.outlet());
        asked.set_all(true);
        let events = bus.subscribe();
        let origin = Origin::Console(StreamId(99));
        for n in 0..(BUS_FRAMES + 3) {
            bus.publish(BusEvent::Frame { origin, frame: token(&n.to_string()) });
        }
        bus.publish(BusEvent::End { origin });
        let (sink, mut frames) = mpsc::channel(BUS_FRAMES + 8);
        let _shown = Shown::start(asked, events, sink);

        let first = tokio::time::timeout(std::time::Duration::from_secs(60), frames.recv())
            .await
            .expect("the stream is told")
            .expect("its sink is open")
            .expect("a frame");
        assert_eq!(word(&first), format!("system:{}", fell_behind(4)));
        let second = frames.recv().await.expect("the frames after the gap").expect("a frame");
        assert_eq!(word(&second), "token:4", "the oldest frame the bus still held");
    }
}
