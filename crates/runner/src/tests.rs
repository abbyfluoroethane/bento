use std::time::Duration;

use bento_types::InstanceId;
use time::OffsetDateTime;

use crate::protocol::Refusal;
use crate::*;

const MACHINE: &str = "167eeb6836c44115aa084e7780e4328c";
const OTHER: &str = "ebb80f403ef641deaa486417f2b6992a";

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH + Duration::from_secs(seconds as u64)
}

use crate::fence::FixedClock;

fn fence_with(max_skew: Duration) -> Fence {
    Fence::new(
        MACHINE,
        Box::new(SqliteFence::in_memory().unwrap()),
        FenceConfig {
            max_skew,
            clock: std::sync::Arc::new(FixedClock(at(1_000))),
        },
    )
}

/// A fence whose clock is fixed, so lease rules are tested exactly.
fn fence() -> Fence {
    fence_with(Duration::from_secs(60))
}

fn envelope(op: Operation) -> Envelope {
    Envelope {
        protocol_version: PROTOCOL_VERSION,
        target_machine_id: Some(MACHINE.into()),
        epoch: 1,
        holder_id: "controller-a".into(),
        lease_expires_at: at(1_030),
        sent_at: at(1_000),
        request_id: "req-1".into(),
        object: None,
        op,
    }
}

fn instance() -> InstanceRef {
    InstanceRef {
        uuid: InstanceId::from_u128(1),
        name: "web".into(),
    }
}

/// A change at one generation, wanting one thing.
fn change(generation: i64, digest: &str, request_id: &str) -> Envelope {
    Envelope {
        request_id: request_id.into(),
        object: Some(ObjectFence {
            object_id: instance().uuid.to_string(),
            generation,
            digest: digest.into(),
        }),
        op: Operation::StartInstance {
            instance: instance(),
        },
        ..envelope(Operation::Health)
    }
}

struct FakeHost;

#[async_trait::async_trait]
impl Host for FakeHost {
    async fn health(&self) -> Result<Health, HostError> {
        Ok(Health {
            protocol_version: PROTOCOL_VERSION,
            machine_id: MACHINE.into(),
            hostname: "tsukasa.example.org".into(),
            accepted_epoch: 0,
            boot_id: Some("boot-1".into()),
        })
    }
    async fn capabilities(&self) -> Result<Capabilities, HostError> {
        Ok(Capabilities {
            arch: bento_types::Arch::Aarch64,
            cpu_count: 8,
            memory_total_mib: 7549,
            storage_total_gib: 165,
            storage_available_gib: 154,
            hypervisor_version: "QEMU 10.2.2".into(),
        })
    }
    async fn inventory(&self) -> Result<Inventory, HostError> {
        Ok(Inventory { domains: vec![] })
    }
    async fn sample(&self) -> Result<crate::Samples, HostError> {
        Ok(crate::Samples {
            host: crate::HostSample {
                cpu: Some(crate::CpuTimeSample {
                    total: 1000,
                    idle: 850,
                }),
                memory_total_bytes: 7549 * 1024 * 1024,
                memory_available_bytes: 6000 * 1024 * 1024,
                storage_total_bytes: 165 * 1024 * 1024 * 1024,
                storage_available_bytes: 154 * 1024 * 1024 * 1024,
                cpu_count: 8,
            },
            domains: vec![crate::DomainUsage {
                uuid: instance().uuid,
                cpu_time_ns: 30_000_000_000,
                vcpus: 2,
                rss_kib: Some(512 * 1024),
                storage_used_bytes: 3 * 1024 * 1024 * 1024,
            }],
        })
    }
    async fn ensure_image(&self, _: &crate::ImageRequest) -> Result<crate::Reply, HostError> {
        Ok(crate::Reply::ImageReady {
            name: "debian-13".into(),
            arch: bento_types::Arch::Aarch64,
            checksum: bento_types::Checksum::filled(0),
            virtual_size: None,
            already_present: true,
            size: 0,
        })
    }
    async fn provision(&self, _: &crate::ProvisionRequest) -> Result<crate::Reply, HostError> {
        Ok(crate::Reply::Provisioned {
            state: bento_types::State::Running,
        })
    }
    async fn copy(&self, _: &crate::CopyRequest) -> Result<crate::Reply, HostError> {
        Ok(crate::Reply::Provisioned {
            state: bento_types::State::Running,
        })
    }
    async fn apply_network(
        &self,
        _: &bento_network::MachineNetwork,
    ) -> Result<crate::Reply, HostError> {
        Ok(crate::Reply::NetworkApplied {
            bridges: 0,
            routes_added: 0,
            routes_removed: 0,
            routes_unchanged: 0,
        })
    }
    async fn start(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Running)
    }
    async fn stop(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Stopped)
    }
    async fn reboot(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Running)
    }
    async fn remove(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Stopped)
    }
    async fn redefine(&self, _: &RedefineRequest) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Stopped)
    }
    async fn remove_seed(&self, _: &RedefineRequest) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Running)
    }
    async fn release_image(&self, _: &bento_types::Checksum) -> Result<bool, HostError> {
        Ok(true)
    }
    async fn resize_disk(&self, _: &InstanceRef, _: u64) -> Result<bento_types::State, HostError> {
        Ok(bento_types::State::Stopped)
    }
}

