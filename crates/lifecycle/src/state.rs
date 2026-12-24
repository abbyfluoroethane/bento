//! The instance state machine (SPEC 14.1, 14.7), as named transitions.
//!
//! Every write of an observed or desired state goes through a cause below,
//! so the SPEC tables and the code have one source. One component owns each
//! cause: `new` and `cp` own `provisioning` from insert to end (`Insert`,
//! `CreateEnded`, `KeepFailedCreate`); the user actions write `StartEnded`
//! and `StopEnded`; restore writes the settle and `Restore*` causes; the
//! poll writes `Poll` and `PollNoDomain`.

use std::collections::HashMap;
use std::time::Duration;

use bento_types::{DesiredState, HardwareState, InstanceId, State};
use thiserror::Error as ThisError;
use tokio::time::Instant;

/// Why the desired state changes. Bento is authoritative for it (SPEC 14.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DesiredCause {
    /// `new` and `cp`.
    Create,
    Start,
    Restart,
    Stop,
    /// Restore found a `provisioning` row with no domain.
    SettleWithoutDomain,
    /// A create on another machine failed, and the domain is not confirmed
    /// absent.
    KeepFailedCreate,
    /// An SSH or web terminal connection started the domain.
    ConnectionStart,
}

impl DesiredCause {
    /// The new desired state, or `None` when the cause leaves it alone.
    pub(crate) fn target(self) -> Option<DesiredState> {
        match self {
            Self::Create | Self::Start | Self::Restart => Some(DesiredState::Running),
            Self::Stop | Self::SettleWithoutDomain | Self::KeepFailedCreate => {
                Some(DesiredState::Stopped)
            }
            Self::ConnectionStart => None,
        }
    }
}

/// Why the observed state changes. libvirt is authoritative for it
/// (SPEC 14.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservedCause {
    /// `new` or `cp` inserts the row.
    Insert,
    /// The create ends and the machine reports a state.
    CreateEnded(State),
    /// Restore settles a leftover row whose domain exists.
    SettleWithDomain(State),
    /// Restore settles a leftover row with no domain.
    SettleWithoutDomain,
    /// A create failed on another machine and the row is kept.
    KeepFailedCreate,
    /// `start` ends.
    StartEnded,
    /// `stop` ends.
    StopEnded,
    /// Restore is about to start the domain.
    RestoreStarts,
    /// The restored domain reached `running`.
    RestoreRunning,
    /// The restored domain did not start or did not reach `running`.
    RestoreFailed(State),
    /// The poll sees the domain.
    Poll(State),
    /// The poll finds no domain.
    PollNoDomain,
}

#[derive(Debug, ThisError)]
#[error("observed state {from:?} cannot change on {cause:?}")]
pub struct TransitionRefused {
    from: Option<State>,
    cause: ObservedCause,
}

impl ObservedCause {
    /// The state after this cause, from `from` (`None` before the row
    /// exists), or a refusal. No cause leaves `provisioning` except one that
    /// ends the create or settles the leftover, and the poll never writes
    /// it (SPEC 14.1).
    pub(crate) fn next(self, from: Option<State>) -> Result<State, TransitionRefused> {
        use State::{Provisioning, Running, Starting, Stopped};
        let to = match (from, self) {
            (None, Self::Insert) => Some(Provisioning),
            (Some(Provisioning), Self::CreateEnded(state) | Self::SettleWithDomain(state))
                if state != Provisioning =>
            {
                Some(state)
            }
            (Some(Provisioning), Self::SettleWithoutDomain | Self::KeepFailedCreate) => {
                Some(Stopped)
            }
            (Some(state), Self::StartEnded) if state != Provisioning => Some(Running),
            (Some(state), Self::StopEnded) if state != Provisioning => Some(Stopped),
            (Some(Stopped), Self::RestoreStarts) => Some(Starting),
            (Some(Starting), Self::RestoreRunning) => Some(Running),
            (Some(Starting), Self::RestoreFailed(state)) if state != Provisioning => Some(state),
            (Some(row), Self::Poll(state)) if row != Provisioning && state != Provisioning => {
                Some(state)
            }
            (Some(row), Self::PollNoDomain) if !matches!(row, Provisioning | Stopped) => {
                Some(Stopped)
            }
            _ => None,
        };
        to.ok_or(TransitionRefused { from, cause: self })
    }
}

