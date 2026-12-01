//! Per-machine state that the poll keeps between sweeps, as explicit state
//! machines: what was last sent to a machine (SPEC 9.8) and where its restore
//! stands (SPEC 14.5).

use std::collections::HashMap;
use std::time::Duration;

use bento_types::HostId;
use tokio::time::Instant;

/// How long an acknowledged network apply counts as current. Kernel state
/// can change with no restart, and applying is idempotent, so after this
/// bound the controller sends again (SPEC 9.8).
pub(super) const RESEND_AFTER: Duration = Duration::from_secs(5 * 60);

/// What the controller last sent one machine.
#[derive(Debug, Default, PartialEq, Eq)]
enum Sent {
    #[default]
    Never,
    Acked {
        digest: String,
        at: Instant,
    },
}

/// The network-send state of one machine: its boot ID and its last
/// acknowledged digest.
#[derive(Debug, Default)]
pub(super) struct HostNet {
    boot: Option<String>,
    sent: Sent,
}

impl HostNet {
    /// Notes the boot ID a machine reported. A new ID means a reboot, which
    /// erased the routes and the firewall, so the acknowledged digest is
    /// forgotten and the next sync resends (SPEC 9.8). Returns whether the
    /// ID changed. `None` (unreadable) infers nothing.
    pub(super) fn note_boot(&mut self, boot: Option<&str>) -> bool {
        let Some(boot) = boot else {
            return false;
        };
        let changed = self.boot.as_deref().is_some_and(|known| known != boot);
        self.boot = Some(boot.to_owned());
        if changed {
            self.sent = Sent::Never;
        }
        changed
    }

    /// Whether `digest` was acknowledged recently enough to skip a send.
    pub(super) fn is_current(&self, digest: &str, now: Instant) -> bool {
        matches!(&self.sent, Sent::Acked { digest: acked, at }
            if acked == digest && now.saturating_duration_since(*at) < RESEND_AFTER)
    }

    pub(super) fn acked(&mut self, digest: String, now: Instant) {
        self.sent = Sent::Acked { digest, at: now };
    }

    /// A failed send must not count as sent.
    pub(super) fn failed(&mut self) {
        self.sent = Sent::Never;
    }
}

/// Where the restore of one machine's instances stands (SPEC 14.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restore {
    /// Restored since the last reboot.
    Idle,
    /// Wanted: a first healthy sight, a reboot, or a failed attempt.
    Pending,
    /// A task runs. `again` is set when a reboot arrived meanwhile.
    Running { again: bool },
}

/// The restore phase of every remote machine seen healthy.
#[derive(Debug, Default)]
pub(super) struct RestoreState {
    phases: HashMap<HostId, Restore>,
}

impl RestoreState {
    /// A machine answered healthy. The first sight since the controller
    /// started wants a restore.
    pub(super) fn saw_healthy(&mut self, host: HostId) {
        self.phases.entry(host).or_insert(Restore::Pending);
    }

    pub(super) fn rebooted(&mut self, host: HostId) {
        let next = match self.phases.get(&host) {
            Some(Restore::Running { .. }) => Restore::Running { again: true },
            _ => Restore::Pending,
        };
        self.phases.insert(host, next);
    }

    /// Moves a pending restore to running when the machine's network is
    /// converged. Returns whether the caller should start the task.
    pub(super) fn try_start(&mut self, host: HostId, converged: bool) -> bool {
        if converged && self.phases.get(&host) == Some(&Restore::Pending) {
            self.phases.insert(host, Restore::Running { again: false });
            return true;
        }
        false
    }

    /// The task ended, also by panic. A failure or a reboot during the run
    /// leaves a restore pending.
    pub(super) fn finished(&mut self, host: HostId, succeeded: bool) {
        let next = match self.phases.get(&host) {
            Some(Restore::Running { again }) if succeeded && !again => Restore::Idle,
            Some(Restore::Running { .. }) => Restore::Pending,
            Some(other) => *other,
            None => return,
        };
        self.phases.insert(host, next);
    }

    pub(super) fn is_running(&self, host: HostId) -> bool {
        matches!(self.phases.get(&host), Some(Restore::Running { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: HostId = HostId(1);

    #[test]
    fn a_new_boot_id_forgets_what_was_sent() {
        let now = Instant::now();
        let mut net = HostNet::default();
        assert!(!net.note_boot(Some("boot-1")), "first sight");
        net.acked("d".into(), now);
        assert!(net.is_current("d", now));

        assert!(!net.note_boot(Some("boot-1")), "same ID");
        assert!(!net.note_boot(None), "unreadable infers nothing");
        assert!(net.is_current("d", now));

        assert!(net.note_boot(Some("boot-2")), "a reboot");
        assert!(!net.is_current("d", now));
    }

    #[test]
    fn an_acknowledgement_expires_and_a_failure_clears_it() {
        let now = Instant::now();
        let mut net = HostNet::default();
        net.acked("d".into(), now);
        assert!(net.is_current("d", now + RESEND_AFTER - Duration::from_secs(1)));
        assert!(!net.is_current("d", now + RESEND_AFTER));
        assert!(!net.is_current("other", now));

        net.acked("d".into(), now);
        net.failed();
        assert!(!net.is_current("d", now));
    }

    #[test]
    fn restore_transitions() {
        let mut restore = RestoreState::default();
        assert!(!restore.try_start(A, true), "never seen");

        restore.saw_healthy(A);
        assert!(!restore.try_start(A, false), "network not converged");
        assert!(restore.try_start(A, true));
        assert!(restore.is_running(A));
        assert!(!restore.try_start(A, true), "already running");

        restore.finished(A, true);
        assert!(!restore.is_running(A));
        assert!(!restore.try_start(A, true), "idle until a reboot");

        restore.saw_healthy(A);
        assert!(!restore.try_start(A, true), "later sights want nothing");
        restore.rebooted(A);
        assert!(restore.try_start(A, true));
    }

    #[test]
    fn a_failed_restore_is_tried_again() {
        let mut restore = RestoreState::default();
        restore.saw_healthy(A);
        restore.try_start(A, true);
        restore.finished(A, false);
        assert!(restore.try_start(A, true));
    }

    #[test]
    fn a_reboot_during_a_restore_asks_for_another() {
        let mut restore = RestoreState::default();
        restore.saw_healthy(A);
        restore.try_start(A, true);
        restore.rebooted(A);
        assert!(restore.is_running(A), "the task keeps running");
        restore.finished(A, true);
        assert!(restore.try_start(A, true));
    }
}