#[test]
fn a_change_must_name_the_object_it_changes() {
    let fence = fence();
    let mut unfenced = change(1, "digest-a", "r1");
    unfenced.object = None;
    assert!(matches!(
        fence.admit(&unfenced).unwrap(),
        Admission::Refused(Refusal::UnfencedChange)
    ));
}

#[test]
fn a_late_order_from_an_overtaken_controller_is_refused() {
    // `request_id` catches a message that arrives twice. This catches a
    // different thing: a message that arrives late, carrying an older
    // idea of what the instance should be.
    let fence = fence();
    assert!(matches!(
        fence.admit(&change(5, "digest-new", "r-new")).unwrap(),
        Admission::Allowed
    ));

    match fence.admit(&change(4, "digest-old", "r-old")).unwrap() {
        Admission::Refused(Refusal::StaleGeneration { yours, theirs, .. }) => {
            assert_eq!((yours, theirs), (4, 5));
        }
        other => panic!("expected a stale generation, got {other:?}"),
    }

    // A later generation supersedes it.
    assert!(matches!(
        fence.admit(&change(6, "digest-later", "r-later")).unwrap(),
        Admission::Allowed
    ));
}

#[test]
fn two_orders_at_one_generation_that_disagree_are_both_refused() {
    // One of them is wrong and the runner cannot tell which, so it takes
    // neither.
    let fence = fence();
    assert!(matches!(
        fence.admit(&change(3, "digest-a", "r-a")).unwrap(),
        Admission::Allowed
    ));

    match fence.admit(&change(3, "digest-b", "r-b")).unwrap() {
        Admission::Refused(Refusal::GenerationConflict { generation, .. }) => {
            assert_eq!(generation, 3);
        }
        other => panic!("expected a generation conflict, got {other:?}"),
    }

    // The same generation wanting the same thing is a retry, not a
    // conflict. It is allowed through to the replay check.
    assert!(matches!(
        fence.admit(&change(3, "digest-a", "r-a2")).unwrap(),
        Admission::Allowed
    ));
}

#[tokio::test]
async fn a_change_is_recorded_before_its_answer_leaves() {
    // The controller may never see the reply. Its retry must be answered
    // from memory, not run a second time.
    let fence = fence();
    let request = change(1, "digest-a", "r-once");

    let first = serve_one(&fence, &FakeHost, request.clone()).await.unwrap();
    assert!(matches!(
        first,
        Outcome::Done(Reply::Changed {
            state: bento_types::State::Running
        })
    ));

    match serve_one(&fence, &FakeHost, request).await.unwrap() {
        Outcome::Replayed(recorded) => {
            assert!(recorded.contains("\"reply\":\"changed\""), "{recorded}");
        }
        other => panic!("expected a replay, got {other:?}"),
    }
}

#[tokio::test]
async fn a_read_is_not_recorded_and_runs_every_time() {
    let fence = fence();
    let request = envelope(Operation::Inventory);
    for _ in 0..2 {
        let outcome = serve_one(&fence, &FakeHost, request.clone()).await.unwrap();
        assert!(matches!(outcome, Outcome::Done(Reply::Inventory(_))));
    }
}