/// Why the hardware state changes. The store applies the one other cause: a
/// domain that is seen off becomes current, whoever saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HardwareCause {
    /// A resize replaced the definition while the domain ran or was off.
    Redefined { running: bool },
    /// The domain started from off, with the stored definition.
    Started,
}

impl HardwareCause {
    pub(crate) fn next(self, from: HardwareState) -> HardwareState {
        match self {
            Self::Redefined { running: true } => HardwareState::RestartPending,
            Self::Redefined { running: false } => from,
            Self::Started => HardwareState::Current,
        }
    }
}

/// What the poll writes for one row, or `None` to leave it. `domain` is the
/// state libvirt lists; `restoring` is true while a restore of this machine
/// runs, and the poll then leaves `starting` alone so the user sees it
/// (SPEC 14.5).
pub(crate) fn poll_observation(
    row: State,
    domain: Option<State>,
    restoring: bool,
) -> Option<State> {
    let cause = match domain {
        Some(State::Stopped) if restoring && row == State::Starting => return None,
        Some(state) => ObservedCause::Poll(state),
        None => ObservedCause::PollNoDomain,
    };
    cause.next(Some(row)).ok()
}

/// How long an instance with a seed ISO must run without a break before the
/// seed is detached and deleted. A guest that stops before cloud-init reads
/// the seed would boot again with no keys (SPEC 14.7).
pub(crate) const FIRST_BOOT_SETTLE: Duration = Duration::from_secs(2 * 60);

/// Where one instance stands in the first-boot seed cleanup (SPEC 14.7). It
/// lives in memory: a restart of bentod starts the clock again, which only
/// delays the cleanup. A cleaned or untracked instance has no entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeedSettle {
    Untracked,
    /// The poll saw `running` on every poll since `since`.
    Waiting {
        since: Instant,
    },
    /// Two minutes of continuous `running`; the cleanup is due.
    Settled,
}

impl SeedSettle {
    /// The state after one poll. `running` is true when this poll lists the
    /// domain as running and the row is not `provisioning`.
    pub(crate) fn observe(self, seed_present: bool, running: bool, now: Instant) -> Self {
        if !(seed_present && running) {
            return Self::Untracked;
        }
        match self {
            Self::Untracked => Self::Waiting { since: now },
            Self::Waiting { since } if now.duration_since(since) >= FIRST_BOOT_SETTLE => {
                Self::Settled
            }
            other => other,
        }
    }
}

/// The settle state of every instance on this machine.
#[derive(Debug, Default)]
pub(crate) struct SettleTable(HashMap<InstanceId, SeedSettle>);

impl SettleTable {
    pub(crate) fn observe(
        &mut self,
        uuid: InstanceId,
        seed_present: bool,
        running: bool,
        now: Instant,
    ) -> SeedSettle {
        let next = self
            .0
            .get(&uuid)
            .copied()
            .unwrap_or(SeedSettle::Untracked)
            .observe(seed_present, running, now);
        self.set(uuid, next);
        next
    }

