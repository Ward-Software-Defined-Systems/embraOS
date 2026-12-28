//! One turn at a time.
//!
//! A turn reads its session's history at its start and writes the session
//! at its end. Two turns that ran at once each read a history the other had
//! not written yet, and the mark that says a turn is running was cleared by
//! whichever ended first, so a stop found nothing to stop while the other
//! still ran. The web console's one-writer rule kept two messages of the
//! operator's apart; nothing in the brain did, and a turn of the brain's own
//! making (a reminder's, a job's, a briefing) could start beside one that a
//! console had just started on another stream.
//!
//! The gate is held from a turn's start to the end of its request
//! (`handle_turn`): through the save, and through a delete's execution after
//! it. A turn a console starts waits in line, in the order it came
//! ([`TurnGate::enter`]). A turn the brain would start by itself between the
//! operator's never stands in line ([`TurnGate::try_enter_unqueued`]): it
//! gets the gate only while no turn runs and no console's waits, so the
//! operator's message always goes first.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use tokio::sync::{Mutex, OwnedMutexGuard, watch};

/// What holds the gate, for the sentence a console that has to wait is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holder {
    /// A turn: an operator's message, the turn a command starts, a
    /// briefing, a reminder's or a job's.
    Turn,
    /// The replicant check a Guardian command waits for.
    Check,
    /// The brain moves its consoles to another session: an epoch began,
    /// was paused or was taken up again here (`swarm.rs`).
    Move,
    /// A swarm turn, which the brain started itself (`swarm.rs`).
    Swarm,
    /// This instance's soul is asked about the charter of an epoch.
    Clearance,
    /// A console changes the session every console is in (`/switch`,
    /// `/new`, `/close`, or a call of the API that does the same).
    Switch,
}

impl Holder {
    const fn code(self) -> u8 {
        match self {
            Holder::Turn => 1,
            Holder::Check => 2,
            Holder::Move => 3,
            Holder::Swarm => 4,
            Holder::Clearance => 5,
            Holder::Switch => 6,
        }
    }

    const fn of(code: u8) -> Option<Self> {
        match code {
            1 => Some(Holder::Turn),
            2 => Some(Holder::Check),
            3 => Some(Holder::Move),
            4 => Some(Holder::Swarm),
            5 => Some(Holder::Clearance),
            6 => Some(Holder::Switch),
            _ => None,
        }
    }

    /// What a console is told when its turn has to wait for this one.
    pub(super) const fn told_to_one_who_waits(self) -> &'static str {
        match self {
            Holder::Turn => "A turn is running on this instance. Yours starts after it.",
            Holder::Check => "A replicant check is running on this instance. Your turn starts after it.",
            Holder::Move => "This instance is moving to another session for its epoch. Your turn starts after it.",
            Holder::Swarm => crate::swarm::texts::TURN_RUNS,
            Holder::Clearance => "This instance's soul is asked about the charter of an epoch. Your turn starts after it.",
            Holder::Switch => "Another console is changing the session. Your turn starts after it.",
        }
    }

    /// What a console is told when its change of the session (`/switch`,
    /// `/new`, `/close`) has to wait for this one: the consoles change
    /// session together, never under a turn that runs.
    pub(super) const fn told_to_a_session_change_that_waits(self) -> &'static str {
        match self {
            Holder::Turn => "A turn is running on this instance. The session changes after it.",
            Holder::Check => "A replicant check is running on this instance. The session changes after it.",
            Holder::Move => "This instance is moving to another session for its epoch. The session changes after it.",
            Holder::Swarm => "A swarm turn is running on this instance. The session changes after it.",
            Holder::Clearance => "This instance's soul is asked about the charter of an epoch. The session changes after it.",
            Holder::Switch => "Another console is changing the session. This change is made after it.",
        }
    }
}

/// The gate every turn of one brain goes through.
pub(super) struct TurnGate {
    lock: Arc<Mutex<()>>,
    /// The turns of consoles that wait for the gate.
    waiting: AtomicUsize,
    /// What holds the gate: a [`Holder`]'s code, or 0 while it is free.
    holder: AtomicU8,
    /// Moves each time the gate is given back.
    freed: watch::Sender<u64>,
}