#[test]
fn a_request_this_runner_cannot_read_is_refused_before_anything_else() {
    let fence = fence();
    let mut envelope = envelope(Operation::Health);
    envelope.protocol_version = PROTOCOL_VERSION + 1;
    // Also addressed to the wrong host: the version check must win, so a
    // runner never reasons about a message it does not understand.
    envelope.target_machine_id = Some(OTHER.into());
    assert!(matches!(
        fence.admit(&envelope).unwrap(),
        Admission::Refused(Refusal::ProtocolVersion { .. })
    ));
}

#[test]
fn a_request_addressed_to_another_machine_is_refused() {
    let fence = fence();
    let mut envelope = envelope(Operation::Health);
    envelope.target_machine_id = Some(OTHER.into());
    assert!(matches!(
        fence.admit(&envelope).unwrap(),
        Admission::Refused(Refusal::WrongMachine { yours, theirs })
            if yours == OTHER && theirs == MACHINE
    ));
}

#[test]
fn an_unaddressed_read_is_answered_and_an_unaddressed_change_is_not() {
    // First contact: an operator wrote an endpoint, and only the machine
    // can say which machine it is. A read answers. A
    // change must never act on a machine nobody could name.
    let fence = fence();
    let mut request = envelope(Operation::Health);
    request.target_machine_id = None;
    assert!(matches!(fence.admit(&request).unwrap(), Admission::Allowed));

    let mut unaddressed = change(1, "digest-a", "r1");
    unaddressed.target_machine_id = None;
    assert!(matches!(
        fence.admit(&unaddressed).unwrap(),
        Admission::Refused(Refusal::UnaddressedChange)
    ));
}

#[test]
fn an_expired_lease_is_refused() {
    let fence = fence();
    let mut envelope = envelope(Operation::Health);
    envelope.lease_expires_at = at(999);
    match fence.admit(&envelope).unwrap() {
        Admission::Refused(Refusal::LeaseExpired { at }) => {
            // The same shape as every other time on the wire, so the
            // controller can parse what it is told.
            assert_eq!(at, "1970-01-01T00:16:39Z");
        }
        other => panic!("expected an expired lease, got {other:?}"),
    }
}

#[test]
fn a_clock_that_disagrees_in_either_direction_fails_closed() {
    // The runner clock reads 1000. A controller whose clock is far from
    // that cannot have its lease judged, so the runner refuses rather
    // than guesses. Both directions must be caught: a runner running
    // fast would otherwise read every live lease as expired and report
    // the wrong reason.
    let fence = fence();

    // The controller is far behind this runner.
    let mut behind = envelope(Operation::Health);
    behind.sent_at = at(400);
    behind.lease_expires_at = at(430);
    match fence.admit(&behind).unwrap() {
        Admission::Refused(Refusal::ClockUntrusted { skew_seconds }) => {
            assert_eq!(
                skew_seconds, 600,
                "the runner is ahead, so the skew is positive"
            );
        }
        other => panic!("expected an untrusted clock, got {other:?}"),
    }

    // The controller is far ahead of this runner. Before `sent_at`
    // existed, this case reported an expired lease and sent the operator
    // after the wrong problem.
    let mut ahead = envelope(Operation::Health);
    ahead.sent_at = at(9_000);
    ahead.lease_expires_at = at(9_030);
    match fence.admit(&ahead).unwrap() {
        Admission::Refused(Refusal::ClockUntrusted { skew_seconds }) => {
            assert_eq!(
                skew_seconds, -8_000,
                "the runner is behind, so the skew is negative"
            );
        }
        other => panic!("expected an untrusted clock, got {other:?}"),
    }

    // Inside the skew, the lease is judged normally.
    let mut close = envelope(Operation::Health);
    close.sent_at = at(1_030);
    close.lease_expires_at = at(1_060);
    assert!(matches!(fence.admit(&close).unwrap(), Admission::Allowed));
}

