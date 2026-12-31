//! The notices of the proactive loops (`crate::proactive`), on every
//! console.
//!
//! The loops hand their notices over on one channel. A task of the brain's
//! own takes them out of it while a console is attached, and says each on
//! every console at once, whatever runs there, through the mirror's bus
//! ([`say`]). With no console attached they wait in the channel.
//!
//! A notice can ask for a turn, and a turn runs once, on one stream. So the
//! triggers go on into a queue that one console's stream takes from, between
//! its own turns, as long as it lives. The other streams stand in line
//! behind it ([`Place`]), and the next takes over when it ends.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use embra_common::proto::brain::{ConversationResponse, SystemMessageType};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc, watch};
use tonic::Status;
use tracing::{error, info, warn};

use super::mirror::MirrorBus;
use super::turn_gate::TurnGate;
use super::{ActBudget, ServiceCtx, send_system, trigger_refusal, trigger_turn, trigger_turn_text};
use crate::activity;
use crate::db::WardsonDbClient;
use crate::proactive::{ActTrigger, Notification};
use crate::tools::settle_reminder;

/// The triggers that may wait for a stream, as many as notices wait for a
/// console.
const TRIGGERS_WAITING: usize = 64;

/// Says each notice on every console that is attached, and hands on the
/// trigger of one that asks for a turn. A reminder that asks for none is
/// settled by it. It ends in no way but with a panic, and is started again
/// then (`proactive::supervise`).
pub(super) async fn say(handed_over: Arc<Mutex<mpsc::Receiver<Notification>>>, bus: Arc<MirrorBus>, line: Line, db: WardsonDbClient) {
    let mut handed_over = handed_over.lock().await;
    let mut attached = bus.attached();
    loop {
        // The bus is this task's own: its count does not close.
        let _ = attached.wait_for(|consoles| *consoles > 0).await;
        let notice = tokio::select! {
            biased;
            // The last console may have left: a notice waits for the next.
            _ = attached.changed() => continue,
            notice = handed_over.recv() => match notice {
                Some(notice) => notice,
                // The loops are gone, which they are in a test alone.
                None => std::future::pending().await,
            },
        };
        activity::emit(activity::Event::Notification { priority: notice.priority_label().to_string() });
        bus.notice(SystemMessageType::Notification, format!("[{}] {}", notice.priority_label(), notice.message));
        let mut shown = notice.reminder;
        if let Some(act) = notice.act
            && let Err(TrySendError::Full(act) | TrySendError::Closed(act)) = line.queue.try_send(act)
        {
            warn!(target: "proactive", kind = act.kind.as_str(), "trigger turn not run: {TRIGGERS_WAITING} others wait for their turn");
            bus.notice(SystemMessageType::Info, format!("[trigger not run] {TRIGGERS_WAITING} others wait for their turn"));
            shown = act.reminder;
        }
        if let Some(id) = shown {
            settle_reminder(&db, id);
        }
    }
}

/// What the first stream in the line holds.
pub(super) struct Triggers {
    waiting: mpsc::Receiver<ActTrigger>,
    /// The one that is next, while it waits for a turn that runs.
    next: Option<ActTrigger>,
    /// The turns the triggers have started within the hour: the brain's own
    /// count, which goes on where the next stream takes over.
    budget: ActBudget,
}

/// The line the streams of one brain stand in for its triggers.
#[derive(Clone)]
pub(super) struct Line {
    queue: mpsc::Sender<ActTrigger>,
    triggers: Arc<Mutex<Triggers>>,
}

impl Line {
    pub(super) fn new() -> Self {
        let (queue, waiting) = mpsc::channel(TRIGGERS_WAITING);
        Self { queue, triggers: Arc::new(Mutex::new(Triggers { waiting, next: None, budget: ActBudget::new() })) }
    }

    /// A stream's place in the line: it stands in it once it asks for its
    /// first trigger, and has left it when the place is dropped.
    pub(super) fn place(&self) -> Place {
        Place::InLine(Box::pin(self.triggers.clone().lock_owned()))
    }
}