    pub(crate) fn set(&mut self, uuid: InstanceId, state: SeedSettle) {
        if state == SeedSettle::Untracked {
            self.0.remove(&uuid);
        } else {
            self.0.insert(uuid, state);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// Drops the entries of instances that are not in `rows`.
    pub(crate) fn retain_rows(&mut self, rows: &std::collections::HashSet<InstanceId>) {
        self.0.retain(|uuid, _| rows.contains(uuid));
    }

    #[cfg(test)]
    pub(crate) fn get(&self, uuid: InstanceId) -> SeedSettle {
        self.0.get(&uuid).copied().unwrap_or(SeedSettle::Untracked)
    }
}

#[cfg(test)]
mod tests {
    use State::{Provisioning, Running, Starting, Stopped};

    use super::*;

    #[test]
    fn desired_transitions_match_the_spec_table() {
        use DesiredCause::*;
        let table = [
            (Create, Some(DesiredState::Running)),
            (Start, Some(DesiredState::Running)),
            (Restart, Some(DesiredState::Running)),
            (Stop, Some(DesiredState::Stopped)),
            (SettleWithoutDomain, Some(DesiredState::Stopped)),
            (KeepFailedCreate, Some(DesiredState::Stopped)),
            (ConnectionStart, None),
        ];
        for (cause, target) in table {
            assert_eq!(cause.target(), target, "{cause:?}");
        }
    }

    #[test]
    fn observed_transitions_match_the_spec_table() {
        use ObservedCause::*;
        let table = [
            (None, Insert, Provisioning),
            (Some(Provisioning), CreateEnded(Running), Running),
            (Some(Provisioning), CreateEnded(Stopped), Stopped),
            (Some(Provisioning), SettleWithDomain(Running), Running),
            (Some(Provisioning), SettleWithoutDomain, Stopped),
            (Some(Provisioning), KeepFailedCreate, Stopped),
            (Some(Stopped), StartEnded, Running),
            (Some(Running), StopEnded, Stopped),
            (Some(Starting), StopEnded, Stopped),
            (Some(Stopped), RestoreStarts, Starting),
            (Some(Starting), RestoreRunning, Running),
            (Some(Starting), RestoreFailed(Stopped), Stopped),
            (Some(Running), Poll(Stopped), Stopped),
            (Some(Stopped), Poll(Running), Running),
            (Some(Starting), Poll(Running), Running),
            (Some(Running), PollNoDomain, Stopped),
            (Some(Starting), PollNoDomain, Stopped),
        ];
        for (from, cause, to) in table {
            assert_eq!(cause.next(from).unwrap(), to, "{from:?} {cause:?}");
        }
    }

    #[test]
    fn hardware_is_pending_only_after_a_resize_of_a_running_domain() {
        use HardwareState::{Current, RestartPending};
        let running = HardwareCause::Redefined { running: true };
        let off = HardwareCause::Redefined { running: false };
        for (from, cause, to) in [
            (Current, running, RestartPending),
            (RestartPending, running, RestartPending),
            (Current, off, Current),
            (Current, HardwareCause::Started, Current),
            (RestartPending, HardwareCause::Started, Current),
        ] {
            assert_eq!(cause.next(from), to, "{from:?} {cause:?}");
        }
    }

    #[test]
    fn nothing_leaves_provisioning_except_the_create_and_the_settle() {
        use ObservedCause::*;
        let refused = [
            (Some(Provisioning), StartEnded),
            (Some(Provisioning), StopEnded),
            (Some(Provisioning), Poll(Running)),
            (Some(Provisioning), PollNoDomain),
            (Some(Provisioning), RestoreStarts),
            (Some(Running), Poll(Provisioning)),
            (Some(Running), CreateEnded(Running)),
            (Some(Provisioning), CreateEnded(Provisioning)),
            (Some(Running), SettleWithoutDomain),
            (Some(Stopped), PollNoDomain),
            (Some(Running), RestoreStarts),
            (Some(Stopped), RestoreRunning),
            (Some(Running), Insert),
        ];
        for (from, cause) in refused {
            assert!(cause.next(from).is_err(), "{from:?} {cause:?}");
        }
    }

    #[test]
    fn the_poll_leaves_a_provisioning_row_and_a_restoring_starting_row() {
        let cases = [
            (Provisioning, Some(Running), false, None),
            (Provisioning, None, false, None),
            (Starting, Some(Stopped), true, None),
            (Starting, Some(Stopped), false, Some(Stopped)),
            (Starting, Some(Running), true, Some(Running)),
            (Running, Some(Stopped), true, Some(Stopped)),
            (Starting, None, true, Some(Stopped)),
            (Stopped, None, false, None),
            (Running, None, false, Some(Stopped)),
        ];
        for (row, domain, restoring, expected) in cases {
            assert_eq!(
                poll_observation(row, domain, restoring),
                expected,
                "{row:?} {domain:?} restoring={restoring}"
            );
        }
    }

    #[test]
    fn the_seed_settle_follows_the_spec_table() {
        let start = Instant::now();
        let later = start + FIRST_BOOT_SETTLE;
        let waiting = SeedSettle::Waiting { since: start };
        let cases = [
            (SeedSettle::Untracked, true, true, start, waiting),
            (
                SeedSettle::Untracked,
                false,
                true,
                start,
                SeedSettle::Untracked,
            ),
            (waiting, true, true, later - Duration::from_secs(1), waiting),
            (waiting, true, true, later, SeedSettle::Settled),
            (waiting, true, false, start, SeedSettle::Untracked),
            (waiting, false, true, start, SeedSettle::Untracked),
            (SeedSettle::Settled, true, true, later, SeedSettle::Settled),
            (
                SeedSettle::Settled,
                true,
                false,
                later,
                SeedSettle::Untracked,
            ),
        ];
        for (from, seed, running, now, to) in cases {
            assert_eq!(
                from.observe(seed, running, now),
                to,
                "{from:?} seed={seed} running={running}"
            );
        }
    }
}