#[test]
fn a_later_controller_fences_out_the_one_before_it() {
    let fence = fence();

    // A mutation at epoch 5 is what records the epoch. Nothing else does.
    let mut newer = change(1, "digest-a", "req-new");
    newer.epoch = 5;
    assert!(matches!(fence.admit(&newer).unwrap(), Admission::Allowed));
    assert_eq!(fence.accepted_epoch().unwrap(), 5);

    // The controller that held epoch 4 is refused, even for work it
    // started before it was replaced.
    let mut older = envelope(Operation::Health);
    older.epoch = 4;
    assert!(matches!(
        fence.admit(&older).unwrap(),
        Admission::Refused(Refusal::StaleEpoch {
            yours: 4,
            theirs: 5
        })
    ));

    // The same epoch is still allowed: a lease renewal does not raise it.
    let mut same = envelope(Operation::Health);
    same.epoch = 5;
    assert!(matches!(fence.admit(&same).unwrap(), Admission::Allowed));
}

#[test]
fn a_retried_mutation_answers_from_memory_instead_of_running_twice() {
    let fence = fence();
    let request = change(1, "digest-a", "req-once");

    assert!(matches!(fence.admit(&request).unwrap(), Admission::Allowed));
    fence.finish("req-once", "{\"reply\":\"changed\"}").unwrap();

    // The controller retried because it never saw the answer. The work
    // must not happen a second time.
    match fence.admit(&request).unwrap() {
        Admission::AlreadyDone(recorded) => {
            assert_eq!(recorded, "{\"reply\":\"changed\"}");
        }
        other => panic!("expected the recorded outcome, got {other:?}"),
    }

    // A different attempt at the same work is new work.
    let again = change(1, "digest-a", "req-twice");
    assert!(matches!(fence.admit(&again).unwrap(), Admission::Allowed));
}

#[test]
fn a_runner_cannot_be_talked_backwards() {
    // A controller with a restored, older database must
    // not be able to lower what a runner has accepted.
    let store = SqliteFence::in_memory().unwrap();
    store.accept_epoch(9).unwrap();
    store.accept_epoch(2).unwrap();
    assert_eq!(store.accepted_epoch().unwrap(), 9);
}

#[test]
fn a_read_only_operation_never_moves_the_epoch() {
    // This is what lets a recovering controller read fencing state before
    // it is allowed to change anything.
    let fence = fence();
    let mut envelope = envelope(Operation::Health);
    envelope.epoch = 42;
    assert!(!envelope.op.mutates());
    assert!(matches!(
        fence.admit(&envelope).unwrap(),
        Admission::Allowed
    ));
    assert_eq!(
        fence.accepted_epoch().unwrap(),
        0,
        "a read recorded an epoch"
    );
}

#[tokio::test]
async fn a_permitted_request_reaches_the_host() {
    let fence = fence();
    let outcome = serve_one(&fence, &FakeHost, envelope(Operation::Capabilities))
        .await
        .unwrap();
    let Outcome::Done(Reply::Capabilities(capabilities)) = outcome else {
        panic!("expected capabilities, got {outcome:?}");
    };
    assert_eq!(capabilities.arch, bento_types::Arch::Aarch64);
    assert_eq!(capabilities.storage_available_gib, 154);
}

/// A sample is a read: the controller sends one to every machine every
/// 30 seconds, and it must not record a generation or take a fence slot.
#[tokio::test]
async fn a_sample_is_a_read_and_carries_counters_rather_than_rates() {
    let fence = fence();
    let envelope = envelope(Operation::Sample);
    assert!(!envelope.op.mutates());
    let outcome = serve_one(&fence, &FakeHost, envelope).await.unwrap();
    let Outcome::Done(Reply::Samples(samples)) = outcome else {
        panic!("expected samples, got {outcome:?}");
    };
    assert_eq!(samples.host.cpu_count, 8);
    assert_eq!(samples.domains.len(), 1);
    let domain = &samples.domains[0];
    // The UUID identifies the guest, not the name, so a rename in flight
    // cannot move a reading onto another guest.
    assert_eq!(domain.uuid, instance().uuid);
    assert_eq!(domain.cpu_time_ns, 30_000_000_000);
    assert_eq!(
        fence.accepted_epoch().unwrap(),
        0,
        "a sample recorded an epoch"
    );
}