/// One stream's place in the line.
pub(super) enum Place {
    /// Another stream runs the triggers.
    InLine(Pin<Box<dyn Future<Output = OwnedMutexGuard<Triggers>> + Send>>),
    /// This one does.
    First(OwnedMutexGuard<Triggers>),
}

impl Place {
    /// The next trigger this stream has to run. There is none before it is
    /// the first in the line, and none while a turn runs, at whichever
    /// console: it is waited for here, where this stream still takes its
    /// own console's requests. A caller that stops waiting loses neither its
    /// place nor a trigger.
    pub(super) async fn next(&mut self, gate: &TurnGate) -> ActTrigger {
        loop {
            match self {
                Place::InLine(turn) => {
                    let triggers = turn.as_mut().await;
                    *self = Place::First(triggers);
                }
                Place::First(triggers) => {
                    if triggers.next.is_none() {
                        triggers.next = triggers.waiting.recv().await;
                    }
                    let mut freed = gate.freed();
                    while gate.held_by().is_some() {
                        // The gate outlives every stream.
                        let _ = freed.changed().await;
                    }
                    return match triggers.next.take() {
                        Some(act) => act,
                        // The line holds the queue's other end.
                        None => std::future::pending().await,
                    };
                }
            }
        }
    }

    /// Runs the turn a reminder or a job asked for, on this stream and
    /// between its own turns, the trigger handed to the turn itself
    /// (`Handed::Trigger`): a message that another console sent meanwhile is
    /// no trigger. Every console is shown the turn (`mirror`), or the reason
    /// why there is none: the notice alone then stands.
    pub(super) async fn run(
        &mut self,
        act: ActTrigger,
        tx: &mpsc::Sender<Result<ConversationResponse, Status>>,
        ctx: &ServiceCtx,
        config_tz: &str,
        api_key: &str,
        stop_rx: &watch::Receiver<u64>,
    ) {
        let Place::First(triggers) = self else { return };
        let reminder = act.reminder.clone();
        if let Some(why) = trigger_refusal(ctx, &mut triggers.budget).await {
            warn!(target: "proactive", kind = act.kind.as_str(), "trigger turn not run: {}", why);
            ctx.mirror.bus().notice(SystemMessageType::Info, format!("[trigger not run] {why}"));
        } else {
            info!(target: "proactive", kind = act.kind.as_str(), "trigger turn starting");
            let row = trigger_turn_text(&act);
            let trigger = crate::sessions::TriggerTurn { kind: act.kind, headline: act.headline, body: act.body, reminder: act.reminder };
            if let Err(e) = trigger_turn(trigger, row, tx, ctx, config_tz, api_key, stop_rx).await {
                error!("Error handling trigger turn: {}", e);
                send_system(tx, format!("Error: {e}"), SystemMessageType::Error).await;
            }
        }
        // A turn that went on record settled its reminder there. One that
        // did not get so far is over too: it was refused, which the operator
        // was told, or an epoch had taken the session meanwhile.
        if let Some(id) = reminder {
            settle_reminder(&ctx.db, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::FutureExt;
    use tokio_stream::wrappers::ReceiverStream;

    use super::super::in_a_session;
    use super::super::mirror::Shown;
    use super::super::session_move_tests::{Brain, attach, typed, within, word};
    use super::super::turn_gate::Holder;
    use super::*;
    use crate::proactive::{Priority, TriggerKind};
    use embra_common::proto::brain::{ConversationRequest, conversation_request};

    fn notice(message: &str) -> Notification {
        Notification::new(Priority::Normal, message)
    }

    fn trigger(message: &str) -> ActTrigger {
        ActTrigger { kind: TriggerKind::Reminder, headline: message.to_string(), body: message.to_string(), reminder: None }
    }

    /// The stream behind the first takes over when that one ends, with the
    /// triggers that wait and the count of the turns that were started. A
    /// wait that ends before it is a stream's turn (its console sent a
    /// request meanwhile) loses neither its place nor a trigger.
    #[tokio::test]
    async fn the_next_in_the_line_takes_over_the_triggers_and_the_count_of_the_turns() {
        let line = Line::new();
        let (mut first, mut second, mut third) = (line.place(), line.place(), line.place());
        line.queue.send(trigger("one")).await.unwrap();
        let gate = TurnGate::new();
        assert_eq!(first.next(&gate).await.body, "one");
        for _ in 0..2 {
            assert!(second.next(&gate).now_or_never().is_none() && third.next(&gate).now_or_never().is_none(), "it is the first one's");
        }
        assert!(first.next(&gate).now_or_never().is_none(), "nothing waits");
        let Place::First(triggers) = &mut first else { panic!("it took one") };
        while triggers.budget.allow(std::time::Instant::now()) {}

        // One that waits for a turn that runs is the next stream's too.
        let runs = gate.enter(Holder::Turn).await;
        line.queue.send(trigger("two")).await.unwrap();
        line.queue.send(trigger("three")).await.unwrap();
        for _ in 0..2 {
            assert!(first.next(&gate).now_or_never().is_none(), "a turn runs");
        }
        drop(first);
        assert!(third.next(&gate).now_or_never().is_none(), "the second is before it");
        assert!(second.next(&gate).now_or_never().is_none(), "the turn still runs");
        drop(runs);
        assert_eq!([second.next(&gate).await.body, second.next(&gate).await.body], ["two", "three"]);
        let Place::First(triggers) = &mut second else { panic!("it took two") };
        assert!(!triggers.budget.allow(std::time::Instant::now()), "the hour's turns are the brain's, whoever ran them");

        // One that leaves the line from its middle holds nobody up.
        let mut fourth = line.place();
        assert!(fourth.next(&gate).now_or_never().is_none());
        drop(third);
        drop(second);
        line.queue.send(trigger("four")).await.unwrap();
        assert_eq!(within(fourth.next(&gate)).await.body, "four");
    }

    /// A brain's consoles and its notices, as the service has them.
    struct Told {
        brain: Brain,
        loops: mpsc::Sender<Notification>,
        line: Line,
        says: tokio::task::JoinHandle<()>,
    }

    /// One console of that brain, as `converse` runs it.
    struct Attached {
        /// Its side of the stream: dropped, the console has left.
        sends: mpsc::Sender<Result<ConversationRequest, Status>>,
        shown: mpsc::Receiver<Result<ConversationResponse, Status>>,
        stream: tokio::task::JoinHandle<()>,
    }

    impl Told {
        async fn new() -> Told {
            let brain = Brain::new().await;
            let (loops, handed_over) = mpsc::channel(8);
            let line = Line::new();
            let says = tokio::spawn(say(Arc::new(Mutex::new(handed_over)), brain.bus.clone(), line.clone(), (*brain.db).clone()));
            Told { brain, loops, line, says }
        }

        /// A console whose stream has begun, and which has sent nothing yet.
        fn connect(&self) -> Attached {
            let ctx = self.brain.console().ctx;
            let (tx, shown) = mpsc::channel(256);
            let (sends, requests) = mpsc::channel(8);
            let (place, bus, stop_rx) = (self.line.place(), self.brain.bus.subscribe(), ctx.turns.stop.subscribe());
            let stream = tokio::spawn(async move {
                let _shown = Shown::start(ctx.mirror.clone(), bus, tx.clone());
                in_a_session(ReceiverStream::new(requests), place, &tx, &ctx, "UTC", "", &stop_rx).await;
            });
            Attached { sends, shown, stream }
        }

        /// A console that has its session.
        async fn console(&self) -> Attached {
            let mut console = self.connect();
            console.send(attach("")).await;
            console.through("status:").await;
            console
        }

        async fn hand_over(&self, notice: Notification) {
            self.loops.send(notice).await.unwrap();
        }
    }

    impl Drop for Told {
        fn drop(&mut self) {
            self.says.abort();
        }
    }

    impl Attached {
        async fn send(&self, request: conversation_request::RequestType) {
            self.sends.send(Ok(ConversationRequest { request_type: Some(request) })).await.unwrap();
        }

        /// What this console is shown, up to the first that begins so.
        async fn through(&mut self, last: &str) -> Vec<String> {
            let mut words: Vec<String> = Vec::new();
            while words.last().is_none_or(|word| !word.starts_with(last)) {
                words.push(word(within(self.shown.recv()).await.expect("the stream is up").expect("a frame")));
            }
            words
        }
    }

    /// A notice is on every console, once, and so is the reason why the turn
    /// it asks for does not run. It was on the one console that had found
    /// the channel free as it attached, as a rule the terminal's, and on no
    /// phone; and when that console left, on none until another attached.
    #[tokio::test]
    async fn a_notice_is_on_every_console_once_whichever_of_them_leaves() {
        let told = Told::new().await;
        let (mut terminal, mut phone, mut tablet) = (told.console().await, told.console().await, told.console().await);
        told.hand_over(notice("Reminder: the oven").with_act(trigger("the oven"))).await;
        let refused = "info:[trigger not run] the soul is not sealed yet";
        for console in [&mut terminal, &mut phone, &mut tablet] {
            assert_eq!(console.through(refused).await, ["notification:[NOTICE] Reminder: the oven", refused]);
        }

        let Attached { sends, stream, .. } = terminal;
        drop(sends);
        within(stream).await.expect("its stream ended with it");
        told.hand_over(notice("the backup is done").with_act(trigger("the backup"))).await;
        for console in [&mut phone, &mut tablet] {
            assert_eq!(console.through(refused).await, ["notification:[NOTICE] the backup is done", refused], "the next runs the triggers");
        }
        told.brain.bus.notice(SystemMessageType::Info, "mark".into());
        for console in [&mut phone, &mut tablet] {
            assert_eq!(console.through("info:mark").await, ["info:mark"], "and nothing a second time");
        }
    }

    /// A reminder stays owed until a console was shown it, and one that asks
    /// for a turn until that turn is decided on: the notice alone does not
    /// settle it.
    #[tokio::test]
    async fn a_reminder_is_settled_by_a_console_that_was_shown_it_and_one_with_a_turn_by_that_turn() {
        let told = Told::new().await;
        for id in ["plain", "acting"] {
            told.brain.mem.put("reminders", serde_json::json!({"_id": id, "message": id, "fired": true, "owed": true}));
        }
        let owed = || -> Vec<String> {
            let docs = told.brain.mem.docs("reminders");
            docs.iter().filter(|doc| doc["owed"] == true).map(|doc| doc["_id"].as_str().unwrap().to_string()).collect()
        };
        let settled = async |left: &[&str]| {
            within(async {
                while owed() != left {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
        };
        told.hand_over(Notification { reminder: Some("plain".to_string()), ..notice("Reminder: plain") }).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(owed(), ["plain", "acting"], "no console is there");
        let mut terminal = told.console().await;
        settled(&["acting"]).await;

        // The terminal's stream is busy, so the turn has to wait.
        let held = told.brain.turns.gate.enter(Holder::Switch).await;
        terminal.send(typed("/switch", "research")).await;
        told.hand_over(notice("Reminder: acting").with_act(ActTrigger { reminder: Some("acting".to_string()), ..trigger("acting") })).await;
        terminal.through("notification:[NOTICE] Reminder: acting").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(owed(), ["acting"], "it was shown, and its turn has not begun");
        drop(held);
        terminal.through("info:[trigger not run]").await;
        settled(&[]).await;
    }

    /// A turn that runs at another console does not cost a trigger its turn:
    /// it waits for that one's end, and the console whose stream runs the
    /// triggers is answered meanwhile. The trigger was refused, "a turn is
    /// running": of two consoles the idle one took it.
    #[tokio::test]
    async fn a_trigger_waits_for_a_turn_that_runs_at_another_console() {
        let told = Told::new().await;
        let (mut terminal, mut phone) = (told.console().await, told.console().await);
        let runs = told.brain.turns.gate.enter(Holder::Turn).await;
        told.hand_over(notice("Reminder: the oven").with_act(trigger("the oven"))).await;
        for console in [&mut terminal, &mut phone] {
            console.through("notification:[NOTICE] Reminder: the oven").await;
        }
        terminal.send(typed("/help", "")).await;
        let answered = terminal.through("info:").await;
        assert!(!answered.iter().any(|word| word.contains("trigger not run")), "{answered:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(phone.shown.try_recv().is_err(), "the trigger waits");
        drop(runs);
        for console in [&mut terminal, &mut phone] {
            let after = console.through("info:[trigger not run]").await;
            assert_eq!(after.last().map(String::as_str), Some("info:[trigger not run] the soul is not sealed yet"), "it was decided on once the turn was over");
        }
    }

    /// Notices wait for a console that is attached, and one that has only
    /// connected is not: what it was shown before its attach the replay
    /// would clear, and no console would ever show it.
    #[tokio::test]
    async fn notices_wait_for_a_console_that_has_its_session_and_stand_behind_its_replay() {
        let told = Told::new().await;
        let mut console = told.connect();
        told.hand_over(notice("before any console")).await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(console.shown.try_recv().is_err(), "it waits");
        console.send(attach("")).await;
        let shown = console.through("notification:").await;
        assert_eq!(shown.last().map(String::as_str), Some("notification:[NOTICE] before any console"));
        assert!(shown.iter().any(|word| word == "row:[user] hello") && shown.iter().any(|word| word.starts_with("status:")), "behind the replay and the status line: {shown:?}");

        // It leaves, and the next notice waits for the one that comes.
        let Attached { sends, stream, .. } = console;
        drop(sends);
        within(stream).await.unwrap();
        told.hand_over(notice("nobody is there")).await;
        let mut next = told.console().await;
        next.through("notification:[NOTICE] nobody is there").await;
    }

    /// A turn runs on without its console, for hours on a slow model. The
    /// console that went away in the middle of it is attached no more: a
    /// notice waits for the next one, and is not said to nobody.
    #[tokio::test]
    async fn a_console_that_left_in_the_middle_of_its_request_is_attached_no_more() {
        let told = Told::new().await;
        let mut terminal = told.console().await;
        let held = told.brain.turns.gate.enter(Holder::Switch).await;
        terminal.send(typed("/switch", "research")).await;
        terminal.through("info:").await;
        let mut attached = told.brain.bus.attached();
        assert_eq!(*attached.borrow_and_update(), 1);
        let Attached { sends: _sends, shown, stream } = terminal;
        drop(shown);
        within(attached.wait_for(|consoles| *consoles == 0)).await.unwrap();
        assert!(!stream.is_finished(), "its request runs on");
        told.hand_over(notice("Reminder: the oven")).await;
        // The gate is another console's to pass: it attaches where they are.
        let mut phone = told.console().await;
        phone.through("notification:[NOTICE] Reminder: the oven").await;
        // The stream that ends then counts nobody down a second time.
        drop(held);
        drop(_sends);
        within(stream).await.unwrap();
        assert_eq!(*told.brain.bus.attached().borrow(), 1);
    }

    /// A notice does not wait for what a console does: with the terminal in
    /// a request that lasts (a turn typed there, on a slow model for hours),
    /// every console shows it at once, the terminal too. The turn it asks
    /// for waits until the terminal's own is over.
    #[tokio::test]
    async fn a_notice_is_shown_while_a_console_is_busy_and_its_trigger_waits() {
        let told = Told::new().await;
        let (mut terminal, mut phone) = (told.console().await, told.console().await);
        // The terminal is the first in the line; its `/switch` waits here.
        let held = told.brain.turns.gate.enter(Holder::Switch).await;
        terminal.send(typed("/switch", "research")).await;
        terminal.through("info:").await;

        told.hand_over(notice("Reminder: the oven").with_act(trigger("the oven"))).await;
        for console in [&mut terminal, &mut phone] {
            assert_eq!(console.through("notification:").await, ["notification:[NOTICE] Reminder: the oven"]);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(phone.shown.try_recv().is_err(), "the trigger waits for the terminal's stream");
        drop(held);
        let after = phone.through("info:[trigger not run]").await;
        assert!(after[0].starts_with("reset:research"), "the switch first: {after:?}");
    }
}
