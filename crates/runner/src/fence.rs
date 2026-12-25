//! What a runner remembers so that an old controller cannot drive it.
//!
//! The fence defends against crashes, restarts, and bugs, not against an
//! attacker. The network decides who may connect; the fence
//! decides which controller process is the current one.
//!
//! Admission is a pure function, [`decide`], over the request and a
//! [`Ledger`] read from the durable store. [`Fence::admit`] reads the
//! ledger, calls it, and records what an accepted change claims.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use time::OffsetDateTime;

use crate::protocol::{Envelope, PROTOCOL_VERSION, Refusal};

/// How far apart the two clocks may be before a runner stops judging
/// lease expiry. Beyond this it fails closed.
pub const DEFAULT_MAX_SKEW: Duration = Duration::from_secs(60);

/// The durable half of the fence. SQLite survives a reboot; a fake is
/// enough to test admission.
pub trait FenceStore: Send + Sync {
    /// The highest controller epoch this runner has accepted, or 0.
    fn accepted_epoch(&self) -> Result<i64, Error>;
    /// Records an accepted epoch. Never lowers the stored value.
    fn accept_epoch(&self, epoch: i64) -> Result<(), Error>;
    /// The recorded outcome of a request, if it already finished.
    fn outcome(&self, request_id: &str) -> Result<Option<String>, Error>;
    /// Records what a request did, so a retry answers the same way.
    fn record_outcome(&self, request_id: &str, outcome: &str) -> Result<(), Error>;
    /// The highest generation accepted for one object, and the digest it
    /// was accepted with.
    fn object_generation(&self, object_id: &str) -> Result<Option<(i64, String)>, Error>;
    /// Records a generation for one object. Never lowers it.
    fn accept_object(&self, object_id: &str, generation: i64, digest: &str) -> Result<(), Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("fence database")]
    Sqlite(#[from] rusqlite::Error),
    #[error("format a time")]
    Time(#[from] time::error::Format),
}

/// The wall clock the lease is judged against. A seam so tests can fix it.
pub trait Clock: Send + Sync {
    fn now(&self) -> OffsetDateTime;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// A clock that never moves, for tests.
#[cfg(test)]
pub(crate) struct FixedClock(pub OffsetDateTime);

#[cfg(test)]
impl Clock for FixedClock {
    fn now(&self) -> OffsetDateTime {
        self.0
    }
}

pub struct FenceConfig {
    pub max_skew: Duration,
    pub clock: Arc<dyn Clock>,
}

impl Default for FenceConfig {
    fn default() -> Self {
        Self {
            max_skew: DEFAULT_MAX_SKEW,
            clock: Arc::new(SystemClock),
        }
    }
}

/// What the store says about one request, read before it is judged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ledger {
    pub accepted_epoch: i64,
    /// Highest generation and its digest for the object the request names.
    pub object: Option<(i64, String)>,
    /// What the request answered when it last finished.
    pub outcome: Option<String>,
}

/// The verdict of [`decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Refuse(Refusal),
    /// A retry of a finished change: answer from memory.
    Replay(String),
    /// A read passed. Nothing is recorded.
    Read,
    /// A change passed. The epoch and the object generation are recorded.
    Change,
}

/// Decides whether `envelope` may act. The order of the checks is the
/// design; each answers a question the next one depends on:
///
/// 1. Can this runner read the request at all?
/// 2. Is it addressed to this machine?
/// 3. Is the sender a controller that was already replaced?
/// 4. Can this runner's clock judge the lease, and is the lease live?
/// 5. For a change: does it name its object, is its generation current,
///    and has it already finished?
pub(crate) fn decide(
    envelope: &Envelope,
    mutates: bool,
    machine_id: &str,
    now: OffsetDateTime,
    max_skew: Duration,
    ledger: &Ledger,
) -> Result<Decision, time::error::Format> {
    use Decision::{Change, Read, Refuse, Replay};

    if envelope.protocol_version != PROTOCOL_VERSION {
        return Ok(Refuse(Refusal::ProtocolVersion {
            yours: envelope.protocol_version,
            theirs: PROTOCOL_VERSION,
        }));
    }
    match &envelope.target_machine_id {
        Some(target) if target != machine_id => {
            return Ok(Refuse(Refusal::WrongMachine {
                yours: target.clone(),
                theirs: machine_id.to_owned(),
            }));
        }
        // A read may be unaddressed: that is how the controller learns
        // which machine answers. A change may not.
        None if mutates => return Ok(Refuse(Refusal::UnaddressedChange)),
        _ => {}
    }
    if envelope.epoch < ledger.accepted_epoch {
        return Ok(Refuse(Refusal::StaleEpoch {
            yours: envelope.epoch,
            theirs: ledger.accepted_epoch,
        }));
    }
    // The lease is judged on this clock, so first ask whether it can be
    // trusted; a fast clock would otherwise report every live lease as
    // expired.
    let skew = (now - envelope.sent_at).whole_seconds();
    if skew.unsigned_abs() > max_skew.as_secs() {
        return Ok(Refuse(Refusal::ClockUntrusted { skew_seconds: skew }));
    }
    if envelope.lease_expires_at <= now {
        let at = envelope
            .lease_expires_at
            .format(&time::format_description::well_known::Rfc3339)?;
        return Ok(Refuse(Refusal::LeaseExpired { at }));
    }
    if !mutates {
        return Ok(Read);
    }

    let Some(object) = &envelope.object else {
        return Ok(Refuse(Refusal::UnfencedChange));
    };
    if let Some((accepted, digest)) = &ledger.object {
        if object.generation < *accepted {
            return Ok(Refuse(Refusal::StaleGeneration {
                object_id: object.object_id.clone(),
                yours: object.generation,
                theirs: *accepted,
            }));
        }
        // Two orders that disagree at one generation: one is wrong and the
        // runner cannot tell which, so it takes neither.
        if object.generation == *accepted && object.digest != *digest {
            return Ok(Refuse(Refusal::GenerationConflict {
                object_id: object.object_id.clone(),
                generation: object.generation,
            }));
        }
    }
    if let Some(outcome) = &ledger.outcome {
        return Ok(Replay(outcome.clone()));
    }
    Ok(Change)
}