#[tokio::test]
async fn a_refused_request_never_reaches_the_host() {
    struct Exploding;
    #[async_trait::async_trait]
    impl Host for Exploding {
        async fn health(&self) -> Result<Health, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn capabilities(&self) -> Result<Capabilities, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn inventory(&self) -> Result<Inventory, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn sample(&self) -> Result<crate::Samples, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn ensure_image(&self, _: &crate::ImageRequest) -> Result<crate::Reply, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn provision(&self, _: &crate::ProvisionRequest) -> Result<crate::Reply, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn copy(&self, _: &crate::CopyRequest) -> Result<crate::Reply, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn apply_network(
            &self,
            _: &bento_network::MachineNetwork,
        ) -> Result<crate::Reply, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn start(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn stop(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn reboot(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn remove(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn redefine(&self, _: &RedefineRequest) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn remove_seed(&self, _: &RedefineRequest) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn release_image(&self, _: &bento_types::Checksum) -> Result<bool, HostError> {
            panic!("the host was asked despite a refusal");
        }
        async fn resize_disk(
            &self,
            _: &InstanceRef,
            _: u64,
        ) -> Result<bento_types::State, HostError> {
            panic!("the host was asked despite a refusal");
        }
    }
    let fence = fence();
    let mut envelope = envelope(Operation::Inventory);
    envelope.target_machine_id = Some(OTHER.into());
    let outcome = serve_one(&fence, &Exploding, envelope).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Refused(Refusal::WrongMachine { .. })
    ));
}

#[test]
fn what_a_runner_accepted_survives_a_restart() {
    // The whole reason this is on disk rather than in memory: a runner
    // that forgets on reboot would accept the controller it just fenced.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fence.db");
    {
        let store = SqliteFence::open(&path).unwrap();
        store.accept_epoch(11).unwrap();
        store
            .record_outcome("req-7", "{\"reply\":\"health\"}")
            .unwrap();
    }
    let reopened = SqliteFence::open(&path).unwrap();
    assert_eq!(reopened.accepted_epoch().unwrap(), 11);
    assert_eq!(
        reopened.outcome("req-7").unwrap().as_deref(),
        Some("{\"reply\":\"health\"}")
    );
    assert_eq!(reopened.outcome("req-8").unwrap(), None);
}

#[test]
fn the_envelope_is_json_both_ways() {
    let envelope = envelope(Operation::Inventory);
    let text = serde_json::to_string(&envelope).unwrap();
    assert!(text.contains("\"op\":\"inventory\""), "{text}");
    assert_eq!(
        serde_json::from_str::<Envelope>(&text).unwrap(),
        envelope,
        "an envelope must survive the wire unchanged"
    );
}

/// A host that logs when a change starts and ends. `stop` waits for a
/// release and `start` takes a moment, so overlap would show in the log.
struct Recording {
    log: std::sync::Mutex<Vec<&'static str>>,
    stop_gate: tokio::sync::Notify,
    copy_gate: tokio::sync::Notify,
}

impl Recording {
    fn new() -> Self {
        Recording {
            log: Default::default(),
            stop_gate: tokio::sync::Notify::new(),
            copy_gate: tokio::sync::Notify::new(),
        }
    }
    fn note(&self, what: &'static str) {
        self.log.lock().unwrap().push(what);
    }
    fn log(&self) -> Vec<&'static str> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Host for Recording {
    async fn health(&self) -> Result<Health, HostError> {
        FakeHost.health().await
    }
    async fn capabilities(&self) -> Result<Capabilities, HostError> {
        FakeHost.capabilities().await
    }
    async fn inventory(&self) -> Result<Inventory, HostError> {
        FakeHost.inventory().await
    }
    async fn sample(&self) -> Result<crate::Samples, HostError> {
        FakeHost.sample().await
    }
    async fn ensure_image(&self, i: &crate::ImageRequest) -> Result<crate::Reply, HostError> {
        FakeHost.ensure_image(i).await
    }
    async fn provision(&self, p: &crate::ProvisionRequest) -> Result<crate::Reply, HostError> {
        FakeHost.provision(p).await
    }
    async fn copy(&self, c: &crate::CopyRequest) -> Result<crate::Reply, HostError> {
        self.note("copy begins");
        self.copy_gate.notified().await;
        self.note("copy ends");
        FakeHost.copy(c).await
    }
    async fn apply_network(
        &self,
        n: &bento_network::MachineNetwork,
    ) -> Result<crate::Reply, HostError> {
        FakeHost.apply_network(n).await
    }
    async fn start(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
        self.note("start begins");
        tokio::time::sleep(Duration::from_millis(30)).await;
        self.note("start ends");
        Ok(bento_types::State::Running)
    }
    async fn stop(&self, _: &InstanceRef) -> Result<bento_types::State, HostError> {
        self.note("stop begins");
        self.stop_gate.notified().await;
        self.note("stop ends");
        Ok(bento_types::State::Stopped)
    }
    async fn reboot(&self, i: &InstanceRef) -> Result<bento_types::State, HostError> {
        FakeHost.reboot(i).await
    }
    async fn remove(&self, i: &InstanceRef) -> Result<bento_types::State, HostError> {
        self.note("remove");
        FakeHost.remove(i).await
    }
    async fn redefine(&self, r: &RedefineRequest) -> Result<bento_types::State, HostError> {
        FakeHost.redefine(r).await
    }
    async fn remove_seed(&self, r: &RedefineRequest) -> Result<bento_types::State, HostError> {
        FakeHost.remove_seed(r).await
    }
    async fn release_image(&self, c: &bento_types::Checksum) -> Result<bool, HostError> {
        FakeHost.release_image(c).await
    }
    async fn resize_disk(&self, i: &InstanceRef, g: u64) -> Result<bento_types::State, HostError> {
        FakeHost.resize_disk(i, g).await
    }
}

#[tokio::test]
async fn two_changes_to_one_object_run_one_after_the_other() {
    // Admission records the generation before the host acts. Without a
    // lock for the object, a stop at generation 5 and a start at 6 would
    // run together and the last state would depend on timing.
    let fence = fence();
    let host = Recording::new();
    let mut stop = change(5, "digest-stop", "r-stop");
    stop.op = Operation::StopInstance {
        instance: instance(),
    };
    let start = change(6, "digest-start", "r-start");

    let both = async {
        tokio::join!(
            serve_one(&fence, &host, stop),
            serve_one(&fence, &host, start)
        )
    };
    let release = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            host.log(),
            vec!["stop begins"],
            "the start must wait for the stop"
        );
        host.stop_gate.notify_one();
    };
    let ((first, second), ()) = tokio::join!(both, release);
    first.unwrap();
    second.unwrap();
    assert_eq!(
        host.log(),
        vec!["stop begins", "stop ends", "start begins", "start ends"]
    );
    assert_eq!(fence.locked_objects(), 0, "a finished object keeps no lock");
}