/// The gate, held: a turn runs. Dropping it gives the gate back, on every
/// way out of the turn and when the turn's future is cancelled.
pub(super) struct TurnPass {
    gate: Arc<TurnGate>,
    held: Option<OwnedMutexGuard<()>>,
}

/// One turn's place in the line: counted from the moment it asks for the
/// gate to the moment it holds it, or to the moment it gives up.
struct InLine<'a>(&'a AtomicUsize);

impl<'a> InLine<'a> {
    fn join(waiting: &'a AtomicUsize) -> Self {
        waiting.fetch_add(1, Ordering::SeqCst);
        Self(waiting)
    }
}

impl Drop for InLine<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TurnGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            lock: Arc::new(Mutex::new(())),
            waiting: AtomicUsize::new(0),
            holder: AtomicU8::new(0),
            freed: watch::channel(0u64).0,
        })
    }

    /// What holds the gate now, while a turn runs.
    pub(super) fn held_by(&self) -> Option<Holder> {
        Holder::of(self.holder.load(Ordering::SeqCst))
    }

    /// The gate, in line: returns once every turn that came before this one
    /// has ended. A caller that is dropped while it waits leaves the line.
    pub(super) async fn enter(self: &Arc<Self>, holder: Holder) -> TurnPass {
        let in_line = InLine::join(&self.waiting);
        let held = self.lock.clone().lock_owned().await;
        self.holder.store(holder.code(), Ordering::SeqCst);
        // Counted as waiting until the gate is held: a turn that never
        // stands in line finds either a console that waits or a gate that
        // is taken, and never the moment between the two.
        drop(in_line);
        TurnPass { gate: self.clone(), held: Some(held) }
    }

    /// The gate for a turn that never stands in line: `None` while a turn
    /// runs or a console's waits for one to end.
    pub(super) fn try_enter_unqueued(self: &Arc<Self>, holder: Holder) -> Option<TurnPass> {
        if self.waiting.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let held = self.lock.clone().try_lock_owned().ok()?;
        self.holder.store(holder.code(), Ordering::SeqCst);
        Some(TurnPass { gate: self.clone(), held: Some(held) })
    }

    /// How many wait in line for the gate.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Moves each time the gate is given back: what a turn that never stands
    /// in line waits on before it asks again.
    pub(super) fn freed(&self) -> watch::Receiver<u64> {
        self.freed.subscribe()
    }
}

