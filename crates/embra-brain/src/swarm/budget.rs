//! The bound: how many swarm turns an instance runs in an hour.
//!
//! An epoch's charter names it, and its operator chose it. A swarm turn is
//! counted when it starts. Work that arrives past the bound is neither
//! declined nor lost: it waits for the next free slot, which is when the
//! oldest counted turn is an hour old. The count is in memory and begins
//! again with the brain. Time is handed in, so that nothing here reads a
//! clock; `Instant` is monotonic, and a clock that is set moves no slot.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The hour the bound is counted over.
pub(crate) const WINDOW: Duration = Duration::from_secs(3600);

#[derive(Debug)]
pub(crate) struct HourlyBudget {
    max: u32,
    stamps: VecDeque<Instant>,
}

impl HourlyBudget {
    pub(crate) fn new(max: u32) -> Self {
        Self { max, stamps: VecDeque::new() }
    }

    /// Another epoch's bound: the turns counted so far stay counted.
    pub(crate) fn set_max(&mut self, max: u32) {
        self.max = max;
    }

    pub(crate) fn max(&self) -> u32 {
        self.max
    }

    fn expire(&mut self, now: Instant) {
        while self.stamps.front().is_some_and(|oldest| now.duration_since(*oldest) >= WINDOW) {
            self.stamps.pop_front();
        }
    }

    /// The turns counted within the last hour.
    pub(crate) fn used(&mut self, now: Instant) -> u32 {
        self.expire(now);
        self.stamps.len() as u32
    }

    /// Whether a turn may start now.
    pub(crate) fn has_room(&mut self, now: Instant) -> bool {
        self.used(now) < self.max
    }

    /// Counts a turn that starts now; `false`, and nothing counted, when
    /// the hour is full.
    pub(crate) fn take(&mut self, now: Instant) -> bool {
        if !self.has_room(now) {
            return false;
        }
        self.stamps.push_back(now);
        true
    }

    /// When the next turn may start: `None` when one may now.
    pub(crate) fn next_free(&mut self, now: Instant) -> Option<Instant> {
        if self.has_room(now) {
            return None;
        }
        // Full: with a bound of nothing there is no oldest turn to wait out.
        Some(self.stamps.front().map_or(now + WINDOW, |oldest| *oldest + WINDOW))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bound allows its number of turns in any hour, and the next one
    /// when the oldest of them is an hour old: work past the bound has a
    /// time it waits for, and is never refused for good.
    #[test]
    fn the_bound_allows_its_number_an_hour_and_says_when_the_next_slot_is() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut budget = HourlyBudget::new(3);
        assert_eq!((budget.max(), budget.used(at(0)), budget.next_free(at(0))), (3, 0, None));
        assert!(budget.take(at(0)) && budget.take(at(600)) && budget.take(at(1200)));
        assert_eq!(budget.used(at(1200)), 3);
        assert!(!budget.has_room(at(1300)) && !budget.take(at(1300)), "the hour is full");
        assert_eq!(budget.used(at(1300)), 3, "a turn that was not allowed is not counted");
        assert_eq!(budget.next_free(at(1300)), Some(at(3600)), "the slot of the turn that started first");
        assert!(!budget.has_room(at(3599)));
        assert!(budget.has_room(at(3600)) && budget.next_free(at(3600)).is_none());
        assert!(budget.take(at(3600)));
        assert_eq!(budget.next_free(at(3600)), Some(at(4200)), "then the second one's");

        // Another epoch's bound: what ran in the hour still counts.
        budget.set_max(5);
        assert_eq!(budget.used(at(3700)), 3);
        assert!(budget.take(at(3700)) && budget.take(at(3701)) && !budget.take(at(3702)));
        budget.set_max(1);
        assert!(!budget.has_room(at(7000)), "three of them are still within the hour");
        assert!(budget.has_room(at(7301)), "and at last none is");

        // A bound of nothing never has room, and says so with a time.
        let mut none = HourlyBudget::new(0);
        assert!(!none.take(at(0)));
        assert_eq!(none.next_free(at(10)), Some(at(3610)));
    }
}