#[tokio::test]
async fn one_request_id_delivered_twice_at_once_runs_one_time() {
    let fence = fence();
    let host = Recording::new();
    let request = change(1, "digest-a", "r-twice");

    let (first, second) = tokio::join!(
        serve_one(&fence, &host, request.clone()),
        serve_one(&fence, &host, request)
    );
    let outcomes = [first.unwrap(), second.unwrap()];

    assert_eq!(host.log(), vec!["start begins", "start ends"]);
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, Outcome::Replayed(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn changes_to_different_objects_do_not_wait_for_each_other() {
    let fence = fence();
    let host = Recording::new();
    let mut stop = change(1, "digest-stop", "r-stop");
    stop.op = Operation::StopInstance {
        instance: instance(),
    };
    let mut other = change(1, "digest-a", "r-other");
    other.object.as_mut().unwrap().object_id = "uuid-db".into();

    // The stop never ends until released; the other object must finish.
    let stopped = serve_one(&fence, &host, stop);
    tokio::pin!(stopped);
    tokio::select! {
        _ = &mut stopped => panic!("the stop is gated"),
        done = serve_one(&fence, &host, other) => { done.unwrap(); }
    }
    host.stop_gate.notify_one();
    stopped.await.unwrap();
}

#[tokio::test]
async fn an_image_release_and_a_seed_removal_are_recorded_changes() {
    let fence = fence();
    let release = Envelope {
        request_id: "r-release".into(),
        object: Some(ObjectFence {
            object_id: "image:0".into(),
            generation: 1,
            digest: "d".into(),
        }),
        op: Operation::ReleaseImage {
            checksum: bento_types::Checksum::filled(1),
        },
        ..envelope(Operation::Health)
    };
    assert!(release.op.mutates());
    let outcome = serve_one(&fence, &FakeHost, release.clone()).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Done(Reply::ImageReleased { deleted: true, .. })
    ));
    assert!(matches!(
        serve_one(&fence, &FakeHost, release).await.unwrap(),
        Outcome::Replayed(_)
    ));
}