/// Decides whether a request may act, and remembers what it decided.
pub struct Fence {
    machine_id: String,
    store: Box<dyn FenceStore>,
    config: FenceConfig,
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

/// Held from admission through the recorded outcome. Dropping it lets the
/// next change for the same object in and forgets the lock when nobody
/// waits for it, so the map stays as small as the work in flight.
pub struct ObjectGuard {
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    object_id: String,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for ObjectGuard {
    fn drop(&mut self) {
        // Release first so the count sees only the map and the waiters. A
        // waiter clones the entry under the map lock, so count-and-remove
        // is one step.
        self.held = None;
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if locks
            .get(&self.object_id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.object_id);
        }
    }
}

impl Fence {
    pub fn new(
        machine_id: impl Into<String>,
        store: Box<dyn FenceStore>,
        config: FenceConfig,
    ) -> Self {
        Fence {
            machine_id: machine_id.into(),
            store,
            config,
            locks: Arc::default(),
        }
    }

    /// Waits for every earlier change to one object to finish. Admission
    /// records the generation before the host acts, so without this a
    /// start and a stop of one instance could overlap, and one request id
    /// delivered twice could run twice.
    pub async fn lock_object(&self, object_id: &str) -> ObjectGuard {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.entry(object_id.to_owned()).or_default().clone()
        };
        ObjectGuard {
            locks: self.locks.clone(),
            object_id: object_id.to_owned(),
            held: Some(lock.lock_owned().await),
        }
    }

    /// Number of objects with a lock now. For tests.
    #[cfg(test)]
    pub(crate) fn locked_objects(&self) -> usize {
        self.locks.lock().unwrap().len()
    }

    /// The time on this runner's clock, for [`Self::admit_arrived`].
    pub(crate) fn now(&self) -> OffsetDateTime {
        self.config.clock.now()
    }

    /// Decides whether `envelope`, which arrives now, may act.
    pub fn admit(&self, envelope: &Envelope) -> Result<Admission, Error> {
        self.admit_arrived(envelope, self.now())
    }

    /// Decides whether `envelope` may act. A read never records the epoch,
    /// so a controller with a restored database can read fencing state
    /// before it may change anything.
    ///
    /// The clock and the lease are judged at `arrived`. A change can wait
    /// for minutes behind a disk copy, and that wait is this runner's own:
    /// it is no clock skew, and the lease was live when the request came.
    /// The epoch and the generation are read now, so a controller that was
    /// replaced during the wait is still refused.
    pub(crate) fn admit_arrived(
        &self,
        envelope: &Envelope,
        arrived: OffsetDateTime,
    ) -> Result<Admission, Error> {
        let mutates = envelope.op.mutates();
        let ledger = Ledger {
            accepted_epoch: self.store.accepted_epoch()?,
            object: match (&envelope.object, mutates) {
                (Some(object), true) => self.store.object_generation(&object.object_id)?,
                _ => None,
            },
            outcome: if mutates {
                self.store.outcome(&envelope.request_id)?
            } else {
                None
            },
        };
        let decision = decide(
            envelope,
            mutates,
            &self.machine_id,
            arrived,
            self.config.max_skew,
            &ledger,
        )?;
        match decision {
            Decision::Refuse(refusal) => Ok(Admission::Refused(refusal)),
            Decision::Replay(outcome) => Ok(Admission::AlreadyDone(outcome)),
            Decision::Read => Ok(Admission::Allowed),
            Decision::Change => {
                // Only a change moves the epoch: every older controller is
                // refused from here on, even one with a request in flight.
                self.store.accept_epoch(envelope.epoch)?;
                if let Some(object) = &envelope.object {
                    self.store.accept_object(
                        &object.object_id,
                        object.generation,
                        &object.digest,
                    )?;
                }
                Ok(Admission::Allowed)
            }
        }
    }

    /// Records what a change did, so its retry is answered from memory.
    pub fn finish(&self, request_id: &str, outcome: &str) -> Result<(), Error> {
        self.store.record_outcome(request_id, outcome)
    }

    /// What a finished request answered, if it finished.
    pub fn outcome(&self, request_id: &str) -> Result<Option<String>, Error> {
        self.store.outcome(request_id)
    }

    pub fn accepted_epoch(&self) -> Result<i64, Error> {
        self.store.accepted_epoch()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Allowed,
    /// This request already ran. The recorded answer is returned instead
    /// of doing the work again.
    AlreadyDone(String),
    Refused(Refusal),
}
