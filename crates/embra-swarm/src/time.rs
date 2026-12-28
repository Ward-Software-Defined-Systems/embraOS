//! The protocol's time: milliseconds on a clock that only goes forward,
//! handed in by whoever drives the core. The core reads no clock.

/// A moment, in milliseconds since the service started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time(pub u64);

impl Time {
    pub const fn after(self, ms: u64) -> Time {
        Time(self.0.saturating_add(ms))
    }

    /// The milliseconds from `earlier` to this moment; none when `earlier`
    /// is the later one.
    pub const fn since(self, earlier: Time) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// How often the core is handed a tick.
pub const TICK_MS: u64 = 100;
/// A member's heartbeat, on the bus and on each link.
pub const PULSE_EVERY_MS: u64 = 1_000;
/// An instance's beacon, in the clear.
pub const BEACON_EVERY_MS: u64 = 3_000;
/// A member is heard while its last pulse is no older than this: three
/// pulses may be lost.
pub const HEARD_WITHIN_MS: u64 = 3_500;
/// A leader that has not heard a majority for this long sends nothing a
/// leader alone may send.
pub const LEASE_MS: u64 = 10_000;
/// A member's service is told again what to make of its ledger database
/// while the database is seen to be otherwise: a call that failed, a
/// database that was started again.
pub const LEDGER_AGAIN_MS: u64 = 2_000;
/// The next member in the order takes over when the leader has been unable
/// for this long; each member further down the order waits one step more.
pub const FAILOVER_AFTER_MS: u64 = 15_000;
pub const FAILOVER_STEP_MS: u64 = 5_000;
/// A fetch that is not answered is asked of another member after this.
pub const FETCH_WAIT_MS: u64 = 5_000;
/// A brain that has not been attached for this long is away.
pub const AWAY_AFTER_MS: u64 = 5_000;
/// A member that starts compares its own log with what its peers hold of it
/// for this long at most, before its first entry of the start.
pub const REJOIN_WAIT_MS: u64 = 5_000;
/// A start whose own log goes further by a member's word waits for those
/// entries before its first entry, and for this long at most after the last
/// one it was handed or the last greeting that counts
/// ([`OWN_LOG_GREETED_MS`]): its links are up by then, and several members
/// were asked.
pub const OWN_LOG_WAIT_MS: u64 = 30_000;
/// A member that greets such a start within this time of its beginning and
/// holds more of its log is given [`OWN_LOG_WAIT_MS`] anew to hand it over:
/// what it says at the end of the wait arrived after it otherwise. No longer:
/// a member that comes and goes with a wrong word held a start back for good.
pub const OWN_LOG_GREETED_MS: u64 = 300_000;
/// After a new key generation the one before still opens for this long.
pub const KEY_GRACE_MS: u64 = 10_000;
/// An instance its operator opened to an invitation stays open this long.
pub const PAIRING_WINDOW_MS: u64 = 300_000;
/// A peer not heard on the bus for this long is sent small entries on its
/// link too.
pub const BUS_QUIET_MS: u64 = 3_000;
/// A member hands a machine of its epoch the sealed charter back (its swarm
/// directory was lost: its call is answered and refused) once that machine
/// has been unheard for this long, here and by every member heard here. A
/// copy of a machine is handed nothing while the machine itself starts
/// again; a machine that was rebuilt has been away longer.
pub const HANDED_BACK_AFTER_MS: u64 = 300_000;

// The timings hold each other. A leader that is cut off stops before the
// next one may start; three pulses may be lost before a member counts as
// unheard, and not four; a member is unheard before a leader's lease ends;
// and the member after the next has heard the next one's claim before its
// own wait is over.
const _: () = assert!(LEASE_MS < FAILOVER_AFTER_MS);
const _: () = assert!(HEARD_WITHIN_MS > 3 * PULSE_EVERY_MS && HEARD_WITHIN_MS < 4 * PULSE_EVERY_MS);
const _: () = assert!(HEARD_WITHIN_MS < LEASE_MS);
const _: () = assert!(FAILOVER_STEP_MS > HEARD_WITHIN_MS);
// A start that waits for entries of its own asks more than one member.
const _: () = assert!(OWN_LOG_WAIT_MS >= REJOIN_WAIT_MS + 4 * FETCH_WAIT_MS);
// A machine is handed its charter back after a whole round of the failover:
// every member of the largest epoch has had its turn to take over by then.
const _: () = assert!(HANDED_BACK_AFTER_MS > FAILOVER_AFTER_MS + crate::MAX_MEMBERS as u64 * FAILOVER_STEP_MS);

#[cfg(test)]
mod tests {
    use super::*;

    /// A tick is finer than every wait it serves, and each wait is a whole
    /// number of ticks: a wait ends at a tick, never between two.
    #[test]
    fn every_wait_is_a_whole_number_of_ticks() {
        for wait in [
            PULSE_EVERY_MS,
            BEACON_EVERY_MS,
            HEARD_WITHIN_MS,
            LEASE_MS,
            FAILOVER_AFTER_MS,
            FAILOVER_STEP_MS,
            FETCH_WAIT_MS,
            AWAY_AFTER_MS,
            REJOIN_WAIT_MS,
            OWN_LOG_WAIT_MS,
            OWN_LOG_GREETED_MS,
            KEY_GRACE_MS,
            PAIRING_WINDOW_MS,
            BUS_QUIET_MS,
            HANDED_BACK_AFTER_MS,
        ] {
            assert!(wait >= 10 * TICK_MS, "{wait}");
            assert_eq!(wait % TICK_MS, 0, "{wait}");
        }
    }

    #[test]
    fn time_goes_forward_and_never_wraps() {
        let t = Time(1_000);
        assert_eq!(t.after(500), Time(1_500));
        assert_eq!(t.after(500).since(t), 500);
        assert_eq!(t.since(t.after(500)), 0, "an earlier moment is no negative wait");
        assert_eq!(Time(u64::MAX).after(1), Time(u64::MAX));
    }
}