/// The admission rules as a table over the pure decision, with the ledger
/// each case starts from.
#[test]
fn admission_decisions_over_one_ledger() {
    use crate::fence::{Decision, Ledger, decide};

    let ledger = Ledger {
        accepted_epoch: 5,
        object: Some((3, "digest-a".into())),
        outcome: None,
    };
    let decide_with = |envelope: &Envelope, ledger: &Ledger| {
        decide(
            envelope,
            envelope.op.mutates(),
            MACHINE,
            at(1_000),
            Duration::from_secs(60),
            ledger,
        )
        .unwrap()
    };
    let mut current = change(3, "digest-a", "r1");
    current.epoch = 5;
    assert_eq!(decide_with(&current, &ledger), Decision::Change);

    let mut older = current.clone();
    older.epoch = 4;
    assert!(matches!(
        decide_with(&older, &ledger),
        Decision::Refuse(Refusal::StaleEpoch { .. })
    ));

    let finished = Ledger {
        outcome: Some("{}".into()),
        ..ledger.clone()
    };
    assert_eq!(
        decide_with(&current, &finished),
        Decision::Replay("{}".into())
    );

    // A stale generation is refused even when the request already finished.
    let mut late = current.clone();
    late.object.as_mut().unwrap().generation = 2;
    assert!(matches!(
        decide_with(&late, &finished),
        Decision::Refuse(Refusal::StaleGeneration { .. })
    ));

    let mut read = envelope(Operation::Inventory);
    read.epoch = 5;
    assert_eq!(decide_with(&read, &ledger), Decision::Read);
}

/// A clock a test moves by hand.
#[derive(Clone)]
struct SetClock(std::sync::Arc<std::sync::atomic::AtomicI64>);