impl Drop for TurnPass {
    fn drop(&mut self) {
        // The mark first: a turn that takes the gate the moment it is free
        // sets its own, which this must not clear.
        self.gate.holder.store(0, Ordering::SeqCst);
        drop(self.held.take());
        self.gate.freed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// What the turns of one brain share: the gate that keeps them apart, and
/// the operator's stop, which a console's typed `/stop` raises as the
/// `StopTurn` call does (`raise_stop`).
#[derive(Clone)]
pub(super) struct Turns {
    pub(super) gate: Arc<TurnGate>,
    pub(super) stop: Arc<watch::Sender<u64>>,
}

impl Turns {
    /// A gate and a stop of a test's own.
    #[cfg(test)]
    pub(super) fn for_a_test() -> Self {
        Self { gate: TurnGate::new(), stop: Arc::new(watch::channel(0u64).0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::poll;
    use std::pin::pin;
    use std::task::Poll;

    /// One turn holds the gate, and the next ones get it in the order they
    /// asked: the second asked first, so the third waits for it though the
    /// gate was free in between.
    #[tokio::test]
    async fn the_gate_is_held_by_one_turn_and_the_next_get_it_in_the_order_they_came() {
        let gate = TurnGate::new();
        assert_eq!(gate.held_by(), None);
        let first = gate.enter(Holder::Turn).await;
        assert_eq!(gate.held_by(), Some(Holder::Turn));

        let mut second = pin!(gate.enter(Holder::Check));
        let mut third = pin!(gate.enter(Holder::Turn));
        assert!(poll!(second.as_mut()).is_pending(), "the gate is held");
        assert!(poll!(third.as_mut()).is_pending());

        drop(first);
        assert!(poll!(third.as_mut()).is_pending(), "the second asked before the third");
        let Poll::Ready(second) = poll!(second.as_mut()) else { panic!("the second gets the gate the first gave back") };
        assert_eq!(gate.held_by(), Some(Holder::Check));
        assert!(poll!(third.as_mut()).is_pending(), "one turn at a time");

        drop(second);
        let Poll::Ready(third) = poll!(third.as_mut()) else { panic!("then the third") };
        assert_eq!(gate.held_by(), Some(Holder::Turn));
        drop(third);
        assert_eq!(gate.held_by(), None);
    }

    /// The swarm's runner starts turns between the operator's and never
    /// stands in line for one. It gets the gate while no turn runs and no
    /// console waits; with a console waiting it gets nothing, also in the
    /// moment between one turn's end and the waiting console's start.
    #[tokio::test]
    async fn a_waiting_operator_message_goes_before_the_swarms_next_turn() {
        let gate = TurnGate::new();
        let own = gate.try_enter_unqueued(Holder::Turn).expect("a free gate with nobody in line");
        assert!(gate.try_enter_unqueued(Holder::Turn).is_none(), "a turn runs");

        let mut operator = pin!(gate.enter(Holder::Turn));
        assert!(poll!(operator.as_mut()).is_pending(), "the operator's message waits for the turn that runs");
        drop(own);
        assert!(
            gate.try_enter_unqueued(Holder::Turn).is_none(),
            "the gate was given back, and it is the waiting console's: the runner does not get in between"
        );

        let Poll::Ready(operators) = poll!(operator.as_mut()) else { panic!("the operator's turn starts") };
        assert!(gate.try_enter_unqueued(Holder::Turn).is_none(), "the operator's turn runs");
        drop(operators);
        assert!(gate.try_enter_unqueued(Holder::Turn).is_some(), "nobody runs and nobody waits");
    }

    /// A console that leaves while its turn waits (a closed tab, a dropped
    /// stream) is no longer in line: the runner is not held off by it for
    /// good.
    #[tokio::test]
    async fn a_caller_that_leaves_the_line_is_not_waited_for() {
        let gate = TurnGate::new();
        let running = gate.enter(Holder::Turn).await;
        {
            let mut left = pin!(gate.enter(Holder::Turn));
            assert!(poll!(left.as_mut()).is_pending());
            assert!(gate.try_enter_unqueued(Holder::Turn).is_none());
        }
        drop(running);
        assert!(gate.try_enter_unqueued(Holder::Turn).is_some(), "the one that waited is gone");
    }

    /// The runner waits on `freed` between its tries: it moves each time a
    /// turn gives the gate back, and by then the gate is free.
    #[tokio::test]
    async fn the_gate_says_when_it_is_given_back() {
        let gate = TurnGate::new();
        let mut freed = gate.freed();
        let pass = gate.enter(Holder::Turn).await;
        assert!(!freed.has_changed().unwrap(), "nothing was given back yet");
        drop(pass);
        assert!(freed.has_changed().unwrap());
        freed.mark_unchanged();
        assert!(gate.try_enter_unqueued(Holder::Turn).is_some(), "free by the time it says so");
    }

    #[test]
    fn each_holder_has_its_sentence_for_one_who_waits() {
        for holder in [Holder::Turn, Holder::Check, Holder::Move, Holder::Swarm, Holder::Clearance, Holder::Switch] {
            assert_eq!(Holder::of(holder.code()), Some(holder));
            assert!(holder.told_to_one_who_waits().ends_with("starts after it."), "{holder:?}");
            assert!(holder.told_to_a_session_change_that_waits().ends_with(" after it."), "{holder:?}");
        }
        assert_eq!(Holder::of(0), None);
    }
}
