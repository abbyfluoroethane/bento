//! The first-boot seed settle rule as a state machine (SPEC 14.7).
//!
//! The seed ISO holds the owner's public keys, so it is detached and deleted
//! once the guest has run without a break for [`SETTLE`]: a guest that stops
//! before cloud-init reads the seed would boot again with no keys. Both polls
//! use this, the one of this machine and the one of the runners.
//!
//! It lives in memory. A restart of bentod starts every clock again, which
//! only delays the cleanup.

use std::collections::HashMap;
use std::time::Duration;

use bento_types::InstanceId;
use tokio::time::Instant;

/// How long a domain must stay `running` before its seed goes.
pub const SETTLE: Duration = Duration::from_secs(2 * 60);

/// Where one instance is on the way to losing its seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstBoot {
    /// No seed file, not running, or not listed.
    Untracked,
    /// Seen `running` with a seed on every poll since `since`.
    Waiting { since: Instant },
    /// Running without a break for [`SETTLE`]; the cleanup is due and is
    /// retried on each poll until the seed is gone.
    Settled,
}

impl FirstBoot {
    /// The state after one poll of the instance.
    pub fn observe(self, running: bool, seed_present: bool, now: Instant) -> Self {
        if !(running && seed_present) {
            return FirstBoot::Untracked;
        }
        match self {
            FirstBoot::Untracked => FirstBoot::Waiting { since: now },
            FirstBoot::Waiting { since } if now.saturating_duration_since(since) >= SETTLE => {
                FirstBoot::Settled
            }
            other => other,
        }
    }
}

/// The settle state of every instance on one machine.
#[derive(Debug, Default)]
pub struct SeedTracker {
    states: HashMap<InstanceId, FirstBoot>,
}

impl SeedTracker {
    /// Feeds one inventory: `(instance, running, seed_present)` for every
    /// instance the poll may judge. An instance missing from it becomes
    /// untracked, as does everything after `forget_all`. Returns the
    /// instances whose seed is due for removal.
    pub fn observe(
        &mut self,
        polled: impl IntoIterator<Item = (InstanceId, bool, bool)>,
        now: Instant,
    ) -> Vec<InstanceId> {
        let previous = std::mem::take(&mut self.states);
        let mut due = Vec::new();
        for (uuid, running, seed_present) in polled {
            let before = previous.get(&uuid).copied().unwrap_or(FirstBoot::Untracked);
            let after = before.observe(running, seed_present, now);
            if after == FirstBoot::Settled {
                due.push(uuid);
            }
            if after != FirstBoot::Untracked {
                self.states.insert(uuid, after);
            }
        }
        due
    }

    /// Forgets everything, after a failed poll: the clock starts again.
    pub fn forget_all(&mut self) {
        self.states.clear();
    }

    /// Forgets one instance: it was removed, or its cleanup is done.
    pub fn forget(&mut self, uuid: InstanceId) {
        self.states.remove(&uuid);
    }

    /// Sets one state directly. For tests that need an elapsed clock.
    pub fn insert(&mut self, uuid: InstanceId, state: FirstBoot) {
        self.states.insert(uuid, state);
    }

    pub fn state(&self, uuid: InstanceId) -> FirstBoot {
        self.states
            .get(&uuid)
            .copied()
            .unwrap_or(FirstBoot::Untracked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> InstanceId {
        InstanceId::from_u128(7)
    }

    #[test]
    fn each_transition_of_the_settle_rule() {
        let t0 = Instant::now();
        let later = t0 + SETTLE;
        let almost = t0 + SETTLE - Duration::from_secs(1);
        let waiting = FirstBoot::Waiting { since: t0 };
        // (state, running, seed, now, next)
        let table = [
            (FirstBoot::Untracked, true, true, t0, waiting),
            (FirstBoot::Untracked, false, true, t0, FirstBoot::Untracked),
            (FirstBoot::Untracked, true, false, t0, FirstBoot::Untracked),
            (waiting, true, true, almost, waiting),
            (waiting, true, true, later, FirstBoot::Settled),
            (waiting, false, true, later, FirstBoot::Untracked),
            (waiting, true, false, later, FirstBoot::Untracked),
            (FirstBoot::Settled, true, true, later, FirstBoot::Settled),
            (FirstBoot::Settled, true, false, later, FirstBoot::Untracked),
            (FirstBoot::Settled, false, true, later, FirstBoot::Untracked),
        ];
        for (state, running, seed, now, next) in table {
            assert_eq!(
                state.observe(running, seed, now),
                next,
                "{state:?} {running} {seed}"
            );
        }
    }

    #[test]
    fn a_break_in_running_restarts_the_clock() {
        let t0 = Instant::now();
        let mut tracker = SeedTracker::default();
        assert!(tracker.observe([(id(), true, true)], t0).is_empty());
        // A poll that sees it stopped drops the instance.
        assert!(
            tracker
                .observe([(id(), false, true)], t0 + SETTLE)
                .is_empty()
        );
        assert_eq!(tracker.state(id()), FirstBoot::Untracked);
        let restart = t0 + SETTLE + Duration::from_secs(30);
        assert!(tracker.observe([(id(), true, true)], restart).is_empty());
        assert!(
            tracker
                .observe(
                    [(id(), true, true)],
                    restart + SETTLE - Duration::from_secs(1)
                )
                .is_empty()
        );
        assert_eq!(
            tracker.observe([(id(), true, true)], restart + SETTLE),
            [id()]
        );
    }

    #[test]
    fn an_instance_the_poll_does_not_list_is_forgotten() {
        let t0 = Instant::now();
        let mut tracker = SeedTracker::default();
        tracker.observe([(id(), true, true)], t0);
        tracker.observe([], t0 + Duration::from_secs(10));
        assert_eq!(tracker.state(id()), FirstBoot::Untracked);
    }

    #[test]
    fn a_settled_instance_stays_due_until_its_seed_is_gone() {
        let t0 = Instant::now();
        let mut tracker = SeedTracker::default();
        tracker.observe([(id(), true, true)], t0);
        assert_eq!(tracker.observe([(id(), true, true)], t0 + SETTLE), [id()]);
        // The cleanup failed; the next poll still reports it due.
        assert_eq!(
            tracker.observe([(id(), true, true)], t0 + SETTLE * 2),
            [id()]
        );
        assert!(
            tracker
                .observe([(id(), true, false)], t0 + SETTLE * 3)
                .is_empty()
        );
        assert_eq!(tracker.state(id()), FirstBoot::Untracked);
    }

    #[test]
    fn a_failed_poll_restarts_every_clock() {
        let t0 = Instant::now();
        let mut tracker = SeedTracker::default();
        tracker.observe([(id(), true, true)], t0);
        tracker.forget_all();
        assert_eq!(tracker.state(id()), FirstBoot::Untracked);
    }
}