impl SetClock {
    fn set(&self, seconds: i64) {
        self.0.store(seconds, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for SetClock {
    fn now(&self) -> OffsetDateTime {
        at(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// A fence at 1000 seconds, which is when [`envelope`] is sent.
fn fence_and_clock() -> (Fence, SetClock) {
    let clock = SetClock(std::sync::Arc::new(1_000.into()));
    let fence = Fence::new(
        MACHINE,
        Box::new(SqliteFence::in_memory().unwrap()),
        FenceConfig {
            max_skew: Duration::from_secs(60),
            clock: std::sync::Arc::new(clock.clone()),
        },
    );
    (fence, clock)
}

fn clone_ref() -> InstanceRef {
    InstanceRef {
        uuid: InstanceId::from_u128(2),
        name: "clone".into(),
    }
}

/// A copy of [`instance`] into [`clone_ref`], fenced on the new instance.
fn copy_of_web(generation: i64) -> Envelope {
    let mac: bento_types::MacAddr = "52:54:00:00:00:02".parse().unwrap();
    let provision = ProvisionRequest {
        instance: clone_ref(),
        base_checksum: bento_types::Checksum::filled(0),
        arch: bento_types::Arch::Aarch64,
        disk_gib: 20,
        vcpu: 1,
        memory_mib: 512,
        nested: false,
        ksm: true,
        network: "bento-user-0".into(),
        mac,
        seed: bento_cloudinit::Seed {
            instance_id: clone_ref().uuid,
            hostname: "clone".into(),
            user_name: "bento".into(),
            authorized_keys: Vec::new(),
            mac,
            address_cidr: "10.100.0.130/24".parse().unwrap(),
            gateway: "10.100.0.1".parse().unwrap(),
            dns: "1.1.1.1".parse().unwrap(),
        },
        start: true,
    };
    let mut copy = change(generation, "digest-copy", "r-copy");
    copy.object.as_mut().unwrap().object_id = clone_ref().uuid.to_string();
    copy.op = Operation::CopyInstance {
        copy: Box::new(CopyRequest {
            provision,
            source: instance(),
            grow: false,
        }),
    };
    copy
}

fn remove_clone(generation: i64) -> Envelope {
    let mut remove = change(generation, "digest-remove", "r-remove");
    remove.object.as_mut().unwrap().object_id = clone_ref().uuid.to_string();
    remove.op = Operation::RemoveInstance {
        instance: clone_ref(),
    };
    remove
}

/// Lets a gated copy go on once `clock` reads `seconds`.
async fn end_copy_at(host: &Recording, clock: &SetClock, seconds: i64) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.log(), ["copy begins"], "something ran during the copy");
    clock.set(seconds);
    host.copy_gate.notify_one();
}

#[tokio::test]
async fn a_start_of_the_source_waits_for_the_copy_to_end() {
    // The start names the source and the copy names the clone. Only the
    // second lock of the copy keeps them apart. The copy takes ten minutes,
    // longer than the clock skew and the lease allow a new request.
    let (fence, clock) = fence_and_clock();
    let host = Recording::new();

    let (copied, started, ()) = tokio::join!(
        serve_one(&fence, &host, copy_of_web(1)),
        serve_one(&fence, &host, change(1, "digest-start", "r-start")),
        end_copy_at(&host, &clock, 1_600),
    );

    assert!(matches!(copied.unwrap(), Outcome::Done(_)));
    assert!(matches!(started.unwrap(), Outcome::Done(_)));
    assert_eq!(
        host.log(),
        ["copy begins", "copy ends", "start begins", "start ends"]
    );
    assert_eq!(fence.locked_objects(), 0);
}

#[tokio::test]
async fn a_remove_that_waited_for_a_long_copy_still_removes_its_result() {
    // The controller gave up on the copy and asks for its result to go.
    // Judged after the wait, the remove was refused for clock skew or an
    // expired lease, and the clone ran on.
    for waited in [40, 61, 1_800] {
        let (fence, clock) = fence_and_clock();
        let host = Recording::new();

        let (_, removed, ()) = tokio::join!(
            serve_one(&fence, &host, copy_of_web(1)),
            serve_one(&fence, &host, remove_clone(2)),
            end_copy_at(&host, &clock, 1_000 + waited),
        );

        let removed = removed.unwrap();
        assert!(matches!(removed, Outcome::Done(_)), "{waited}: {removed:?}");
        assert_eq!(host.log(), ["copy begins", "copy ends", "remove"]);
    }
}

#[tokio::test]
async fn a_copy_that_arrives_after_its_remove_is_refused() {
    let (fence, _clock) = fence_and_clock();
    let host = Recording::new();
    serve_one(&fence, &host, remove_clone(2)).await.unwrap();

    let late = serve_one(&fence, &host, copy_of_web(1)).await.unwrap();

    assert!(
        matches!(late, Outcome::Refused(Refusal::StaleGeneration { .. })),
        "{late:?}"
    );
    assert_eq!(host.log(), ["remove"]);
}

#[tokio::test]
async fn a_controller_replaced_while_its_change_waited_is_refused() {
    let (fence, _clock) = fence_and_clock();
    let host = Recording::new();
    let held = fence.lock_object(&instance().uuid.to_string()).await;

    let (outcome, ()) = tokio::join!(
        serve_one(&fence, &host, change(1, "digest-start", "r-old")),
        async {
            let mut newer = remove_clone(1);
            newer.epoch = 2;
            serve_one(&fence, &host, newer).await.unwrap();
            drop(held);
        }
    );

    let outcome = outcome.unwrap();
    assert!(
        matches!(outcome, Outcome::Refused(Refusal::StaleEpoch { .. })),
        "{outcome:?}"
    );
    assert_eq!(host.log(), ["remove"]);
}
